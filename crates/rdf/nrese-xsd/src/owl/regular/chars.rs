//! Sets of characters as sorted, disjoint, non-adjacent ranges of code points: the classes of a
//! pattern, and the symbols of an automaton. Those of `xsd:pattern` are within XML 1.0's `Char`
//! (what a string value may hold).

use std::sync::OnceLock;

use super::blocks::BLOCKS;

/// XML 1.0 `Char`: `#x9 | #xA | #xD | [#x20-#xD7FF] | [#xE000-#xFFFD] | [#x10000-#x10FFFF]`.
const CHAR: &[(u32, u32)] = &[
    (0x9, 0xA),
    (0xD, 0xD),
    (0x20, 0xD7FF),
    (0xE000, 0xFFFD),
    (0x10000, 0x10FFFF),
];

/// `NameStartChar` of XML 1.0 fifth edition: `\i`.
pub(crate) const NAME_START: &[(u32, u32)] = &[
    (0x3A, 0x3A),
    (0x41, 0x5A),
    (0x5F, 0x5F),
    (0x61, 0x7A),
    (0xC0, 0xD6),
    (0xD8, 0xF6),
    (0xF8, 0x2FF),
    (0x370, 0x37D),
    (0x37F, 0x1FFF),
    (0x200C, 0x200D),
    (0x2070, 0x218F),
    (0x2C00, 0x2FEF),
    (0x3001, 0xD7FF),
    (0xF900, 0xFDCF),
    (0xFDF0, 0xFFFD),
    (0x10000, 0xEFFFF),
];

/// What `NameChar` adds to `NameStartChar`: with it, `\c`.
pub(crate) const NAME_MORE: &[(u32, u32)] = &[
    (0x2D, 0x2E),
    (0x30, 0x39),
    (0xB7, 0xB7),
    (0x300, 0x36F),
    (0x203F, 0x2040),
];

