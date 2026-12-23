//! Regular expressions a client sends (`REGEX`, `REPLACE`, `sh:pattern`): the one place that
//! builds, keeps and searches with them.
//!
//! A compiled pattern is storage of the request that needs it. It is charged to that request
//! before it is built, at the most a build can hold ([`build::ceiling`]), then at what it holds,
//! for as long as anything holds it. The tables a search fills belong to no pattern: there is one
//! set for each core ([`Tables`]), lent for a search.
mod build;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::hash::{Hash, RandomState};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use hashbrown::{Equivalent, HashMap};
use memchr::memmem::Finder;
use nrese_exec::{Budget, BudgetExceeded, Reservation};
use regex_automata::util::iter::Searcher;
use regex_automata::{Input, meta};
use regex_syntax::hir::{Class, Hir, HirKind, Look};

use crate::{CancellationToken, Resources};

/// A limit of this engine on one pattern: no error in the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PatternLimit {
    #[error("is a regular expression of more than {} KiB: a limit of this engine, not an error in the expression", build::TEXT >> 10)]
    Text,
    #[error(
        "is a regular expression that nests groups too deeply: a limit of this engine, not an error in the expression"
    )]
    Nesting,
    #[error(
        "is a regular expression with too many large character classes (such as \\W or \\p{{L}}): a limit of this engine, not an error in the expression"
    )]
    Classes,
    #[error("is a regular expression that compiles to more than {} MiB: a limit of this engine, not an error in the expression", build::PROGRAM >> 20)]
    Program,
}

/// Why a pattern isn't there to match with.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PatternError {
    #[error("isn't a valid regular expression")]
    Invalid,
    #[error(transparent)]
    Limit(PatternLimit),
    #[error(transparent)]
    Memory(BudgetExceeded),
    #[error("was not compiled: the request was stopped")]
    Stopped,
}

/// A compiled pattern, charged while it lives.
#[derive(Debug)]
pub struct Pattern {
    regex: meta::Regex,
    id: u64,
    /// Its ending where the characters before it could also be it (`\w+ing`): there the library,
    /// which looks for the first start, reads all of a text. With the ASCII characters, as bits,
    /// that directly before it make a match.
    ending: Option<(Finder<'static>, u128)>,
    /// The fixed text that is the whole pattern.
    fixed: Option<Finder<'static>>,
    groups: usize,
    /// Its own tables, one for all threads in turn, where its groups make them large.
    own: Option<Box<Mutex<meta::Cache>>>,
    /// Dropped last.
    _held: Reservation,
}

impl Pattern {
    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        if let Some(fixed) = &self.fixed {
            return fixed.find(text.as_bytes()).is_some();
        }
        if let Some((ending, before)) = &self.ending {
            let Some(at) = ending.find(text.as_bytes()) else {
                return false;
            };
            let last = text.as_bytes()[..at].last();
            if last.is_some_and(|&b| b < 128 && (before >> b) & 1 == 1) {
                return true;
            }
        }
        let input = Input::new(text).earliest(true);
        Tables::lend(self, text.len(), |cache| {
            self.regex.search_half_with(cache, &input).is_some()
        })
    }

    /// The groups of the pattern as it is written.
    pub(super) fn groups(&self) -> usize {
        self.groups
    }

    /// `text` with every match replaced: `replacement` as `Captures::interpolate_string` reads it.
    pub(super) fn replace_all(&self, text: &str, replacement: &str) -> String {
        Tables::lend(self, text.len(), |cache| {
            // Without a `$` only the places are asked for.
            let mut found = (replacement.contains('$')).then(|| self.regex.create_captures());
            let mut searcher = Searcher::new(Input::new(text));
            let (mut out, mut last) = (String::with_capacity(text.len()), 0);
            while let Some(at) = searcher.advance(|input| {
                Ok(match &mut found {
                    Some(found) => {
                        self.regex.search_captures_with(cache, input, found);
                        found.get_match()
                    }
                    None => self.regex.search_with(cache, input),
                })
            }) {
                out.push_str(&text[last..at.start()]);
                match &found {
                    Some(found) => found.interpolate_string_into(text, replacement, &mut out),
                    None => out.push_str(replacement),
                }
                last = at.end();
            }
            out.push_str(&text[last..]);
            out
        })
    }
}

/// The tables searches fill, of the last few patterns searched with on a core: one set for each
/// core, for all requests together. The library holds each table to its limit.
#[derive(Default)]
struct Tables {
    kept: Vec<(u64, meta::Cache)>,
    /// The last pattern searched with.
    last: usize,
    /// The bytes searched since [`Self::KEPT`] was looked at.
    searched: usize,
}

/// On cache lines of its own: each core writes to its set for every text.
#[derive(Default)]
#[repr(align(128))]
struct Core(parking_lot::Mutex<Tables>);

impl Tables {
    /// How many patterns' tables a core keeps, and how many bytes of them: past that only the
    /// last pattern's stay.
    const PATTERNS: usize = 4;
    const KEPT: usize = 2 << 20;

