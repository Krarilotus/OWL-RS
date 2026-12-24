//! Whether a text matches a pattern, for callers that don't ask where it does.
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use memchr::memmem::Finder;
use regex::Regex;
use regex_automata::nfa::thompson::WhichCaptures;
use regex_automata::{Anchored, Input, meta};
use regex_syntax::hir::{Class, ClassUnicode, Hir, HirKind, Literal, Look, Repetition};

/// A pattern, and a fixed text in it where the characters before it could also be it (`\w+ing`,
/// `\w+ing\s`): there the library, which looks for the first start, reads all of a text.
#[derive(Debug, Clone)]
pub struct Matcher {
    regex: Regex,
    fixed: Option<Arc<Fixed>>,
}

#[derive(Debug)]
struct Fixed {
    text: Finder<'static>,
    start: Option<Start>,
}

/// Of a pattern that starts with the run and its fixed text: whether it matches is clear from a place
/// where that text stands and what follows it, however long the run is.
#[derive(Debug)]
struct Start {
    /// What a character directly before the fixed text must be of, if the run takes one at least.
    class: Option<ClassUnicode>,
    /// The ASCII characters of the class, as bits.
    ascii: u128,
    /// Whether the fixed text ends the pattern.
    ends: bool,
    /// The pattern without its run, built once so many searches have asked for it: about as many as
    /// save the time that takes.
    rest: OnceLock<Option<meta::Regex>>,
    asked: AtomicU32,
}
const WORTH_IT: u32 = 1 << 12;

impl Matcher {
    /// The flags of `regex` must stand in its text, where [`super::expr::compile_regex`] writes
    /// them: the fixed text is read from there.
    pub fn new(regex: Regex) -> Self {
        let fixed = Fixed::of(regex.as_str()).map(Arc::new);
        Self { regex, fixed }
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        let fixed = self.fixed.as_ref();
        let clear = fixed.and_then(|fixed| fixed.is_match(text, &self.regex));
        clear.unwrap_or_else(|| self.regex.is_match(text))
    }
}

impl Fixed {
    /// None, unread, for a pattern it can't help or too long to read twice.
    fn of(pattern: &str) -> Option<Self> {
        if pattern.len() > 256 || !pattern.contains(['+', '*', '?', '{']) {
            return None;
        }
        let hir = regex_syntax::parse(pattern).ok()?;
        let looks = hir.properties();
        let all = parts_of(&hir);
        let parts = all.iter().filter(|p| !matches!(p.kind(), HirKind::Look(_)));
        let parts = Vec::from_iter(parts.copied());
        // Anchored, the library starts at one end of a text, and mostly stops there.
        let anchored = looks.look_set_prefix().contains(Look::Start)
            || looks.look_set_suffix().contains(Look::End);
        if anchored || matches!(parts.first()?.kind(), HirKind::Literal(_)) {
            return None;
        }
        // Each part is in every match: the longest is the rarest, the first of several.
        let runs = parts.windows(2).rev().filter_map(before_fixed);
        let (_, _, text) = runs.max_by_key(|(_, _, text)| text.0.len())?;
        // For one that what stands before it can't be, the library may look first itself: always at the
        // end of a pattern, and it is no loss to leave it the others.
        let is_fixed = |part: &Hir| match part.kind() {
            HirKind::Literal(_) => true,
            HirKind::Repetition(of) => of.min > 0 && matches!(of.sub.kind(), HirKind::Literal(_)),
            _ => false,
        };
        let hidden = |two: &[&Hir]| before_fixed(two).is_some() || !is_fixed(two[1]);
        let start = all.get(..2).and_then(before_fixed);
        let start = start.filter(|(run, _, first)| {
            run.min <= 1 && *first == text && parts.windows(2).all(hidden)
        });
        Some(Self {
            text: Finder::new(&text.0).into_owned(),
            start: start.map(|(run, class, _)| Start {
                class: (run.min == 1).then(|| class.clone()),
                ascii: (class.iter())
                    .flat_map(|r| r.start()..=r.end().min('\x7f'))
                    .fold(0, |bits, c| bits | 1 << u32::from(c)),
                ends: all.len() == 2,
                rest: OnceLock::new(),
                asked: AtomicU32::new(0),
            }),
        })
    }

