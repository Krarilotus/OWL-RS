//! Whether a text matches a pattern, for callers that don't ask where it does.
use memchr::memmem::Finder;
use regex::Regex;
use regex_syntax::hir::{Class, ClassUnicode, Hir, HirKind, Literal, Look};

/// A pattern, and a fixed text in it where the characters before it could also be it (`\w+ing`,
/// `\w+ing\s`): there the library, which looks for the first start, reads all of a text.
#[derive(Debug, Clone)]
pub struct Matcher {
    regex: Regex,
    /// With the ASCII characters, as bits, that directly before it make a match.
    fixed: Option<Box<(Finder<'static>, u128)>>,
}

impl Matcher {
    /// The flags of `regex` must stand in its text, where [`super::expr::compile_regex`] writes
    /// them: the fixed text is read from there.
    pub fn new(regex: Regex) -> Self {
        let fixed = fixed(regex.as_str()).map(Box::new);
        Self { regex, fixed }
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        if let Some((fixed, before)) = self.fixed.as_deref() {
            let Some(at) = fixed.find(text.as_bytes()) else {
                return false;
            };
            let last = text.as_bytes()[..at].last();
            if last.is_some_and(|&b| b < 128 && (before >> b) & 1 == 1) {
                return true;
            }
        }
        self.regex.is_match(text)
    }
}

/// [`Matcher::fixed`]; none, unread, for a pattern it can't help or too long to read twice.
fn fixed(pattern: &str) -> Option<(Finder<'static>, u128)> {
    if pattern.len() > 256 || !pattern.contains(['+', '*', '?', '{']) {
        return None;
    }
    let hir = regex_syntax::parse(pattern).ok()?;
    let looks = hir.properties();
    let start = looks.look_set_prefix().contains(Look::Start);
    let mut parts = Vec::new();
    parts_of(&hir, &mut parts);
    // Anchored, the library starts at one end of a text, and mostly stops there.
    let anchored = start || looks.look_set_suffix().contains(Look::End);
    if anchored || matches!(parts.first()?, HirKind::Literal(_)) {
        return None;
    }
    // Each part is in every match: the longest is the rarest.
    let runs = parts.windows(2).filter_map(before_fixed);
    let (min, class, fixed) = runs.max_by_key(|(_, _, fixed)| fixed.0.len())?;
    let whole = parts.len() == 2 && min <= 1 && looks.look_set().is_empty();
    let ascii = class.iter().flat_map(|r| r.start()..=r.end().min('\x7f'));
    let before = ascii.fold(0, |bits, c| bits | (u128::from(whole) << u32::from(c)));
    Some((Finder::new(&fixed.0).into_owned(), before))
}

/// What stands in every match, one after the other: the parts of `hir` and of its groups, but for
/// assertions.
fn parts_of<'a>(hir: &'a Hir, parts: &mut Vec<&'a HirKind>) {
    match hir.kind() {
        HirKind::Capture(group) => parts_of(&group.sub, parts),
        HirKind::Concat(all) => all.iter().for_each(|hir| parts_of(hir, parts)),
        HirKind::Look(_) => {}
        part => parts.push(part),
    }
}

/// A run of one class and the fixed text after it, if the class holds all of that; with the least
/// that the run takes.
fn before_fixed<'a>(two: &[&'a HirKind]) -> Option<(u32, &'a ClassUnicode, &'a Literal)> {
    let [HirKind::Repetition(run), HirKind::Literal(fixed)] = two else {
        return None;
    };
    let mut repeated = Vec::new();
    parts_of(&run.sub, &mut repeated);
    let [HirKind::Class(Class::Unicode(class))] = repeated[..] else {
        return None;
    };
    let holds = |c: char| class.iter().any(|r| r.start() <= c && c <= r.end());
    let covered = std::str::from_utf8(&fixed.0).is_ok_and(|text| text.chars().all(holds));
    covered.then_some((run.min, class, fixed))
}

#[cfg(test)]
mod tests {
    use super::super::expr::compile_regex;
    use super::*;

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
        let (mut with, mut missing, mut matched) = (0, 0, 0);
        for _ in 0..4_000 {
            let (pattern, flags) = (draw(&parts, 5), draw(&["", "", "i", "s", "m", "x"], 2));
            let library = compile_regex(&pattern, &flags).unwrap();
            let ours = Matcher::new(library.clone());
            for _ in 0..12 {
                let text = draw(&letters, 9);
                let expected = library.is_match(&text);
                assert_eq!(
                    ours.is_match(&text),
                    expected,
                    "{pattern:?} with {flags:?} on {text:?}"
                );
                if let Some((fixed, _)) = ours.fixed.as_deref() {
                    with += 1;
                    missing += usize::from(fixed.find(text.as_bytes()).is_none());
                    matched += usize::from(expected);
                }
            }
        }
        let enough = with > 4_000 && missing > 1_000 && matched > 1_000;
        assert!(
            enough,
            "{with} with a fixed text, {missing} without it, {matched} match"
        );
    }

    /// Spec: the fixed text is found wherever a run that could also be it stands before it, and only
    /// where the pattern is no more than the two does the character before it decide.
    #[test]
    fn a_fixed_text_is_found_behind_a_run_that_could_be_it() {
        for (pattern, expected) in [
            (r"\w+ing", Some(("ing", true))),
            (r"(\w*)(ing)", Some(("ing", true))),
            (r"\w{2,}ing", Some(("ing", false))),
            (r"\w+ing\b", Some(("ing", false))),
            (r"(?m)^\w+ing\s", Some(("ing", false))),
            (r"(?m)\w+ing$", Some(("ing", false))),
            (r"a\w+ing", None),
            (r"\w+ing\s[a-z]+", Some(("ing", false))),
            (r"(\w+)ing\s", Some(("ing", false))),
            (r"\w+(ing)\s\d", Some(("ing", false))),
            (r"(\w+ing)\s", Some(("ing", false))),
            (r"(a|b)*(\w+ing\s[a-z]+)", Some(("ing", false))),
            (r"\s\w+er[a-z]+ing\s", Some(("ing", false))),
            (r"\w+\s+Holmes", None),
            (r"\w+ing|x", None),
            (r"(\w+ing)?\s", None),
            (r"^\w+ing\s", None),
            (r"(?s)^\w+ing\s", None),
            (r"\A\w+ing\s", None),
            (r"(^\w+)ing\s", None),
            (r"\w+ing\s\z", None),
        ] {
            let found = fixed(pattern);
            let found = found
                .as_ref()
                .map(|(text, before)| (text.needle(), *before != 0));
            let expected = expected.map(|(text, decides)| (text.as_bytes(), decides));
            assert_eq!(found, expected, "{pattern}");
        }
    }
}