    /// A set that is free: the thread's own, else any, else it waits for its own.
    #[inline]
    fn take() -> parking_lot::MutexGuard<'static, Self> {
        static ALL: LazyLock<Box<[Core]>> = LazyLock::new(|| {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            (0..cores).map(|_| Core::default()).collect()
        });
        static THREADS: AtomicUsize = AtomicUsize::new(0);
        thread_local!(static OWN: Cell<usize> = const { Cell::new(usize::MAX) });
        let all: &[Core] = &ALL;
        if OWN.get() == usize::MAX {
            OWN.set(THREADS.fetch_add(1, Relaxed) % all.len());
        }
        let own = &all[OWN.get()].0;
        own.try_lock().unwrap_or_else(|| {
            let free = all.iter().find_map(|core| core.0.try_lock());
            free.unwrap_or_else(|| own.lock())
        })
    }

    /// Runs `search`, over `bytes` of text, on `pattern`'s tables.
    #[inline]
    fn lend<T>(pattern: &Pattern, bytes: usize, search: impl FnOnce(&mut meta::Cache) -> T) -> T {
        if let Some(own) = &pattern.own {
            return search(&mut own.lock().unwrap_or_else(PoisonError::into_inner));
        }
        let mut tables = Self::take();
        let last = tables.last;
        if (tables.kept.get(last)).is_none_or(|(id, _)| *id != pattern.id) {
            tables.find(pattern);
        }
        let last = tables.last;
        let found = search(&mut tables.kept[last].1);
        tables.searched += bytes;
        if tables.searched >= 8 << 10 {
            tables.searched = 0;
            let kept = tables.kept.iter().map(|(_, cache)| cache.memory_usage());
            if kept.sum::<usize>() > Self::KEPT {
                tables.kept.swap(0, last);
                tables.kept.truncate(1);
                tables.last = 0;
            }
        }
        found
    }

    /// Makes `pattern`'s tables the last, in the place of the longest there where none is free.
    fn find(&mut self, pattern: &Pattern) {
        let known = self.kept.iter().position(|(id, _)| *id == pattern.id);
        self.last = known.unwrap_or_else(|| {
            if self.kept.len() == Self::PATTERNS {
                self.kept.remove(0);
            }
            self.kept.push((pattern.id, pattern.regex.create_cache()));
            self.kept.len() - 1
        });
    }
}

/// A pattern as a request writes it: its text, its flags, and whether its groups are asked for.
type Written = (String, String, bool);
/// What a request has of it: the pattern, or that it is invalid, charged for its text.
type Known = Result<Arc<Pattern>, Reservation>;

/// [`Written`], borrowed: a row looks its pattern up without a copy of it.
#[derive(Hash)]
struct Asked<'a>(&'a str, &'a str, bool);

impl Equivalent<Written> for Asked<'_> {
    fn equivalent(&self, key: &Written) -> bool {
        (self.0, self.1, self.2) == (key.0.as_str(), key.1.as_str(), key.2)
    }
}

type KnownPatterns = HashMap<Written, Known, RandomState>;

fn forget_unused(known: &mut KnownPatterns) {
    known.retain(|_, known| known.as_ref().is_ok_and(|p| Arc::strong_count(p) > 1));
    known.shrink_to_fit();
}

/// The patterns of one request, each built once.
#[derive(Debug, Default)]
pub struct Patterns {
    /// `None`: nobody pays (an evaluator outside a request).
    budget: Option<Arc<Budget>>,
    cancellation: Option<CancellationToken>,
    known: Mutex<KnownPatterns>,
}

impl Patterns {
    pub fn of(resources: &Resources) -> Self {
        Self::within(
            Arc::new(resources.memory.part()),
            resources.cancellation.clone(),
        )
    }

    pub(super) fn within(budget: Arc<Budget>, cancellation: Option<CancellationToken>) -> Self {
        Self {
            budget: Some(budget),
            cancellation,
            known: Mutex::default(),
        }
    }

    pub fn cancellation(&self) -> Option<&CancellationToken> {
        self.cancellation.as_ref()
    }