    /// None where only the `whole` pattern can tell.
    fn is_match(&self, text: &str, whole: &Regex) -> Option<bool> {
        let Some(mut at) = self.text.find(text.as_bytes()) else {
            return Some(false);
        };
        let start = self.start.as_ref()?;
        // To the first place that fits. Text that overlaps the last place is of the class, so it fits.
        while !start.fits(&text[..at]) {
            let Some(next) = self.text.find(&text.as_bytes()[at + 1..]) else {
                return Some(false);
            };
            at += 1 + next;
        }
        if start.ends {
            return Some(true);
        }
        if start.rest.get().is_none() && start.asked.fetch_add(1, Relaxed) < WORTH_IT {
            return None;
        }
        let rest = start.rest.get_or_init(|| without_run(whole.as_str()));
        let rest = rest.as_ref()?;
        let from = Input::new(text).range(at..).earliest(true);
        if start.class.is_none() {
            return Some(rest.is_match(from));
        }
        // Mostly the first place tells, and then nothing need be read back for a start.
        if rest.is_match(from.clone().anchored(Anchored::Yes)) {
            return Some(true);
        }
        match rest.search(&from) {
            None => Some(false),
            Some(found) => start.fits(&text[..found.start()]).then_some(true),
        }
    }
}

impl Start {
    fn fits(&self, before: &str) -> bool {
        let Some(class) = &self.class else {
            return true;
        };
        match before.as_bytes().last() {
            None => false,
            Some(&last) if last < 128 => (self.ascii >> last) & 1 == 1,
            Some(_) => (before.chars().next_back()).is_some_and(|c| holds(class, c)),
        }
    }
}

/// All of a pattern but its first part, within the size limit of every pattern.
fn without_run(pattern: &str) -> Option<meta::Regex> {
    let hir = regex_syntax::parse(pattern).ok()?;
    let rest = parts_of(&hir).into_iter().skip(1).cloned();
    let config = meta::Config::new()
        .nfa_size_limit(Some(1 << 20))
        .which_captures(WhichCaptures::Implicit);
    let mut builder = meta::Builder::new();
    let built = builder
        .configure(config)
        .build_from_hir(&Hir::concat(rest.collect()));
    built.ok()
}

/// What stands in every match, one after the other: the parts of `hir` and of its groups.
fn parts_of(hir: &Hir) -> Vec<&Hir> {
    match hir.kind() {
        HirKind::Capture(group) => parts_of(&group.sub),
        HirKind::Concat(all) => all.iter().flat_map(parts_of).collect(),
        _ => vec![hir],
    }
}

/// A run of one class and the fixed text after it, if the class holds all of that.
fn before_fixed<'a>(two: &[&'a Hir]) -> Option<(&'a Repetition, &'a ClassUnicode, &'a Literal)> {
    let [HirKind::Repetition(run), HirKind::Literal(text)] = [two[0].kind(), two[1].kind()] else {
        return None;
    };
    let [repeated] = parts_of(&run.sub)[..] else {
        return None;
    };
    let HirKind::Class(Class::Unicode(class)) = repeated.kind() else {
        return None;
    };
    let held = |text: &str| text.chars().all(|c| holds(class, c));
    std::str::from_utf8(&text.0)
        .is_ok_and(held)
        .then_some((run, class, text))
}

fn holds(class: &ClassUnicode, c: char) -> bool {
    let ranges = class.ranges();
    let at = ranges.partition_point(|r| r.end() < c);
    ranges.get(at).is_some_and(|r| r.start() <= c)
}

#[cfg(test)]
mod tests {
    use super::super::expr::compile_regex;
    use super::*;

    /// One that asks its pattern without the run from the first search on.
    fn matcher(regex: Regex) -> Matcher {
        let matcher = Matcher::new(regex);
        if let Some(start) = matcher.fixed.as_ref().and_then(|f| f.start.as_ref()) {
            start.asked.store(WORTH_IT, Relaxed);
        }
        matcher
    }

