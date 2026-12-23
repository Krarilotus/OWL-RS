//! Regular expressions a client sends (`REGEX`, `REPLACE`, `sh:pattern`): the one place that
//! builds, keeps and searches with them.
//!
//! A compiled pattern is storage of the request that needs it. It is charged to that request
//! before it is built, at the most a build can hold ([`build::ceiling`]), then at what it holds,
//! for as long as anything holds it. The tables its searches fill are the request's too
//! ([`Tables`]).
mod build;
#[cfg(test)]
mod tests;

use std::hash::{Hash, RandomState};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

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
    #[error(
        "is a regular expression of more than {0} bytes (budgets.pattern_text): a limit of this engine, not an error in the expression"
    )]
    Text(usize),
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
    /// The most that a byte its searches read adds to one of its tables.
    row: usize,
    tables: Arc<Tables>,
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
        Tables::lend(self, |cache, read| {
            *read += text.len();
            self.regex.search_half_with(cache, &input).is_some()
        })
    }

    /// The groups of the pattern as it is written.
    pub(super) fn groups(&self) -> usize {
        self.groups
    }

    /// `text` with every match replaced: `replacement` as `Captures::interpolate_string` reads it.
    pub(super) fn replace_all(&self, text: &str, replacement: &str) -> String {
        Tables::lend(self, |cache, read| {
            // Without a `$` only the places are asked for.
            let mut found = (replacement.contains('$')).then(|| self.regex.create_captures());
            let mut searcher = Searcher::new(Input::new(text));
            let (mut out, mut last) = (String::with_capacity(text.len()), 0);
            while let Some(at) = searcher.advance(|input| {
                // Each may read on to the end of the text.
                *read += text.len() - input.start();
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

/// The tables the searches of one request fill: a seat for each of its threads, so that no request
/// waits for another's search.
#[derive(Debug)]
struct Tables {
    budget: Arc<Budget>,
    /// The same, for what the request can do without: its refusals aren't the request's.
    spare: Arc<Budget>,
    /// Made with the first pattern that needs them; the first then stays paid for.
    seats: OnceLock<Box<[Seat]>>,
    /// The thread that the first seat is of: the one that made this, then the last that ended an
    /// operator.
    first: AtomicUsize,
}

static THREADS: AtomicUsize = AtomicUsize::new(0);
thread_local!(static THREAD: usize = THREADS.fetch_add(1, Relaxed));

/// On cache lines of its own: each thread writes to its seat for every text.
#[derive(Debug, Default)]
#[repr(align(128))]
struct Seat(parking_lot::Mutex<Taken>);

/// What a thread searches with.
#[derive(Debug, Default)]
struct Taken {
    /// The tables of each pattern it has searched with, by [`Pattern::id`].
    sets: Vec<Set>,
    /// The last searched with.
    last: usize,
    /// The bytes its searches may have read since its tables were looked at.
    unseen: usize,
    /// What the sets are charged, and [`Tables::ALLOWANCE`] for what a search adds to them. `None`:
    /// nobody searches here. Dropped last.
    held: Option<Reservation>,
}

#[derive(Debug)]
struct Set {
    id: u64,
    cache: Box<meta::Cache>,
    /// What a byte read may add to them.
    row: usize,
    /// What its report leaves out: heads, and the names of the groups, shared with the pattern.
    beside: usize,
    charged: usize,
}

impl Tables {
    /// The most the tables of a pattern hold, and so the most a search adds to them: three tables,
    /// each held to 1 MiB of what is in use and keeping about 2 MB, and what groups add.
    const ALLOWANCE: usize = 7 << 20;
    /// How many bytes are searched between two looks.
    const LOOK: usize = 1 << 8;

    fn new(budget: Arc<Budget>) -> Self {
        let spare = budget.unrecorded_beside().map(Arc::new);
        Self {
            spare: spare.unwrap_or_else(|| Arc::clone(&budget)),
            budget,
            seats: OnceLock::new(),
            first: AtomicUsize::new(THREAD.with(|own| *own)),
        }
    }

    /// Makes the seats, and pays for the first: [`Self::take`] always has one.
    fn open(&self) -> Result<(), BudgetExceeded> {
        if self.seats.get().is_some() {
            return Ok(());
        }
        let mut held = Reservation::new(Arc::clone(&self.spare));
        if held.charge(Self::ALLOWANCE).is_err() {
            held = Reservation::new(Arc::clone(&self.budget));
            held.charge(Self::ALLOWANCE)?;
        }
        self.seats.get_or_init(|| {
            let threads = 0..=rayon::current_num_threads();
            let mut seats: Box<[Seat]> = threads.map(|_| Seat::default()).collect();
            seats[0].0.get_mut().held = Some(held);
            seats
        });
        Ok(())
    }

    /// The thread's own seat; where another has it, or there is no room to pay for it, the next that
    /// is free and paid for or can be; else the first, once the request's search there has ended.
    #[inline]
    fn take(&self) -> parking_lot::MutexGuard<'_, Taken> {
        let seats = self.seats.get().expect("made with the pattern");
        let own = THREAD.with(|own| own.wrapping_sub(self.first.load(Relaxed)));
        let from_own = |i| &seats[own.wrapping_add(i) % seats.len()].0;
        let mut free = (0..seats.len()).filter_map(|i| from_own(i).try_lock());
        let paid = free.find_map(|mut taken| taken.paid(&self.spare).then_some(taken));
        paid.unwrap_or_else(|| seats[0].0.lock())
    }

    /// Runs `search` on `pattern`'s tables; it adds the bytes it may read to what it is given.
    #[inline]
    fn lend<T>(pattern: &Pattern, search: impl FnOnce(&mut meta::Cache, &mut usize) -> T) -> T {
        if let Some(own) = &pattern.own {
            let mut own = own.lock().unwrap_or_else(PoisonError::into_inner);
            return search(&mut own, &mut 0);
        }
        let mut taken = pattern.tables.take();
        if (taken.sets.get(taken.last)).is_none_or(|set| set.id != pattern.id) {
            taken.turn(pattern);
        }
        let taken = &mut *taken;
        let found = search(&mut taken.sets[taken.last].cache, &mut taken.unseen);
        if taken.unseen >= Self::LOOK || taken.sets[taken.last].charged == 0 {
            taken.look();
        }
        found
    }

    /// Gives back every seat but the first where nobody searches; `all`: the first's tables too.
    fn give_back(&self, all: bool) {
        for (i, seat) in self.seats.get().into_iter().flatten().enumerate() {
            match seat.0.try_lock() {
                Some(mut taken) if i > 0 => *taken = Taken::default(),
                Some(mut taken) if all => taken.clear(),
                _ => {}
            }
        }
    }
}

impl Taken {
    #[inline]
    fn paid(&mut self, spare: &Arc<Budget>) -> bool {
        self.held.is_some() || {
            let mut held = Reservation::new(Arc::clone(spare));
            self.held = held.charge(Tables::ALLOWANCE).is_ok().then_some(held);
            self.held.is_some()
        }
    }

    /// Makes `pattern`'s tables the last. Its first search with them is looked at.
    fn turn(&mut self, pattern: &Pattern) {
        self.look();
        let at = self.sets.binary_search_by_key(&pattern.id, |set| set.id);
        self.last = at.unwrap_or_else(|at| {
            let cache = Box::new(pattern.regex.create_cache());
            let heads = size_of::<meta::Cache>() + size_of::<Set>();
            let set = Set {
                id: pattern.id,
                cache,
                row: pattern.row,
                beside: 4 * heads + pattern.regex.group_info().memory_usage(),
                charged: 0,
            };
            self.sets.insert(at, set);
            at
        });
    }

    /// Charges what the last tables hold: up to four times what the library reports, and what it
    /// leaves out; or all they can, once they may have been full: the library empties them then, and
    /// reports what they are filled with again, not what they keep. Without room for it all tables
    /// go; the next search makes its own again.
    fn look(&mut self) {
        let bytes = std::mem::take(&mut self.unseen);
        let (Some(set), Some(held)) = (self.sets.get_mut(self.last), &mut self.held) else {
            return;
        };
        let before = set.charged.saturating_sub(set.beside) / 4;
        let now = set.beside
            + match bytes.saturating_mul(set.row) >= build::LAZY - before.min(build::LAZY) {
                true => Tables::ALLOWANCE,
                false => 4 * set.cache.memory_usage(),
            };
        if now > set.charged {
            match held.charge(now - set.charged) {
                Ok(()) => set.charged = now,
                Err(_) => self.clear(),
            }
        }
    }

    fn clear(&mut self) {
        self.sets = Vec::new();
        if let Some(held) = &mut self.held {
            held.release(held.bytes() - Tables::ALLOWANCE);
        }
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
#[derive(Debug)]
pub struct Patterns {
    tables: Arc<Tables>,
    cancellation: Option<CancellationToken>,
    /// The longest text, in bytes.
    text: usize,
    known: Mutex<KnownPatterns>,
}

impl Default for Patterns {
    /// Nobody pays: an evaluator outside a request.
    fn default() -> Self {
        Self::within(Arc::new(Budget::unlimited()), None, None)
    }
}

impl Patterns {
    /// The longest text where a request doesn't say ([`Resources::pattern_text`]): a list of some
    /// 29,000 words. A build at this length reserves 265 MiB; the longest measured of any took 0.8 s.
    pub const TEXT: usize = 1 << 18;

    pub fn of(resources: &Resources) -> Self {
        Self::within(
            Arc::new(resources.memory.part()),
            resources.cancellation.clone(),
            resources.pattern_text,
        )
    }

    pub(super) fn within(
        budget: Arc<Budget>,
        cancellation: Option<CancellationToken>,
        text: Option<usize>,
    ) -> Self {
        Self {
            tables: Arc::new(Tables::new(budget)),
            cancellation,
            text: match text {
                Some(0) => usize::MAX,
                text => text.unwrap_or(Self::TEXT),
            },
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

    /// Gives back what the threads of an operator searched with, once it has ended.
    pub(super) fn rest(&self) {
        self.tables.first.store(THREAD.with(|own| *own), Relaxed);
        self.tables.give_back(false);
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
        if built > self.text {
            return Err(PatternError::Limit(PatternLimit::Text(self.text)));
        }
        let budget = Arc::clone(&self.tables.budget);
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
                self.tables.give_back(true);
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
                if pattern.own.is_none() {
                    self.tables.open().map_err(PatternError::Memory)?;
                }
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
        let mut room = |bytes| held.charge(bytes).map_err(PatternError::Memory);
        let built = build::build(&written, capture, program, &mut room, &|| self.stopped());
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
        // `None` where a branch can never match, whatever the others do.
        let empty = hir.properties().minimum_len().is_none_or(|len| len == 0);
        drop(written);
        // The slowest search has a row for each state with a place for each group's two ends, twice.
        // They are counted where they may be many: a state takes 24 bytes of the program at least.
        let program = regex.memory_usage();
        // A state for each byte: a place for each kind of byte, 256 at most, and two bytes for each
        // state of the program, of 24 bytes at least. Where the library gives up on a fixed text or
        // an ending it reads a byte up to three times into one table; where the pattern matches the
        // empty text, any number of times: a table may be full at once.
        let row = 3 * (1200 + program / 12) + build::LAZY * usize::from(empty);
        let slots = regex.group_info().slot_len();
        let mut rows = program * 2 / 3 * slots;
        if capture && rows > build::PROGRAM {
            rows = 16 * slots * build::states(&hir);
        }
        let own = capture && rows > build::PROGRAM;
        drop(hir);
        let taken = if own { rows + Tables::ALLOWANCE } else { 0 };
        if let Err(refused) = held.resize(program + taken + 8 * slots + beside + OUTSIDE) {
            return Err((PatternError::Memory(refused), held));
        }
        static MADE: AtomicU64 = AtomicU64::new(0);
        Ok(Pattern {
            id: MADE.fetch_add(1, Relaxed),
            own: own.then(|| Box::new(Mutex::new(regex.create_cache()))),
            tables: Arc::clone(&self.tables),
            ending,
            fixed,
            groups,
            row,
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
const OUTSIDE: usize = 16 << 10;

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