    /// Lets go of the patterns nobody uses; they can be built again.
    pub fn forget_unused(&self) {
        forget_unused(&mut self.known.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Whether the request is stopped: it is asked for each pattern, built or not.
    pub(super) fn stopped(&self) -> bool {
        let token = self.cancellation.as_ref();
        token.is_some_and(CancellationToken::is_cancelled)
    }

    /// The pattern `text` with `flags` (XPath's: i, s, m, x, and q, the text is a literal
    /// string: with it only i still applies, F&O 3.1 §5.6.1); `capture`: its groups are asked
    /// for. One is built at a time, and a request that is stopped gets none.
    pub fn get(
        &self,
        text: &str,
        flags: &str,
        capture: bool,
    ) -> Result<Arc<Pattern>, PatternError> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // After the wait for a pattern that another thread builds.
        if self.stopped() {
            return Err(PatternError::Stopped);
        }
        if let Some(known) = known.get(&Asked(text, flags, capture)) {
            return known
                .as_ref()
                .map_or(Err(PatternError::Invalid), |p| Ok(Arc::clone(p)));
        }
        if flags.contains(|flag: char| !"ismxq".contains(flag)) {
            return Err(PatternError::Invalid);
        }
        // As it is built: each flag that applies as `(?i)` in front, and escaped under q.
        let literal = flags.contains('q');
        let escaped = |&c: &char| literal && regex_syntax::is_meta_character(c);
        let built = text.len() + 4 * applied(flags).count() + text.chars().filter(escaped).count();
        if built > build::TEXT {
            return Err(PatternError::Limit(PatternLimit::Text));
        }
        let budget = match &self.budget {
            Some(budget) => Arc::clone(budget),
            None => Arc::new(Budget::unlimited()),
        };
        // Its key, its fixed text and its place in the map, which grows to twice its size.
        let kept = 2 * (text.len() + flags.len()) + 4 * size_of::<(Written, Known)>();
        // A short text is built small first: few need more, and a small query has room for it.
        let mut program = match built <= build::SHORT {
            true => build::SMALL,
            false => build::PROGRAM,
        };
        let compiled = loop {
            if self.stopped() {
                return Err(PatternError::Stopped);
            }
            let ceiling = build::ceiling(built, program) + 2 * built + kept;
            if budget.remaining() < ceiling {
                forget_unused(&mut known);
            }
            let mut held = Reservation::new(Arc::clone(&budget));
            held.charge(ceiling).map_err(PatternError::Memory)?;
            match self.compile(text, flags, capture, program, held, kept) {
                Err((PatternError::Limit(PatternLimit::Program), _))
                    if program < build::PROGRAM =>
                {
                    program = build::PROGRAM;
                }
                compiled => break compiled,
            }
        };
        let written = || (text.to_owned(), flags.to_owned(), capture);
        match compiled {
            Ok(pattern) => {
                let pattern = Arc::new(pattern);
                known.insert(written(), Ok(Arc::clone(&pattern)));
                Ok(pattern)
            }
            Err((PatternError::Invalid, mut held)) => {
                held.resize(kept).map_err(PatternError::Memory)?;
                known.insert(written(), Err(held));
                Err(PatternError::Invalid)
            }
            Err((error, _)) => Err(error),
        }
    }

    /// Builds the pattern, its program within `program`, within what `held` covers, then holds
    /// what it takes and `beside`.
    fn compile(
        &self,
        text: &str,
        flags: &str,
        capture: bool,
        program: usize,
        mut held: Reservation,
        beside: usize,
    ) -> Result<Pattern, (PatternError, Reservation)> {
        let literal = flags.contains('q');
        let mut written = String::new();
        for flag in applied(flags) {
            written.extend(["(?", flag.encode_utf8(&mut [0; 4]), ")"]);
        }
        match literal {
            true => regex_syntax::escape_into(text, &mut written),
            false => written.push_str(text),
        }
        let built = build::build(&written, capture, program, &|| self.stopped());
        let build::Built { regex, hir } = match built {
            Ok(built) => built,
            Err(error) => return Err((error, held)),
        };
        let ending = ending(&hir);
        let fixed = match hir.kind() {
            HirKind::Literal(text) => Some(Finder::new(&text.0).into_owned()),
            _ => None,
        };
        let groups = hir.properties().explicit_captures_len();
        drop((hir, written));
        // The slowest search has a row for each state with a place for each group's two ends, twice; a
        // state takes at least 48 bytes of the program, forwards and backwards.
        let program = regex.memory_usage();
        let slots = regex.group_info().slot_len();
        let rows = program / 3 * slots;
        if let Err(refused) = held.resize(program + rows + 8 * slots + beside + OUTSIDE) {
            return Err((PatternError::Memory(refused), held));
        }
        static MADE: AtomicU64 = AtomicU64::new(0);
        Ok(Pattern {
            id: MADE.fetch_add(1, Relaxed),
            own: (capture && rows > build::PROGRAM)
                .then(|| Box::new(Mutex::new(regex.create_cache()))),
            ending,
            fixed,
            groups,
            regex,
            _held: held,
        })
    }
}

/// The flags of `flags` that a pattern is built with: under q only i applies.
fn applied(flags: &str) -> impl Iterator<Item = char> {
    let literal = flags.contains('q');
    (flags.chars()).filter(move |&flag| flag == 'i' || (flag != 'q' && !literal))
}

/// What a pattern holds beside what the library reports: its settings, and the heads of its pool.
const OUTSIDE: usize = 12 << 10;

/// [`Pattern::ending`], of a pattern it can help.
fn ending(hir: &Hir) -> Option<(Finder<'static>, u128)> {
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let (first, last) = (parts.first()?.kind(), parts.last()?.kind());
    // Anchored, it reads one end of a text only.
    if matches!(first, HirKind::Look(Look::Start)) || matches!(last, HirKind::Look(Look::End)) {
        return None;
    }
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