    /// Spec: a pattern matches a text where the library says so, for drawn patterns whose fixed text
    /// stands at the end, in the middle or in a group, and texts that hold it or don't.
    #[test]
    fn a_matcher_answers_as_the_library() {
        let seed = std::env::var("NRESE_FUZZ_SEED").ok();
        let mut x = seed.and_then(|s| s.trim().parse().ok()).unwrap_or(0_u64) | 1 << 40;
        let mut draw = |from: &[&str], most: usize| {
            let mut text = String::new();
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            for i in 0..=(x >> 33) as usize % most {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(i as u64 | 1);
                text += from[(x >> 33) as usize % from.len()];
            }
            text
        };
        let parts = [
            r"\w+",
            r"\w*",
            "[a-c]+",
            "[a-c]{2,3}",
            "(b|c)+",
            r"(\w+)",
            "ab",
            "ca",
            "(ab)",
            "é",
            r"\w?",
            r"\s",
            r"\b",
            ".*",
            "(?:ab|c)",
            "[^a]",
            "a",
            "((bc))",
            r"\w+?",
            "(?i:a)",
            "^",
            "$",
            r"(\w+ab)",
            r"(?:[a-c]+ab\s)",
            ".*?",
            r"(?:\s+?)??",
            "(?:b{2})?",
            "(?:(?:ab)+)*?",
            r"(?-u:\w)+",
        ];
        let letters = ["a", "b", "c", "ab", "ca", "bc", "é", " ", "x", "abc"];
        let (mut with, mut missing, mut matched) = (0, 0, 0);
        // Told by the pattern without its run: yes, no, and left open.
        let mut told = [0; 3];
        for _ in 0..4_000 {
            let (pattern, flags) = (draw(&parts, 5), draw(&["", "", "i", "s", "m", "x"], 2));
            let library = compile_regex(&pattern, &flags).unwrap();
            let ours = matcher(library.clone());
            for _ in 0..12 {
                let text = draw(&letters, 9);
                let expected = library.is_match(&text);
                assert_eq!(
                    ours.is_match(&text),
                    expected,
                    "{pattern:?} with {flags:?} on {text:?}"
                );
                if let Some(fixed) = ours.fixed.as_deref() {
                    with += 1;
                    missing += usize::from(fixed.text.find(text.as_bytes()).is_none());
                    matched += usize::from(expected);
                    if fixed.start.as_ref().is_some_and(|s| s.rest.get().is_some()) {
                        let clear = fixed.is_match(&text, &library);
                        assert!(clear.is_none_or(|clear| clear == expected));
                        told[clear.map_or(2, |clear| usize::from(!clear))] += 1;
                    }
                }
            }
        }
        let enough = with > 4_000
            && missing > 1_000
            && matched > 1_000
            && told[0].min(told[1]) > 200
            && told[2] > 0;
        assert!(
            enough,
            "{with} with a fixed text, {missing} without it, {matched} match, told {told:?}"
        );
    }

    /// Spec: what a shortened pattern can't tell by itself is told as the library does: overlapping
    /// places, assertions that see the text before, least counts, and flags.
    #[test]
    fn a_shortened_pattern_answers_as_the_whole_one() {
        for (pattern, flags, text, expected) in [
            (r"\w+aa", "", "aaa", true),
            (r"\w+aa\s", "", "aaa ", true),
            (r"\w+ing\s", "", "ing sing ", true),
            (r"\w+ing\s", "", " ing ing ", false),
            (r"\w+ing\s[a-z]+", "", "ing a xing b", true),
            (r"\w+ing\b", "", "singer", false),
            (r"\w*ing\s", "", "ing ", true),
            (r"(\w+ing)?x", "", "x", true),
            (r"\w+ing(?:\sa+){2}", "", "sing aa a", true),
            (r"\w+ing(?:\sa+){2}", "", "sing aa", false),
            (r"\w+ing\s", "", "éing ", true),
            (r"[a-z]+ing\s", "", "éing ", false),
            (r"\w*\bing\s", "", "xing ", false),
            (r"(?:\b\w)+ing\s", "", "xaing ", false),
            (r"\d\w+ing\s", "", "xing ", false),
            (r"\w+in\s\w+river", "", "xin ariver", true),
            (r"\w+ing\ [a-z]+", "x", "xinga", false),
            (r"\w+ing\ [a-z]+", "x", "xing a", true),
            (r"\w+(?-i:ing)\s", "i", "xING ", false),
            (r"\w+(?-i:ing)\sA", "i", "Xing a", true),
            (r"\w+ing\s*\d*", "", "xing", true),
            (r"\w+ing.*river", "", "xing a\nriver", false),
            (r"\w+ing.*river", "s", "xing a\nriver", true),
            (r"\w+ing.*?river", "", "xing a river river", true),
            (r"\w+ing\s[a-z]+", "", "xinga ing b", false),
            (r"\w+ing\s[a-z]+", "", "xing 7 ing a xing b", true),
            (r"\w+ing\s[a-z]+", "", "xing 7 ing a xing 7", false),
            (r"\w*ing\s[a-z]+", "", "ing 7 ing a", true),
            (r"\w+ing(?R:$)\s", "m", "xing\r\n", true),
            (r"\w+ing[a&&b]", "", "xinga", false),
            (r"\w+ing(?:\s+?)??x", "", "singx", true),
            (r"\w+ing(?:\d{2})??x", "", "singx", true),
            (r"\w+ing(?:\s+?){0,1}?x", "", "singx", true),
            (r"(?-U)\w+ing(?:\s+)?x", "", "singx", true),
            (r"(?U)\w+ing\s+x", "", "sing  x", true),
            (r"(?-u:\w)+ing\s", "", "éing ", false),
        ] {
            let library = compile_regex(pattern, flags).unwrap();
            assert_eq!(library.is_match(text), expected, "{pattern} on {text:?}");
            let ours = matcher(library);
            assert_eq!(ours.is_match(text), expected, "{pattern} on {text:?}");
        }
    }

