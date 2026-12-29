//! Regular expressions a client sends (`REGEX`, `REPLACE`, `sh:pattern`): the one place that
//! builds, keeps and searches with them.
//!
//! A compiled pattern is storage of the request that needs it. It is charged to that request
//! before it is built, at the most a build can hold ([`build::ceiling`]), then at what it holds,
//! for as long as anything holds it. The tables its searches fill aren't charged, but for the
//! large ones that many groups make ([`Pattern::own`]).
mod build;
mod fixed;
#[cfg(test)]
mod tests;

use std::hash::{Hash, RandomState};
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use hashbrown::{Equivalent, HashMap};
use memchr::memmem::Finder;
use nrese_exec::{Budget, BudgetExceeded, Reservation};
use regex_automata::util::{iter::Searcher, pool::Pool};
use regex_automata::{Input, meta};
use regex_syntax::hir::HirKind;

use self::fixed::Told;
use crate::{CancellationToken, Resources};

/// How large one regular expression may be; 0 is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatternLimits {
    /// The bytes of its text.
    pub text: usize,
    /// The steps that expanding and joining its character classes and alternatives takes, by an estimate
    /// that is rather too high (`budgets.pattern_work` in the configuration reference).
    pub work: usize,
}

impl PatternLimits {
    /// A list of some 29,000 words, whose build reserves 265 MiB; and what takes under a second, by
    /// measurement of the slowest found.
    pub const DEFAULT: Self = Self {
        text: 1 << 18,
        work: 1 << 27,
    };
}

impl Default for PatternLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A limit of this engine on one pattern: no error in the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PatternLimit {
    #[error(
        "is a regular expression of more than {0} bytes (budgets.pattern_text, which the server's operator can raise): a limit of this engine, not an error in the expression"
    )]
    Text(usize),
    #[error(
        "is a regular expression that nests groups too deeply: a limit of this engine, not an error in the expression"
    )]
    Nesting,
    #[error(
        "is a regular expression whose character classes (such as \\W or \\p{{L}}) and alternatives take too much work to compile (budgets.pattern_work, which the server's operator can raise): a limit of this engine, not an error in the expression"
    )]
    Work,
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

/// The tables of searches, one set for each thread that searches at once: uncharged.
type Tables =
    Pool<meta::Cache, Box<dyn Fn() -> meta::Cache + Send + Sync + UnwindSafe + RefUnwindSafe>>;

/// A pattern for whoever searches with it many times, a filter or a shape: a clone of the library's,
/// whose tables go when it does.
#[derive(Debug)]
pub struct Matcher {
    regex: meta::Regex,
    literal: Option<Arc<Literal>>,
    shortened: Option<fixed::Shortened>,
    /// What the rest is charged to.
    _pattern: Arc<Pattern>,
}

impl Matcher {
    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        let known = self.literal.as_deref().and_then(|l| self.told(l, text));
        known.unwrap_or_else(|| self.regex.is_match(text))
    }

    /// What `literal` tells by itself, or with the pattern without its run.
    fn told(&self, literal: &Literal, text: &str) -> Option<bool> {
        let Literal::Fixed(fixed) = literal else {
            return literal.decides(text);
        };
        match (fixed.tells(text), &self.shortened, &fixed.start) {
            (Told::Known(known), ..) => Some(known),
            (Told::From(at), Some(shortened), Some(start)) => shortened.tells(start, text, at),
            _ => None,
        }
    }
}

/// A fixed text that decides for many texts whether a pattern matches, without a search.
#[derive(Debug)]
enum Literal {
    /// The whole pattern.
    Whole(Finder<'static>),
    /// One in it, with what it tells.
    Fixed(fixed::Fixed),
}

impl Literal {
    #[inline]
    fn decides(&self, text: &str) -> Option<bool> {
        match self {
            Self::Whole(fixed) => Some(fixed.find(text.as_bytes()).is_some()),
            Self::Fixed(fixed) => match fixed.tells(text) {
                Told::Known(known) => Some(known),
                _ => None,
            },
        }
    }
}

/// A compiled pattern, charged while it lives.
#[derive(Debug)]
pub(super) struct Pattern {
    regex: meta::Regex,
    literal: Option<Arc<Literal>>,
    groups: usize,
    /// Those of its searches outside a [`Matcher`]; without, each makes them and lets them go.
    tables: OnceLock<Tables>,
    /// Its own tables, one for all threads in turn, where its groups make them large.
    own: Option<Box<Mutex<meta::Cache>>>,
    /// Dropped last.
    _held: Reservation,
}

impl Pattern {
    pub(super) fn is_match(&self, text: &str) -> bool {
        let known = self.literal.as_deref().and_then(|l| l.decides(text));
        let input = Input::new(text).earliest(true);
        known.unwrap_or_else(|| {
            self.lend(|cache| self.regex.search_half_with(cache, &input).is_some())
        })
    }

