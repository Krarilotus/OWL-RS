//! Whether a text matches a pattern, for callers that don't ask where it does.
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};

use memchr::memmem::Finder;
use regex::Regex;
use regex_syntax::ParserBuilder;
use regex_syntax::hir::{Class, ClassUnicode, Hir, HirKind, Literal, Look, Repetition};

use super::expr::compile_regex;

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
    /// None where the fixed text ends the pattern.
    rest: Option<Rest>,
}

/// The pattern from its fixed text on, no longer than a match must be.
#[derive(Debug)]
struct Rest {
    pattern: String,
    /// It is built once so many searches have asked for it: that takes as long as they save.
    asked: AtomicU32,
    built: OnceLock<Option<Regex>>,
}
const WORTH_IT: u32 = 1 << 10;

impl Matcher {
    /// The flags of `regex` must stand in its text, where [`compile_regex`] writes them: the fixed text
    /// is read from there.
    pub fn new(regex: Regex) -> Self {
        let fixed = Fixed::of(regex.as_str()).map(Arc::new);
        Self { regex, fixed }
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        let clear = self.fixed.as_ref().and_then(|fixed| fixed.is_match(text));
        clear.unwrap_or_else(|| self.regex.is_match(text))
    }
}

impl Fixed {
    /// None, unread, for a pattern it can't help or too long to read twice.
    fn of(pattern: &str) -> Option<Self> {
        if pattern.len() > 256 || !pattern.contains(['+', '*', '?', '{']) {
            return None;
        }
        // How far a match goes makes no yes a no, and one that isn't greedy is found sooner.
        let mut parser = ParserBuilder::new().swap_greed(true).build();
        let hir = parser.parse(pattern).ok()?;
        let looks = hir.properties();
        let mut all = Vec::new();
        parts_of(&hir, &mut all);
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
        let start = all.get(..2).and_then(before_fixed);
        let start = start.filter(|(run, _, first)| run.min <= 1 && *first == text);
        Some(Self {
            text: Finder::new(&text.0).into_owned(),
            start: start.map(|(run, class, _)| Start {
                class: (run.min == 1).then(|| class.clone()),
                rest: Rest::of(&all[1..]),
            }),
        })
    }

    /// None where only the whole pattern can tell.
    fn is_match(&self, text: &str) -> Option<bool> {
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
        let Some(rest) = &start.rest else {
            return Some(true);
        };
        if rest.built.get().is_none() && rest.asked.fetch_add(1, Relaxed) < WORTH_IT {
            return None;
        }
        let built = rest.built.get_or_init(|| compile_regex(&rest.pattern, ""));
        match built.as_ref()?.find_at(text, at) {
            None => Some(false),
            Some(found) => start.fits(&text[..found.start()]).then_some(true),
        }
    }
}

impl Start {
    fn fits(&self, before: &str) -> bool {
        let last = || before.chars().next_back();
        let holds = |class| last().is_some_and(|c| holds(class, c));
        self.class.as_ref().is_none_or(holds)
    }
}

impl Rest {
    /// Of what stands from the fixed text on.
    fn of(parts: &[&Hir]) -> Option<Self> {
        let mut parts = Vec::from_iter(parts.iter().map(|&part| part.clone()));
        // A repetition at the end need take no more than its least.
        while let Some(HirKind::Repetition(last)) = parts.last().map(Hir::kind) {
            let (max, least) = (Some(last.min), last.clone());
            parts.pop();
            if max > Some(0) {
                parts.push(Hir::repetition(Repetition { max, ..least }));
                break;
            }
        }
        (parts.len() > 1).then(|| Self {
            pattern: Hir::concat(parts).to_string(),
            asked: AtomicU32::new(0),
            built: OnceLock::new(),
        })
    }
}

/// What stands in every match, one after the other: the parts of `hir` and of its groups.
fn parts_of<'a>(hir: &'a Hir, parts: &mut Vec<&'a Hir>) {
    match hir.kind() {
        HirKind::Capture(group) => parts_of(&group.sub, parts),
        HirKind::Concat(all) => all.iter().for_each(|hir| parts_of(hir, parts)),
        _ => parts.push(hir),
    }
}

