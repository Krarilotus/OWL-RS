//! Whether a text matches a pattern, for callers that don't ask where it does.
use memchr::memmem::Finder;
use regex::Regex;
use regex_syntax::hir::{Class, Hir, HirKind};

/// A pattern, and its ending where the characters before it could also be it (`\w+ing`): there
/// the library, which looks for the first start, reads all of a text.
#[derive(Debug, Clone)]
pub struct Matcher {
    regex: Regex,
    /// With the ASCII characters, as bits, that directly before it make a match.
    ending: Option<Box<(Finder<'static>, u128)>>,
}

impl Matcher {
    /// The flags of `regex` must stand in its text, where [`super::expr::compile_regex`] writes
    /// them: the ending is read from there.
    pub fn new(regex: Regex) -> Self {
        let ending = ending(regex.as_str()).map(Box::new);
        Self { regex, ending }
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        if let Some((ending, before)) = self.ending.as_deref() {
            let Some(at) = ending.find(text.as_bytes()) else {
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

/// [`Matcher::ending`]; none, unread, for a pattern it can't help or too long to read twice.
fn ending(pattern: &str) -> Option<(Finder<'static>, u128)> {
    let anchored = pattern.starts_with('^') || pattern.ends_with('$');
    if anchored || pattern.len() > 256 || !pattern.contains(['+', '*', '?', '{']) {
        return None;
    }
    let hir = regex_syntax::parse(pattern).ok()?;
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let parts = parts.iter().map(Hir::kind);
    let parts = Vec::from_iter(parts.filter(|p| !matches!(p, HirKind::Look(_))));
    if let [.., HirKind::Repetition(run), HirKind::Literal(ending)] = &parts[..]
        && let HirKind::Class(Class::Unicode(class)) = run.sub.kind()
        && !matches!(parts[0], HirKind::Literal(_))
    {
        let holds = |c: char| class.iter().any(|r| r.start() <= c && c <= r.end());
        let covered = std::str::from_utf8(&ending.0).is_ok_and(|e| e.chars().all(holds));
        let whole = parts.len() == 2 && run.min <= 1 && hir.properties().look_set().is_empty();
        let ascii = class.iter().flat_map(|r| r.start()..=r.end().min('\x7f'));
        let before = ascii.fold(0, |bits, c| bits | (u128::from(whole) << u32::from(c)));
        return covered.then(|| (Finder::new(&ending.0).into_owned(), before));
    }
    None
}
