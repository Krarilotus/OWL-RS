//! From a pattern's text to its program, in stages that each stop at a limit, so that no text
//! makes a build hold more than [`ceiling`] or run on for long past a stop.
use nrese_xsd::owl::xpath::Flags;
use regex_automata::meta;
use regex_automata::nfa::thompson::{self, WhichCaptures};
use regex_syntax::hir::{self, Hir, HirKind, Look, literal::Extractor};

use super::read::{self, Read};
use super::{PatternError, PatternLimit, Wanted};

/// The program, forwards; as much again backwards.
pub(super) const PROGRAM: usize = 1 << 20;
/// The program of a text built small first.
pub(super) const SMALL: usize = 1 << 17;
/// The fixed texts a search table is made of, in bytes. A table takes up to 2 KiB for each byte, and
/// one of more texts than this is slower than the search without it.
const TABLE: usize = 1 << 10;
/// A longer text gets no table, unless it is a list of words: to look for its fixed texts multiplies
/// out what is optional, up to seconds for a long one.
const AIDED: usize = 4 << 10;
/// A match of at most so many bytes makes no large table: the library takes 250 texts at most.
const SHORT_MATCH: usize = 8;
/// A text this short is built small first ([`super::Patterns::find`]).
pub(super) const SHORT: usize = 128;
/// What the tables one search fills may hold, forwards and backwards each: with less, a counted
/// class (`^\w{1,20}$`) is searched for without them.
pub(super) const LAZY: usize = 1 << 20;

/// The most that building a text of `len` bytes holds, its program within `program`: the classes,
/// the programs and a table at their limits, and the syntax trees, linear in the text. A fit, with
/// room to spare, to the most found in a search for the worst text. Were that wrong, the limit on
/// a text bounds what it is wrong by.
pub(super) fn ceiling(len: usize, program: usize) -> usize {
    (4 << 20) + 5 * program + (len << 10)
}

pub(super) struct Built {
    pub regex: meta::Regex,
    pub hir: Hir,
    pub groups: usize,
}

/// Builds `text` to a program of at most `program` bytes in each direction, within [`ceiling`] and what
/// it asks of `room`, and within `work` steps for its classes, 0 for any number. One that is too large with
/// its alternatives kept whole for the choice between them is built as the library reads it, which may choose
/// another: a list of thousands that begin alike has an answer, mostly the same.
pub(super) fn build(
    text: &str,
    flags: Flags,
    wanted: Wanted,
    program: usize,
    work: usize,
    room: &mut dyn FnMut(usize) -> Result<(), PatternError>,
    stopped: &dyn Fn() -> bool,
) -> Result<Built, PatternError> {
    let mut choice = wanted != Wanted::Match;
    // What `room` gave for the classes of the first reading does for those of the second.
    let mut given = 0;
    loop {
        let mut asked = 0;
        let mut room = |more: usize| {
            asked += more;
            let beyond = asked.saturating_sub(given);
            given += beyond;
            if beyond > 0 { room(beyond) } else { Ok(()) }
        };
        let Read { hir, groups, whole } =
            read::read(text, flags, choice, work, &mut room, stopped)?;
        if stopped() {
            return Err(PatternError::Stopped);
        }
        let aided = text.len() <= AIDED || hir.properties().is_alternation_literal();
        match library(&hir, wanted == Wanted::Groups, program, aided) {
            Err(PatternError::Limit(PatternLimit::Program)) if whole && program >= PROGRAM => {
                choice = false;
            }
            regex => {
                let regex = regex?;
                return Ok(Built { regex, hir, groups });
            }
        }
    }
}

/// The library's pattern of `hir`, to a program of at most `program` bytes in each direction; `aided`: it
/// may look for fixed texts first.
pub(super) fn library(
    hir: &Hir,
    capture: bool,
    program: usize,
    aided: bool,
) -> Result<meta::Regex, PatternError> {
    let captures = match capture {
        true => WhichCaptures::All,
        false => WhichCaptures::Implicit,
    };
    let config = meta::Config::new()
        .nfa_size_limit(Some(program))
        .onepass_size_limit(Some(PROGRAM))
        .hybrid_cache_capacity(LAZY)
        // Its stack grows with the text and the groups, past what the tables of the others take.
        .backtrack(false)
        .auto_prefilter(aided && small_tables(hir))
        .which_captures(captures);
    meta::Builder::new()
        .configure(config)
        .build_from_hir(hir)
        .map_err(|error| match error.size_limit() {
            Some(_) => PatternError::Limit(PatternLimit::Program),
            None => PatternError::Invalid,
        })
}

/// The states of the program forwards, with every group, as [`build`] has the library make it.
pub(super) fn states(hir: &Hir) -> usize {
    let config = thompson::NFA::config()
        .nfa_size_limit(Some(PROGRAM))
        .shrink(false)
        .which_captures(WhichCaptures::All);
    let made = thompson::Compiler::new()
        .configure(config)
        .build_from_hir(hir);
    made.map_or(PROGRAM, |made| made.states().len())
}

/// Whether every set of fixed texts the library may make a search table of is small: those the
/// pattern starts with, and those any part of its top level and what follows it start with.
fn small_tables(mut hir: &Hir) -> bool {
    // Of a pattern that only starts at a text's start it makes none, and those of a short match
    // are short.
    let matched = hir.properties();
    if matched.look_set_prefix().contains(Look::Start)
        || matched.maximum_len().is_some_and(|len| len <= SHORT_MATCH)
    {
        return true;
    }
    while let HirKind::Capture(group) = hir.kind() {
        hir = &group.sub;
    }
    let small = |hir: &Hir| {
        let texts = Extractor::new().extract(hir);
        let bytes = |texts: &[hir::literal::Literal]| texts.iter().map(|t| t.len()).sum::<usize>();
        texts.literals().map(|texts| bytes(texts) <= TABLE)
    };
    match hir.kind() {
        HirKind::Concat(parts) => {
            parts.len() <= 32
                && (0..parts.len()).all(|i| {
                    small(&parts[i]).is_none_or(|part| {
                        part && small(&Hir::concat(parts[i..].to_vec())) != Some(false)
                    })
                })
        }
        _ => small(hir) != Some(false),
    }
}