/// A run of one class and the fixed text after it, if the class holds all of that.
fn before_fixed<'a>(two: &[&'a Hir]) -> Option<(&'a Repetition, &'a ClassUnicode, &'a Literal)> {
    let [HirKind::Repetition(run), HirKind::Literal(text)] = [two[0].kind(), two[1].kind()] else {
        return None;
    };
    let mut repeated = Vec::new();
    parts_of(&run.sub, &mut repeated);
    let [repeated] = repeated[..] else {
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
    use super::*;

    /// One whose shortened pattern is worth it from the first search on.
    fn matcher(regex: Regex) -> (Matcher, bool) {
        let matcher = Matcher::new(regex);
        let start = matcher.fixed.as_ref().and_then(|f| f.start.as_ref());
        let rest = start.and_then(|start| start.rest.as_ref());
        let asked = rest.map(|rest| rest.asked.store(WORTH_IT, Relaxed));
        let shortened = asked.is_some();
        (matcher, shortened)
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
        ];
        let letters = ["a", "b", "c", "ab", "ca", "bc", "é", " ", "x", "abc"];
        let (mut with, mut missing, mut matched, mut short) = (0, 0, 0, 0);
        for _ in 0..4_000 {
            let (pattern, flags) = (draw(&parts, 5), draw(&["", "", "i", "s", "m", "x"], 2));
            let library = compile_regex(&pattern, &flags).unwrap();
            let (ours, shortened) = matcher(library.clone());
            for _ in 0..12 {
                let text = draw(&letters, 9);
                let expected = library.is_match(&text);
                assert_eq!(
                    ours.is_match(&text),
                    expected,
                    "{pattern:?} with {flags:?} on {text:?}"
                );
                short += usize::from(shortened && expected);
                if let Some(fixed) = ours.fixed.as_deref() {
                    with += 1;
                    missing += usize::from(fixed.text.find(text.as_bytes()).is_none());
                    matched += usize::from(expected);
                }
            }
        }
        let enough = with > 4_000 && missing > 1_000 && matched > 1_000 && short > 200;
        assert!(
            enough,
            "{with} with a fixed text, {missing} without it, {matched} match, {short} of them shortened"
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
        ] {
            let library = compile_regex(pattern, flags).unwrap();
            assert_eq!(library.is_match(text), expected, "{pattern} on {text:?}");
            let (ours, _) = matcher(library);
            assert_eq!(ours.is_match(text), expected, "{pattern} on {text:?}");
        }
    }

    /// Spec: a pattern is shortened once its searches have paid for it, and answers alike before.
    #[test]
    fn a_pattern_is_shortened_once_it_is_worth_it() {
        let ours = Matcher::new(compile_regex(r"\w+ing\s[a-z]+", "").unwrap());
        let start = ours.fixed.as_ref().and_then(|f| f.start.as_ref());
        let rest = start.and_then(|start| start.rest.as_ref()).unwrap();
        for i in 0..=WORTH_IT {
            assert!(rest.built.get().is_none(), "after {i}");
            assert!(ours.is_match("a painting of"));
        }
        assert!(matches!(rest.built.get(), Some(Some(_))));
        assert!(ours.is_match("a painting of") && !ours.is_match("a painting 7"));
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
            (r"\w+ing\s*", Some(("ing", Before))),
            (r"\w+ing\s[a-z]+", Some(("ing", Short))),
            (r"(\w+)ing\s", Some(("ing", Short))),
            (r"\w+(ing)\s\d", Some(("ing", Short))),
            (r"(\w+ing)\s", Some(("ing", Short))),
            (r"\w+ing\b", Some(("ing", Short))),
            (r"(?m)\w+ing$", Some(("ing", Short))),
            (r"\w+ing\s\w+rth", Some(("ing", Short))),
            (r"\w+in\s\w+river", Some(("river", No))),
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
                    Some(start) if start.rest.is_none() => Before,
                    Some(_) => Short,
                };
                (found.text.needle(), kind)
            });
            let expected = expected.map(|(text, kind): (&str, _)| (text.as_bytes(), kind));
            assert_eq!(found, expected, "{pattern}");
        }
    }
}