/// Whether `c` is in a sorted table of ranges.
pub(crate) fn in_table(table: &[(u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    table
        .binary_search_by(|&(lo, hi)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Each character that has another case, with that one: two are cases of each other whose small
/// forms are equal, or whose capital forms are (F&O §7.6.1.1, the flag `i`). Sorted.
fn cases() -> &'static [(u32, u32)] {
    static CASES: OnceLock<Vec<(u32, u32)>> = OnceLock::new();
    CASES.get_or_init(|| {
        let mut forms: Vec<(bool, String, u32)> = Vec::new();
        for c in '\0'..=LAST_CASED {
            let (small, capital) = (c.to_lowercase(), c.to_uppercase());
            if !small.clone().eq([c]) || !capital.clone().eq([c]) {
                let c = u32::from(c);
                forms.extend([(false, small.collect(), c), (true, capital.collect(), c)]);
            }
        }
        forms.sort_unstable();
        let alike = forms.chunk_by(|a, b| (a.0, &a.1) == (b.0, &b.1));
        let mut cases: Vec<(u32, u32)> = alike
            .flat_map(|alike| {
                let others = move |a: u32| alike.iter().map(move |b| (a, b.2));
                alike.iter().flat_map(move |a| others(a.2))
            })
            .filter(|(a, b)| a != b)
            .collect();
        cases.sort_unstable();
        cases.dedup();
        cases
    })
}

/// No character after this plane has a case.
const LAST_CASED: char = '\u{1FFFF}';

/// A set of characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct CharSet(Vec<(u32, u32)>);

impl CharSet {
    /// Every character of Unicode.
    pub(super) fn unicode() -> Self {
        Self(vec![(0, 0xD7FF), (0xE000, 0x10FFFF)])
    }

    /// Its ranges, from their first character to their last, in order and apart.
    pub fn chars(&self) -> impl Iterator<Item = (char, char)> {
        let bounds = |&(a, b): &(u32, u32)| Some((char::from_u32(a)?, char::from_u32(b)?));
        self.0.iter().filter_map(bounds)
    }

    /// How many other cases its characters have.
    pub(super) fn cases(&self) -> usize {
        let cases = cases();
        let before = |c: u32| cases.partition_point(|case| case.0 < c);
        self.0.iter().map(|&(a, b)| before(b + 1) - before(a)).sum()
    }

    /// Its characters and their other cases ([`cases`]).
    pub(super) fn with_cases(self) -> Self {
        let cases = cases();
        let mut ranges = self.0;
        for at in 0..ranges.len() {
            let (a, b) = ranges[at];
            let from = cases.partition_point(|case| case.0 < a);
            let of_these = cases[from..].iter().take_while(|case| case.0 <= b);
            ranges.extend(of_these.map(|&(_, other)| (other, other)));
        }
        Self::of(ranges)
    }

    /// `\p{name}` for a property that Unicode has and XML Schema doesn't name (`Alphabetic`,
    /// `Greek`), as the `regex` library reads it.
    pub(super) fn unicode_property(name: &str) -> Option<Self> {
        let plain = |c: char| c.is_ascii_alphanumeric() || " _-=:.".contains(c);
        name.chars()
            .all(plain)
            .then(|| Self::library(&format!("\\p{{{name}}}")))?
    }

    /// `\w` or `\s` of Unicode, as the `regex` library reads them.
    pub(super) fn unicode_perl(letter: &str) -> Self {
        Self::library(&format!("\\{letter}")).unwrap_or_default()
    }

    /// The class that the library reads `text` as.
    fn library(text: &str) -> Option<Self> {
        let hir = regex_syntax::ParserBuilder::new()
            .unicode(true)
            .utf8(false)
            .build()
            .parse(text)
            .ok()?;
        match hir.kind() {
            regex_syntax::hir::HirKind::Class(regex_syntax::hir::Class::Unicode(class)) => {
                Some(Self::of(
                    class
                        .iter()
                        .map(|r| (u32::from(r.start()), u32::from(r.end()))),
                ))
            }
            _ => None,
        }
    }

    pub(crate) fn empty() -> Self {
        Self(Vec::new())
    }

    /// Every `Char`.
    pub(crate) fn all() -> Self {
        Self(CHAR.to_vec())
    }

    pub(crate) fn single(c: char) -> Self {
        Self::from_ranges([(u32::from(c), u32::from(c))])
    }

    /// The characters of ranges in any order, overlapping or not, cut to `Char`.
    pub(crate) fn from_ranges(ranges: impl IntoIterator<Item = (u32, u32)>) -> Self {
        Self::of(ranges).intersection(&Self::all())
    }

    /// The same, of any characters.
    pub(super) fn of(ranges: impl IntoIterator<Item = (u32, u32)>) -> Self {
        let mut v: Vec<(u32, u32)> = ranges.into_iter().filter(|(a, b)| a <= b).collect();
        v.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(v.len());
        for (lo, hi) in v {
            match merged.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        Self(merged)
    }

    pub(crate) fn ranges(&self) -> &[(u32, u32)] {
        &self.0
    }

    pub(crate) fn into_ranges(self) -> Vec<(u32, u32)> {
        self.0
    }

    pub(crate) fn contains(&self, c: char) -> bool {
        in_table(&self.0, c)
    }

    /// How many characters it has.
    pub(crate) fn len(&self) -> u64 {
        self.0.iter().map(|&(a, b)| u64::from(b - a) + 1).sum()
    }

    pub(crate) fn union(&self, o: &Self) -> Self {
        Self::from_ranges(self.0.iter().chain(&o.0).copied())
    }

    pub(crate) fn intersection(&self, o: &Self) -> Self {
        let (mut i, mut j) = (0, 0);
        let mut out = Vec::new();
        while i < self.0.len() && j < o.0.len() {
            let (a, b) = self.0[i];
            let (c, d) = o.0[j];
            let (lo, hi) = (a.max(c), b.min(d));
            if lo <= hi {
                out.push((lo, hi));
            }
            if b < d {
                i += 1;
            } else {
                j += 1;
            }
        }
        Self(out)
    }

    /// The `Char`s not in it.
    pub(crate) fn complement(&self) -> Self {
        Self::all().minus(self)
    }

    /// Its characters that aren't in `o`.
    pub(crate) fn minus(&self, o: &Self) -> Self {
        let mut taken = o.0.iter().peekable();
        let mut out = Vec::new();
        for &(a, b) in &self.0 {
            let mut next = a;
            while let Some(&&(c, d)) = taken.peek().filter(|taken| taken.0 <= b) {
                if c > next {
                    out.push((next, c - 1));
                }
                next = next.max(d.saturating_add(1));
                // It may reach into the next range too.
                if d > b {
                    break;
                }
                taken.next();
            }
            if next <= b {
                out.push((next, b));
            }
        }
        Self(out)
    }

    /// `\s`: space, tab, newline, carriage return.
    pub(crate) fn space() -> Self {
        Self::from_ranges([(0x9, 0xA), (0xD, 0xD), (0x20, 0x20)])
    }

    /// `\i`.
    pub(crate) fn name_start() -> Self {
        Self::from_ranges(NAME_START.iter().copied())
    }

    /// `\c`.
    pub(crate) fn name_char() -> Self {
        Self::from_ranges(NAME_START.iter().chain(NAME_MORE).copied())
    }

    /// `.`: every character but newline and carriage return.
    pub(crate) fn dot() -> Self {
        Self::from_ranges([(0xA, 0xA), (0xD, 0xD)]).complement()
    }

    /// `\d`: decimal digits (`\p{Nd}`).
    pub(crate) fn digit() -> Self {
        Self::category("Nd").unwrap_or_default()
    }

    /// `\w`: every character but punctuation, separators and "other" (`[^\p{P}\p{Z}\p{C}]`).
    pub(crate) fn word() -> Self {
        ["P", "Z", "C"]
            .iter()
            .filter_map(|c| Self::category(c))
            .fold(Self::empty(), |a, b| a.union(&b))
            .complement()
    }

    /// `\p{name}`: a general category (`L`, `Lu`, …) or a block (`IsBasicLatin`, …).
    pub(crate) fn property(name: &str) -> Option<Self> {
        match name.strip_prefix("Is") {
            Some(block) => Self::block(block),
            None => Self::category(name),
        }
    }

    fn category(name: &str) -> Option<Self> {
        let known = matches!(
            name,
            "L" | "Lu"
                | "Ll"
                | "Lt"
                | "Lm"
                | "Lo"
                | "M"
                | "Mn"
                | "Mc"
                | "Me"
                | "N"
                | "Nd"
                | "Nl"
                | "No"
                | "P"
                | "Pc"
                | "Pd"
                | "Ps"
                | "Pe"
                | "Pi"
                | "Pf"
                | "Po"
                | "Z"
                | "Zs"
                | "Zl"
                | "Zp"
                | "S"
                | "Sm"
                | "Sc"
                | "Sk"
                | "So"
                | "C"
                | "Cc"
                | "Cf"
                | "Co"
                | "Cn"
        );
        if !known {
            return None;
        }
        Self::library(&format!("\\p{{{name}}}"))
    }

    fn block(name: &str) -> Option<Self> {
        // XML Schema 1.0's names where Unicode renamed the block since.
        let name = match name {
            "Greek" => "GreekandCoptic",
            "CombiningMarksforSymbols" => "CombiningDiacriticalMarksforSymbols",
            n => n,
        };
        let i = BLOCKS.binary_search_by(|(n, _, _)| (*n).cmp(name)).ok()?;
        let (_, lo, hi) = BLOCKS[i];
        Some(Self::of([(lo, hi)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_combine_within_char() {
        let a = CharSet::from_ranges([(0x61, 0x7A), (0x41, 0x5A)]);
        assert_eq!(a.len(), 52);
        assert!(a.contains('q') && !a.contains('1'));
        let not_a = a.complement();
        assert!(!not_a.contains('q') && not_a.contains('1'));
        // Complements stay within Char: no surrogates, no U+0, no U+FFFE.
        assert!(!not_a.contains('\u{0}') && !not_a.contains('\u{FFFE}'));
        assert_eq!(not_a.complement(), a);
        assert_eq!(a.union(&not_a), CharSet::all());
        assert_eq!(a.intersection(&not_a).len(), 0);
        assert_eq!(a.minus(&CharSet::single('a')).len(), 51);
        // Each character of the one that the other doesn't hold: ranges that reach over several of
        // the other's, touch them, and lie before or behind all of them.
        let sets = [
            vec![],
            vec![(0x61, 0x7A)],
            vec![(0x41, 0x5A), (0x61, 0x63), (0x65, 0x70)],
            vec![(0x5A, 0x61), (0x63, 0x65), (0x70, 0x7E)],
            vec![(0x20, 0x41), (0x62, 0x62), (0x6F, 0x71), (0x7A, 0x7A)],
        ]
        .map(CharSet::from_ranges);
        for (one, other) in sets
            .iter()
            .flat_map(|one| sets.iter().map(move |o| (one, o)))
        {
            let rest = one.minus(other);
            let left = ('\u{20}'..='\u{7F}').filter(|&c| one.contains(c) && !other.contains(c));
            let single = |c| (u32::from(c), u32::from(c));
            assert_eq!(
                rest,
                CharSet::from_ranges(left.map(single)),
                "{one:?} {other:?}"
            );
        }
    }

    /// Spec (F&O §7.6.1.1, the flag `i`): "a character C2 is considered to be a case-variant of another
    /// character C1" if their `fn:lower-case` or their `fn:upper-case` are equal.
    #[test]
    fn a_character_stands_for_its_cases() {
        let of = |c: char| CharSet::of([(u32::from(c), u32::from(c))]).with_cases();
        let set = |text: &str| CharSet::of(text.chars().map(|c| (u32::from(c), u32::from(c))));
        for (c, cases) in [
            ('z', "zZ"),
            ('Q', "qQ"),
            ('k', "kK\u{212A}"),
            ('s', "sS\u{17F}"),
            ('\u{3C2}', "\u{3A3}\u{3C2}\u{3C3}"),
            ('\u{131}', "\u{131}iI"),
            ('1', "1"),
        ] {
            assert_eq!(of(c), set(cases), "{c:?}");
        }
        // Each pair both ways, over all characters, and no other: by the rule itself, for those that
        // are the small or the capital form of one another.
        for c in ('\0'..=char::MAX).filter(|c| c.is_alphabetic()) {
            let forms = [
                c.to_lowercase().collect::<String>(),
                c.to_uppercase().collect(),
            ];
            for form in forms.iter().filter_map(|form| {
                let mut chars = form.chars();
                chars.next().filter(|_| chars.next().is_none())
            }) {
                let alike = c.to_lowercase().eq(form.to_lowercase())
                    || c.to_uppercase().eq(form.to_uppercase());
                assert_eq!(of(c).contains(form), alike || c == form, "{c:?} {form:?}");
                assert_eq!(of(form).contains(c), alike || c == form, "{form:?} {c:?}");
            }
        }
    }

    #[test]
    fn properties_and_escapes() {
        let lu = CharSet::property("Lu").unwrap();
        assert!(lu.contains('A') && !lu.contains('a'));
        assert!(CharSet::property("IsBasicLatin").unwrap().contains('~'));
        assert!(
            !CharSet::property("IsBasicLatin")
                .unwrap()
                .contains('\u{E9}')
        );
        assert!(CharSet::property("IsGreek").unwrap().contains('\u{3B1}'));
        assert!(CharSet::property("IsNoSuchBlock").is_none());
        assert!(CharSet::property("Xx").is_none());
        assert!(CharSet::digit().contains('7') && CharSet::digit().contains('\u{663}'));
        assert!(CharSet::word().contains('a') && !CharSet::word().contains(' '));
        assert!(!CharSet::word().contains('.'));
        assert!(CharSet::name_start().contains(':') && !CharSet::name_start().contains('-'));
        assert!(CharSet::name_char().contains('-'));
        assert!(!CharSet::dot().contains('\n') && CharSet::dot().contains('\t'));
    }
}