    /// Spec: the pattern without its run is built once its searches have paid for it; then it tells by
    /// itself, and answers are alike before and after.
    #[test]
    fn a_pattern_is_shortened_once_it_is_worth_it() {
        let ours = Matcher::new(compile_regex(r"\w+ing\s[a-z]+", "").unwrap());
        let start = ours.fixed.as_ref().and_then(|f| f.start.as_ref());
        let rest = &start.unwrap().rest;
        for i in 0..=WORTH_IT {
            assert!(rest.get().is_none(), "after {i}");
            assert!(ours.is_match("a painting of"));
        }
        assert!(matches!(rest.get(), Some(Some(_))));
        let tells = |text: &str| ours.fixed.as_ref().unwrap().is_match(text, &ours.regex);
        assert_eq!(tells("a painting of"), Some(true));
        assert_eq!(tells("a painting 7, a painting of"), Some(true));
        assert_eq!(tells("a painting 7"), Some(false));
        assert_eq!(tells("a painting 7, ing a"), None);
        assert!(!ours.is_match("a painting 7, ing a"));
    }

    #[derive(Debug, PartialEq)]
    enum Kind {
        /// Its text only says no.
        No,
        /// The character before its text decides.
        Before,
        /// That and what follows.
        Short,
    }

    /// Spec: the fixed text is found wherever a run that could also be it stands before it, and only
    /// where the pattern starts with the two do that place and what follows it decide.
    #[test]
    fn a_fixed_text_is_found_behind_a_run_that_could_be_it() {
        use Kind::{Before, No, Short};
        for (pattern, expected) in [
            (r"\w+ing", Some(("ing", Before))),
            (r"(\w*)(ing)", Some(("ing", Before))),
            (r"\w+ing\s*", Some(("ing", Short))),
            (r"\w+ing\s[a-z]+", Some(("ing", Short))),
            (r"(\w+)ing\s", Some(("ing", Short))),
            (r"\w+(ing)\s\d", Some(("ing", Short))),
            (r"(\w+ing)\s", Some(("ing", Short))),
            (r"\w+ing\b", Some(("ing", Short))),
            (r"(?m)\w+ing$", Some(("ing", Short))),
            (r"\w+ing\s\w+rth", Some(("ing", Short))),
            (r"\w+in\s\w+river", Some(("river", No))),
            (r"\w+ed\s+States", Some(("ed", No))),
            (r"\w+ed\s+by", Some(("ed", No))),
            (r"\w+s\s+\(", Some(("s", No))),
            (r"\w+s\s+\(\w+", Some(("s", No))),
            (r"\w+ing\s*\.{3}", Some(("ing", No))),
            (r"\w{2,}ing", Some(("ing", No))),
            (r"\w+\bing\s", Some(("ing", No))),
            (r"(?m)^\w+ing\s", Some(("ing", No))),
            (r"(a|b)*(\w+ing\s[a-z]+)", Some(("ing", No))),
            (r"\s\w+er[a-z]+ing\s", Some(("ing", No))),
            (r"a\w+ing", None),
            (r"\w+\s+Holmes", None),
            (r"\w+ing|x", None),
            (r"(\w+ing)?\s", None),
            (r"^\w+ing\s", None),
            (r"(?s)^\w+ing\s", None),
            (r"\A\w+ing\s", None),
            (r"(^\w+)ing\s", None),
            (r"\w+ing\s\z", None),
        ] {
            let found = Fixed::of(pattern);
            let found = found.as_ref().map(|found| {
                let kind = match &found.start {
                    None => No,
                    Some(start) if start.ends => Before,
                    Some(_) => Short,
                };
                (found.text.needle(), kind)
            });
            let expected = expected.map(|(text, kind): (&str, _)| (text.as_bytes(), kind));
            assert_eq!(found, expected, "{pattern}");
        }
    }
}