    fn lend<T>(&self, search: impl FnOnce(&mut meta::Cache) -> T) -> T {
        match (&self.own, self.tables.get()) {
            (Some(own), _) => search(&mut own.lock().unwrap_or_else(PoisonError::into_inner)),
            (None, Some(tables)) => search(&mut tables.get()),
            (None, None) => search(&mut self.regex.create_cache()),
        }
    }

    fn tables(&self) -> Tables {
        let regex = self.regex.clone();
        Pool::new(Box::new(move || regex.create_cache()))
    }

    /// The groups of the pattern as it is written.
    pub(super) fn groups(&self) -> usize {
        self.groups
    }

    /// `text` with every match replaced: `replacement` as `Captures::interpolate_string` reads it.
    pub(super) fn replace_all(&self, text: &str, replacement: &str) -> String {
        self.lend(|cache| {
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
    budget: Arc<Budget>,
    /// For what a search can do without: a refusal isn't the request's.
    beside: OnceLock<Option<Arc<Budget>>>,
    cancellation: Option<CancellationToken>,
    limits: PatternLimits,
    known: Mutex<KnownPatterns>,
    /// How many have tables of their own.
    shared: AtomicUsize,
}

impl Default for Patterns {
    /// Nobody pays: an evaluator outside a request.
    fn default() -> Self {
        Self::within(Arc::new(Budget::unlimited()), None, PatternLimits::DEFAULT)
    }
}

impl Patterns {
    pub fn of(resources: &Resources) -> Self {
        Self::within(
            Arc::new(resources.memory.part()),
            resources.cancellation.clone(),
            resources.pattern_limits,
        )
    }

    pub(super) fn within(
        budget: Arc<Budget>,
        cancellation: Option<CancellationToken>,
        limits: PatternLimits,
    ) -> Self {
        Self {
            budget,
            beside: OnceLock::new(),
            cancellation,
            limits,
            known: Mutex::default(),
            shared: AtomicUsize::new(0),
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

    /// The pattern of `text` with `flags`, for many searches.
    pub fn matcher(&self, text: &str, flags: &str) -> Result<Matcher, PatternError> {
        let pattern = self.get(text, flags, false)?;
        let starts = match pattern.literal.as_deref() {
            Some(Literal::Fixed(fixed)) => fixed.start.as_ref().is_some_and(|start| !start.ends),
            _ => false,
        };
        let shortened = (starts && text.len() <= fixed::Shortened::MOST)
            .then(|| {
                self.beside
                    .get_or_init(|| self.budget.unrecorded_beside().map(Arc::new))
            })
            .and_then(Option::as_ref)
            .map(|beside| {
                let program = pattern.regex.memory_usage().min(build::PROGRAM);
                fixed::Shortened::new(written(text, flags), program, Arc::clone(beside))
            });
        Ok(Matcher {
            regex: pattern.regex.clone(),
            literal: pattern.literal.clone(),
            shortened,
            _pattern: pattern,
        })
    }

    /// The pattern `text` with `flags` (XPath's: i, s, m, x, and q, the text is a literal
    /// string: with it only i still applies, F&O 3.1 §5.6.1); `capture`: its groups are asked
    /// for. One is built at a time, and a request that is stopped gets none.
    pub(super) fn get(
        &self,
        text: &str,
        flags: &str,
        capture: bool,
    ) -> Result<Arc<Pattern>, PatternError> {
        self.find(text, flags, capture, 0)
    }

    /// [`Self::get`], of a pattern that keeps its tables where fewer than `sharing` of the request do.
    pub(super) fn find(
        &self,
        text: &str,
        flags: &str,
        capture: bool,
        sharing: usize,
    ) -> Result<Arc<Pattern>, PatternError> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        // After the wait for a pattern that another thread builds.
        if self.stopped() {
            return Err(PatternError::Stopped);
        }
        let asked = Asked(text, flags, capture);
        if let Some(known) = known.get(&asked) {
            let pattern = known.as_ref().map_err(|_| PatternError::Invalid)?;
            self.keep_tables(pattern, sharing);
            return Ok(Arc::clone(pattern));
        }
        if flags.contains(|flag: char| !"ismxq".contains(flag)) {
            return Err(PatternError::Invalid);
        }
        // As it is built: each flag that applies as `(?i)` in front, and escaped under q.
        let literal = flags.contains('q');
        let escaped = |&c: &char| literal && regex_syntax::is_meta_character(c);
        let built = text.len() + 4 * applied(flags).count() + text.chars().filter(escaped).count();
        let most = self.limits.text;
        if most > 0 && built.max(flags.len()) > most {
            return Err(PatternError::Limit(PatternLimit::Text(most)));
        }
        // Those nobody uses leave half of the memory to a sort that comes after them, if they are of like
        // size: from a quarter on they are looked for whenever the map is full, not for each pattern.
        let quarter = self.budget.remaining() / 3;
        if known.len() == known.capacity() && self.budget.used() > quarter {
            forget_unused(&mut known);
        }
        // Its key, its fixed text and its place in the map, which grows to twice its size.
        let kept = 2 * (text.len() + flags.len()) + 4 * size_of::<(Written, Known)>();
        let ceiling = |program| build::ceiling(built, program) + 2 * built + kept;
        // A short text is built small first, so that others find room beside it, unless there is plenty:
        // few need more, and one that does is then built twice.
        let mut reserved = Reservation::new(Arc::clone(&self.budget));
        let most = ceiling(build::PROGRAM);
        let large = built > build::SHORT
            || self.budget.remaining() / 16 >= most && reserved.charge(most).is_ok();
        let mut program = if large { build::PROGRAM } else { build::SMALL };
        let mut forget = || forget_unused(&mut known);
        let compiled = loop {
            if self.stopped() {
                return Err(PatternError::Stopped);
            }
            let none = Reservation::new(Arc::clone(&self.budget));
            let mut held = std::mem::replace(&mut reserved, none);
            let mut room = |held: &mut Reservation, bytes| {
                if held.bytes() + self.budget.remaining() < bytes {
                    forget();
                }
                held.resize(bytes).map_err(PatternError::Memory)
            };
            room(&mut held, ceiling(program))?;
            match self.compile(&asked, program, held, kept, &mut room) {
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
                self.keep_tables(&pattern, sharing);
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

    /// Gives `pattern` tables of its own, where fewer than `sharing` patterns have them.
    fn keep_tables(&self, pattern: &Pattern, sharing: usize) {
        if sharing > 0 && pattern.own.is_none() && pattern.tables.get().is_none() {
            let shared = self.shared.load(Relaxed);
            if shared < sharing && pattern.tables.set(pattern.tables()).is_ok() {
                self.shared.store(shared + 1, Relaxed);
            }
        }
    }

    /// Builds the pattern, its program within `program`, within what `held` covers and `room` adds,
    /// then holds what it takes and `beside`.
    fn compile(
        &self,
        &Asked(text, flags, capture): &Asked<'_>,
        program: usize,
        mut held: Reservation,
        beside: usize,
        room: &mut dyn FnMut(&mut Reservation, usize) -> Result<(), PatternError>,
    ) -> Result<Pattern, (PatternError, Reservation)> {
        let written = written(text, flags);
        let mut more = |bytes| {
            let bytes = held.bytes() + bytes;
            room(&mut held, bytes)
        };
        let work = self.limits.work;
        let built = build::build(&written, capture, program, work, &mut more, &|| {
            self.stopped()
        });
        let build::Built { regex, hir } = match built {
            Ok(built) => built,
            Err(error) => return Err((error, held)),
        };
        let literal = match hir.kind() {
            HirKind::Literal(text) => Some(Literal::Whole(Finder::new(&text.0).into_owned())),
            _ => fixed::Fixed::of(&hir).map(Literal::Fixed),
        };
        let told = match &literal {
            Some(Literal::Fixed(fixed)) => fixed.bytes(),
            _ => 0,
        };
        let groups = hir.properties().explicit_captures_len();
        drop(written);
        // The slowest search has a row for each state with a place for each group's two ends, twice.
        // They are counted where they may be many: a state takes 24 bytes of the program at least.
        let program = regex.memory_usage();
        let slots = regex.group_info().slot_len();
        let mut rows = program * 2 / 3 * slots;
        if capture && rows > build::PROGRAM {
            rows = 16 * slots * build::states(&hir);
        }
        let own = capture && rows > build::PROGRAM;
        drop(hir);
        let taken = if own { rows + TABLES } else { 0 };
        if let Err(refused) = room(
            &mut held,
            program + taken + 8 * slots + told + beside + OUTSIDE,
        ) {
            return Err((refused, held));
        }
        Ok(Pattern {
            own: own.then(|| Box::new(Mutex::new(regex.create_cache()))),
            tables: OnceLock::new(),
            literal: literal.map(Arc::new),
            groups,
            regex,
            _held: held,
        })
    }
}

/// The pattern as it is built: each flag that applies as `(?i)` in front, and escaped under q.
fn written(text: &str, flags: &str) -> String {
    let mut written = String::new();
    for flag in applied(flags) {
        written.extend(["(?", flag.encode_utf8(&mut [0; 4]), ")"]);
    }
    match flags.contains('q') {
        true => regex_syntax::escape_into(text, &mut written),
        false => written.push_str(text),
    }
    written
}

/// The flags of `flags` that a pattern is built with, each once: under q only i applies.
fn applied(flags: &str) -> impl Iterator<Item = char> {
    let known = if flags.contains('q') { "i" } else { "ismx" };
    known.chars().filter(move |&flag| flags.contains(flag))
}

/// What a pattern holds beside what the library reports: its settings, and the heads of its pool.
const OUTSIDE: usize = 16 << 10;
/// The most that the tables of a pattern hold beside what its groups add: three tables, each held to
/// 1 MiB of what is in use, and keeping more.
const TABLES: usize = 9 << 20;

/// Whether a replacement names a group, as [`xpath_replacement`] reads it: `$1`, or `$01`. `$0` is
/// the match itself, and an escaped `$` a character.
pub(super) fn names_a_group(mut replacement: &str) -> bool {
    while let Some(at) = replacement.find(['\\', '$']) {
        let escape = replacement[at..].starts_with('\\');
        replacement = &replacement[at + 1..];
        if escape {
            let mut chars = replacement.chars();
            chars.next();
            replacement = chars.as_str();
        } else if (replacement.trim_start_matches('0')).starts_with(|c: char| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// XPath's replacement string (F&O 3.1 `fn:replace`) for a pattern with `groups` capturing
/// groups, in the `regex` crate's syntax: `\$` and `\\` are a literal `$` and `\`; `$` and
/// the digits after it are the number N of a group: N at most `groups` (0: the whole
/// match) that group, N above `groups` but at most 9 the empty string, else the last digit
/// literal and the rest read again. Any other `$` or `\` is an error (FORX0004): `None`.
pub(super) fn xpath_replacement(replacement: &str, groups: usize) -> Option<String> {
    let mut out = String::with_capacity(replacement.len() + 8);
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                '$' => out.push_str("$$"),
                '\\' => out.push('\\'),
                _ => return None,
            },
            '$' => {
                let mut digits = String::new();
                while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                    digits.push(d);
                    chars.next();
                }
                if digits.is_empty() {
                    return None;
                }
                // The longest number that names a group (or is at most 9); the digits
                // after it are literal. A longer prefix is never a smaller number, so one
                // pass finds it (a first digit always is at most 9).
                let limit = groups.max(9);
                let (mut number, mut take) = (0, 0);
                for digit in digits.bytes() {
                    let next = number * 10 + usize::from(digit - b'0');
                    if next > limit {
                        break;
                    }
                    (number, take) = (next, take + 1);
                }
                if number <= groups {
                    out.push_str(&format!("${{{number}}}"));
                }
                out.push_str(&digits[take..]);
            }
            c => out.push(c),
        }
    }
    Some(out)
}
