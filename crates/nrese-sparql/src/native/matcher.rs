//! Whether a text matches a pattern, for callers that don't ask where it does.
use memchr::memmem::Finder;
use regex::Regex;
use regex_syntax::hir::{Class, Hir, HirKind};

/// A pattern, and its ending where the characters before it could also be it (`\w+ing`): there
/// the library, which looks for the first start, reads all of a text.
#[derive(Debug, Clone)]
pub struct Matcher {
    regex: Regex,
    ending: Option<Box<Finder<'static>>>,
}

impl Matcher {
    pub fn new(regex: Regex) -> Self {
        let ending = ending(regex.as_str()).map(Box::new);
        Self { regex, ending }
    }

    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        let ended = |ending: &Finder<'_>| ending.find(text.as_bytes()).is_some();
        self.ending.as_deref().is_none_or(ended) && self.regex.is_match(text)
    }
}

/// [`Matcher::ending`]; none, unread, for a pattern it can't help or too long to read twice.
fn ending(pattern: &str) -> Option<Finder<'static>> {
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
        return covered.then(|| Finder::new(&ending.0).into_owned());
    }
    None
}
