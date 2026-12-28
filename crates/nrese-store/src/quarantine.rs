//! The quarantine: the statements a bulk load could not read, kept per repository until
//! someone resolves them (docs/design/quarantine.md).
//!
//! - **What is kept.** Each statement verbatim, as the parser skipped it (a line of
//!   N-Triples or N-Quads, a Turtle or TriG statement up to its `.`, an outermost RDF/XML
//!   node element, an element of a JSON-LD document's array), with what reading it again
//!   needs ([`QuarantinedStatement::context`], its TriG block's graph, the load's graph and
//!   base IRI), its file, the document's line, the reason and the load.
//! - **Invisible.** A quarantined statement is never in the dataset: queries, reasoning,
//!   exports and statistics don't see it, by construction.
//! - **Resolution.** Listed and exported as JSON lines; re-admitted, as kept or fixed, and
//!   with repairs only on request ([`Repair`]), through the mutation pipeline like any
//!   write ([`readmit`]), or discarded. Resolutions are recorded with what was admitted.
//! - **Kept** in `quarantine/` of the data directory: one file per load with quarantined
//!   statements (`load-<id>.jsonl`, written as the load goes, made durable under the
//!   revision the load will have before it publishes, and named so once it is in the store)
//!   and one log of resolutions (`resolutions.jsonl`). Both survive restarts; checkpoints
//!   don't touch them. Stores in memory keep them in memory.
//! - **Cost.** Nothing without errors: the directory and a load's file come with its first
//!   bad statement, and every part of this runs on the error path only.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use nrese_rdf::{GraphName, GraphNameRef, NamedNode, NamedOrBlankNodeRef, TermRef};
use nrese_rdf_io::{RdfFormat, RdfSyntaxError, TextPosition};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::mutation::{
    MutationCommand, MutationCommitReport, MutationError, MutationKind, MutationPipeline,
    MutationTicket,
};
use crate::query::GraphResultFormat;
use crate::statements::{RdfPayload, StatementOp, StatementsRequest};

mod aside;
mod version;

pub(crate) use aside::Aside;
pub(crate) use version::FileVersion;

pub(crate) const DIR: &str = "quarantine";
const RESOLUTIONS: &str = "resolutions.jsonl";
/// A load's statements until it commits: a file with this extension at a start is from a
/// load that didn't.
const PARTIAL: &str = "partial";
/// A load's file from just before the load publishes until it is decided: named with the
/// revision the load will have ([`Collector::stage`], [`Quarantine::open`]).
const WAITING: &str = "waiting";
/// Quarantined statements a load report names (the first in its files' order).
pub const EXAMPLES: usize = 5;
/// Quarantined statements logged one by one (the rest are only counted).
const LOGGED: u64 = 20;

/// What a bulk load does with a statement it can't read (`store.invalid_statements`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InvalidStatements {
    /// Load every valid statement, keep each invalid one in the repository's quarantine.
    #[default]
    Quarantine,
    /// Stop at the first: nothing of the load is committed.
    Strict,
}

impl InvalidStatements {
    pub fn name(self) -> &'static str {
        match self {
            Self::Quarantine => "quarantine",
            Self::Strict => "strict",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "quarantine" => Some(Self::Quarantine),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }
}

/// A statement a bulk load could not read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedStatement {
    /// Unique in the repository: the load, the file's place in it and the statement's byte
    /// offset in the file.
    pub id: String,
    pub load: String,
    pub file: String,
    /// Where it starts in the document, from 1; the column counts characters. 0 where that isn't
    /// known, or may be of another file than the one read: `reason` then says what is known.
    pub line: u64,
    pub column: u64,
    pub reason: String,
    /// The file's format, as its extension (`nt`, `ttl`, …).
    pub format: String,
    /// The statement verbatim (lossy where it isn't UTF-8, see `not_utf8`). None where the file
    /// was changed or gone before it was read again, and in records of RDF/XML and JSON-LD
    /// written before their text was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The text is the first [`crate::StoreConfig::quarantine_text_bytes`] of a longer
    /// statement, or its `context` was left out: an RDF/XML or JSON-LD one longer than that, or
    /// any past
    /// [`crate::StoreConfig::quarantine_context_bytes`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// The statement's bytes aren't UTF-8: `text` has replacement characters for them.
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_utf8: bool,
    /// What was in effect, as [`nrese_rdf_io::SkippedStatement::context`] has it: directives,
    /// an RDF/XML document's start, a JSON-LD document's `@context`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    /// Its TriG block's graph, `<iri>` or `_:label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph: Option<String>,
    /// The load's graph for a triple format, `<iri>`; none for the default graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The base IRI the file was read with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The prefix the load gave its blank-node labels: what the statement's labels are in
    /// the store.
    pub blank_nodes: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

/// How a quarantined statement was resolved: its provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub id: String,
    #[serde(flatten)]
    pub outcome: Outcome,
    /// Seconds since the Unix epoch.
    pub at: u64,
    /// The repairs applied on request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repairs: Vec<Repair>,
    /// The statement admitted, where it isn't the quarantined text (fixed or repaired).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Admitted in the commit of `revision`.
    Readmitted {
        revision: u64,
    },
    Discarded,
}

/// A repair of a statement's text, applied only on request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Repair {
    /// Inside IRIs (`<…>`): a `%` that starts no escape becomes `%25`, and a character
    /// IRIs can't hold (space, `"`, `{`, `}`, `|`, `^`, `` ` ``, controls) its
    /// percent-encoded UTF-8. Strings and comments stay as they are. Refused for RDF/XML and
    /// JSON-LD, which don't write IRIs so.
    PercentEncodeIris,
}

impl Repair {
    pub fn name(self) -> &'static str {
        match self {
            Self::PercentEncodeIris => "percent-encode-iris",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "percent-encode-iris" => Some(Self::PercentEncodeIris),
            _ => None,
        }
    }

    fn apply(self, text: &str) -> String {
        match self {
            Self::PercentEncodeIris => percent_encode_iris(text),
        }
    }
}

/// Which quarantined statements a listing or an export shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuarantineFilter {
    /// Of one load only.
    pub load: Option<String>,
    pub state: EntryState,
    /// Skipped first, then at most `limit`.
    pub offset: usize,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EntryState {
    /// Not resolved yet.
    #[default]
    Open,
    Resolved,
    All,
}

/// A quarantined statement and, once resolved, how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuarantineItem {
    #[serde(flatten)]
    pub statement: QuarantinedStatement,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
}

/// What re-admitting a quarantined statement takes besides its id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Readmission {
    /// The statement to admit in place of the quarantined text (a fix); its context, graph
    /// and base still apply. Needed where the statement wasn't kept whole. For a JSON-LD record
    /// without a context that is `truncated` or has no text, a whole document.
    pub text: Option<String>,
    /// Applied to the text, in order.
    pub repairs: Vec<Repair>,
    /// A statement with blank nodes gets fresh ones. The mutation pipeline's payloads
    /// can't name the load's blank nodes yet: without this, such a statement is refused.
    pub fresh_blank_nodes: bool,
    pub note: Option<String>,
}

/// A repository's quarantine.
#[derive(Debug)]
pub struct Quarantine {
    /// `quarantine/` of the data directory; `None` in memory.
    dir: Option<PathBuf>,
    /// [`crate::StoreConfig::quarantine_context_bytes`].
    contexts_bound: u64,
    /// [`crate::StoreConfig::quarantine_text_bytes`].
    text_bound: u64,
    state: Mutex<State>,
    /// Held by a resolution from its check to its record: one per statement.
    resolving: Mutex<()>,
    /// The log may end in bytes an append wrote and couldn't take back: nothing more is
    /// appended (it would join them, and both be lost at open) until the next open repairs it.
    unknown: std::sync::atomic::AtomicBool,
    #[cfg(feature = "fault-points")]
    fail_commit: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    placement_faults: PlacementFaults,
}

/// Test hooks for placing a load's file: each fails the next load that reaches its step.
#[cfg(test)]
#[derive(Debug, Default)]
struct PlacementFaults {
    /// The rename to the waiting name moves the file, then reports an error.
    rename: std::sync::atomic::AtomicBool,
    /// The rename from the waiting name to the listed one fails without moving the file.
    naming: std::sync::atomic::AtomicBool,
    /// The rename from the waiting name to the listed one moves the file, then reports an
    /// error.
    named: std::sync::atomic::AtomicBool,
    /// The directory's sync after the rename to the waiting name.
    sync: std::sync::atomic::AtomicBool,
    /// The removal of a refused load's waiting file.
    removal: std::sync::atomic::AtomicBool,
}

#[derive(Debug, Default)]
struct State {
    /// The statements, in a store in memory (on disk they are read from the files).
    held: Vec<QuarantinedStatement>,
    resolutions: HashMap<String, Resolution>,
    /// Statements whose readmission's outcome the next open decides ([`readmit`]).
    deciding: std::collections::HashSet<String>,
    /// Statements quarantined, resolved or not, of the loads in `counted`.
    total: u64,
    /// The loads whose statements `total` counts.
    counted: std::collections::HashSet<String>,
}

impl Quarantine {
    /// The quarantine of a store whose data directory is `dir` (`None`: in memory), the store
    /// recovered at `recovered`, before anything commits to it. A readmission is in effect only
    /// where the store holds its revision ([`readmit`]): one logged past `recovered` (its
    /// commit's record never made durable, lost under `OsBuffered`, or an older image under
    /// this quarantine) is open again, and taken out of the log before this returns, so that no
    /// later commit at that revision brings it back. A load's file that still waits for its
    /// revision ([`Collector::stage`]) is decided here, once, and durably: kept under its
    /// listed name where the store holds its load ([`holds_load`]), dropped otherwise.
    pub(crate) fn open(
        dir: Option<&Path>,
        recovered: u64,
        config: &crate::StoreConfig,
    ) -> StoreResult<Self> {
        let dir = dir.map(|dir| dir.join(DIR));
        let mut state = State::default();
        let present = match &dir {
            Some(dir) => dir.try_exists()?,
            None => false,
        };
        if let Some(dir) = dir.as_ref().filter(|_| present) {
            for path in load_files(dir, PARTIAL)? {
                tracing::warn!(file = %path.display(), "dropped the quarantine of a load that didn't commit");
                fs::remove_file(&path)?;
            }
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                let Some((load, revision)) = waiting_for(&path) else {
                    continue;
                };
                // Empty: a refused load's, withdrawn ([`Collector::withdraw`]).
                if fs::metadata(&path)?.len() > 0 && holds_load(recovered, revision) {
                    nrese_engine::place::rename(&path, &dir.join(format!("load-{load}.jsonl")))?;
                } else {
                    tracing::warn!(file = %path.display(), recovered, "dropped the quarantine of a load the store doesn't hold");
                    fs::remove_file(&path)?;
                }
            }
            for path in load_files(dir, "jsonl")? {
                state.total += BufReader::new(File::open(&path)?)
                    .lines()
                    .filter(|line| line.as_ref().is_ok_and(|line| !line.is_empty()))
                    .count() as u64;
                // `load_files` returns only files named for a load.
                let stem = path.file_stem().and_then(|stem| stem.to_str());
                let load = stem.and_then(|stem| stem.strip_prefix("load-"));
                state.counted.insert(load.unwrap_or_default().to_owned());
            }
            let resolutions = dir.join(RESOLUTIONS);
            if resolutions.try_exists()? {
                let mut beyond = false;
                // The bytes the log keeps of an unfinished last record, and whether a newline
                // ends them: framed before any append.
                let mut repair: Option<(u64, bool)> = None;
                let mut log = fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&resolutions)?;
                let mut reader = BufReader::new(&log);
                let mut framed = 0;
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line)? != 0 {
                    let terminated = line.last() == Some(&b'\n');
                    // A complete last record may be followed by zero bytes: a crash after the
                    // newline repair below wrote, before it synced, where the filesystem
                    // extended the file first (D16-322). It is the record, kept.
                    let body = match terminated {
                        true => &line[..],
                        false => {
                            let end = line.iter().rposition(|&b| b != 0).map_or(0, |at| at + 1);
                            &line[..end]
                        }
                    };
                    match serde_json::from_slice::<Resolution>(body) {
                        Ok(resolution) => {
                            beyond |= resolution.beyond(recovered);
                            if !terminated {
                                // A complete record needs its delimiter before the next append,
                                // in place of any zero bytes after it.
                                repair = Some((framed + body.len() as u64, true));
                            }
                            state.resolutions.insert(resolution.id.clone(), resolution);
                        }
                        Err(_) if !terminated => {
                            // Recovery must remove the torn tail, or the next record would
                            // join it and an acknowledged resolution would disappear on reopen.
                            tracing::warn!(bytes = line.len(), record = %String::from_utf8_lossy(&line), "truncating a torn quarantine resolution");
                            repair = Some((framed, false));
                        }
                        Err(_) => {
                            // Keep the existing error policy for framed records, including
                            // invalid UTF-8; only the unfinished tail is repaired above.
                            let text = std::str::from_utf8(&line).map_err(|error| {
                                io::Error::new(io::ErrorKind::InvalidData, error)
                            })?;
                            if !text.trim_end_matches(['\r', '\n']).is_empty() {
                                tracing::warn!(record = %text, "skipped an unreadable quarantine resolution");
                            }
                        }
                    }
                    framed += line.len() as u64;
                    line.clear();
                }
                drop(reader);
                if let Some((length, newline)) = repair {
                    log.set_len(length)?;
                    if newline {
                        log.seek(SeekFrom::End(0))?;
                        log.write_all(b"\n")?;
                    }
                    log.sync_data()?;
                }
                // Closed: it may be replaced next.
                drop(log);
                if beyond {
                    drop_beyond(&resolutions, recovered, &mut state.resolutions)?;
                }
            }
            // Its names settled, whatever this open decided and whatever an earlier one left
            // unsynced (a rename or removal done, the directory's sync failed or never
            // reached): the directory read here is the one a power loss keeps, before
            // anything can commit.
            nrese_engine::place::sync_dir(dir)?;
        }
        Ok(Self {
            dir,
            contexts_bound: config.quarantine_context_bytes,
            text_bound: config.quarantine_text_bytes,
            state: Mutex::new(state),
            resolving: Mutex::new(()),
            unknown: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "fault-points")]
            fail_commit: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            placement_faults: PlacementFaults::default(),
        })
    }

    /// Test hook for a simulated failure making this repository's next nonempty quarantine
    /// durable before its load publishes.
    #[cfg(feature = "fault-points")]
    pub fn fail_next_commit(&self) {
        self.fail_commit.store(true, Ordering::Relaxed);
    }

    /// Test hook: the next rename of a load's file to its waiting name moves it, then reports
    /// an error.
    #[cfg(test)]
    fn fail_next_rename_after_moving(&self) {
        self.placement_faults.rename.store(true, Ordering::Relaxed);
    }

    /// Test hook: the next rename of a load's file from its waiting name to its listed one,
    /// after the load, fails without moving it.
    #[cfg(test)]
    fn fail_next_naming(&self) {
        self.placement_faults.naming.store(true, Ordering::Relaxed);
    }

    /// Test hook: the next rename of a load's file from its waiting name to its listed one,
    /// after the load, moves it, then reports an error.
    #[cfg(test)]
    fn fail_next_naming_after_moving(&self) {
        self.placement_faults.named.store(true, Ordering::Relaxed);
    }

    /// Test hook: the next sync of the directory after a load's file is renamed to its waiting
    /// name fails.
    #[cfg(test)]
    fn fail_next_placement_sync(&self) {
        self.placement_faults.sync.store(true, Ordering::Relaxed);
    }

    /// Test hook: the next removal of a refused load's waiting file fails.
    #[cfg(test)]
    fn fail_next_record_removal(&self) {
        self.placement_faults.removal.store(true, Ordering::Relaxed);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Quarantined statements not resolved yet: those counted, less the resolutions of
    /// their loads' statements. The resolutions are counted at each call, not kept: no hot
    /// path asks for it.
    pub fn open_count(&self) -> u64 {
        let state = self.state();
        let resolved = state
            .resolutions
            .keys()
            .filter(|id| state.counted.contains(statement_load(id)))
            .count();
        state.total - resolved as u64
    }

    /// Calls `f` with the quarantined statements that are `wanted`, by themselves and their
    /// resolutions, in the order they were quarantined, until it returns `false`. No other is
    /// copied.
    fn each(
        &self,
        mut wanted: impl FnMut(&QuarantinedStatement, Option<&Resolution>) -> bool,
        mut f: impl FnMut(QuarantineItem) -> bool,
    ) -> StoreResult<()> {
        let present = match &self.dir {
            Some(dir) => dir.try_exists()?,
            None => false,
        };
        let Some(dir) = self.dir.as_ref().filter(|_| present) else {
            // None is ever taken out of those held.
            let held = self.state().held.len();
            for n in 0..held {
                let item = {
                    let state = self.state();
                    let statement = &state.held[n];
                    let resolution = state.resolutions.get(&statement.id);
                    wanted(statement, resolution).then(|| QuarantineItem {
                        statement: statement.clone(),
                        resolution: resolution.cloned(),
                    })
                };
                if item.is_some_and(|item| !f(item)) {
                    break;
                }
            }
            return Ok(());
        };
        // Under the state lock, which a load holds while it names its file and counts it: the
        // listing and the count agree. A waiting file is never listed.
        let paths = {
            let _state = self.state();
            load_files(dir, "jsonl")?
        };
        for path in paths {
            for line in BufReader::new(File::open(&path)?).lines() {
                let line = line?;
                if line.is_empty() {
                    continue;
                }
                let statement: QuarantinedStatement =
                    serde_json::from_str(&line).map_err(|error| {
                        StoreError::Configuration(format!(
                            "unreadable quarantine record in {}: {error}",
                            path.display()
                        ))
                    })?;
                let resolution = {
                    let state = self.state();
                    let resolution = state.resolutions.get(&statement.id);
                    if !wanted(&statement, resolution) {
                        continue;
                    }
                    resolution.cloned()
                };
                if !f(QuarantineItem {
                    statement,
                    resolution,
                }) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Calls `f` with the statements `filter` selects, in order, until it returns `false`.
    fn selected(
        &self,
        filter: &QuarantineFilter,
        mut f: impl FnMut(QuarantineItem) -> bool,
    ) -> StoreResult<()> {
        let mut skip = filter.offset;
        let mut left = filter.limit.unwrap_or(usize::MAX);
        if left == 0 {
            return Ok(());
        }
        let wanted = |statement: &QuarantinedStatement, resolution: Option<&Resolution>| {
            let state = match resolution {
                None => EntryState::Open,
                Some(_) => EntryState::Resolved,
            };
            let wanted = filter
                .load
                .as_ref()
                .is_none_or(|load| *load == statement.load)
                && (filter.state == EntryState::All || filter.state == state);
            if wanted && skip > 0 {
                skip -= 1;
                return false;
            }
            wanted
        };
        self.each(wanted, |item| {
            left -= 1;
            f(item) && left > 0
        })
    }

    /// The statements `filter` selects.
    pub fn list(&self, filter: &QuarantineFilter) -> StoreResult<Vec<QuarantineItem>> {
        let mut items = Vec::new();
        self.selected(filter, |item| {
            items.push(item);
            true
        })?;
        Ok(items)
    }

    /// The statement `id`, resolved or not.
    pub fn get(&self, id: &str) -> StoreResult<Option<QuarantineItem>> {
        let mut found = None;
        let wanted = |statement: &QuarantinedStatement, _: Option<&Resolution>| statement.id == id;
        self.each(wanted, |item| {
            found = Some(item);
            false
        })?;
        Ok(found)
    }

    /// The statements `filter` selects written to `out` as JSON lines, as they are read.
    /// Returns how many.
    pub fn export(&self, filter: &QuarantineFilter, mut out: impl Write) -> StoreResult<u64> {
        let mut written = 0;
        let mut failed = None;
        self.selected(filter, |item| {
            let line = serde_json::to_string(&item).expect("a quarantine item serialises");
            match writeln!(out, "{line}") {
                Ok(()) => {
                    written += 1;
                    true
                }
                Err(error) => {
                    failed = Some(error);
                    false
                }
            }
        })?;
        match failed {
            Some(error) => Err(error.into()),
            None => Ok(written),
        }
    }

    /// Discards the open statements `ids`: they stay listed as resolved, and are never
    /// admitted. All or none: an id that isn't open is an error, and nothing is discarded.
    pub fn discard(&self, ids: &[String], note: Option<String>) -> StoreResult<u64> {
        let _one = self
            .resolving
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut ids: Vec<&String> = ids.iter().collect();
        ids.sort();
        ids.dedup();
        for id in &ids {
            self.open_statement(id)?;
        }
        let at = now();
        let discarded = ids.iter().map(|id| Resolution {
            id: String::clone(id),
            outcome: Outcome::Discarded,
            at,
            repairs: Vec::new(),
            text: None,
            note: note.clone(),
        });
        self.record(discarded.collect())?;
        Ok(ids.len() as u64)
    }

    /// The open statement `id`.
    fn open_statement(&self, id: &str) -> StoreResult<QuarantinedStatement> {
        if self.state().deciding.contains(id) {
            return Err(StoreError::Quarantine(format!(
                "quarantined statement {id}: its readmission's outcome is decided when the store \
                 opens again"
            )));
        }
        match self.get(id)? {
            Some(QuarantineItem {
                statement,
                resolution: None,
            }) => Ok(statement),
            Some(_) => Err(StoreError::Quarantine(format!(
                "quarantined statement {id} is already resolved"
            ))),
            None => Err(StoreError::Quarantine(format!(
                "no quarantined statement {id}"
            ))),
        }
    }

    /// Records `resolutions`: appended to the log, then in effect. All of them on success and
    /// none on a plain failure; after an unsettled one, the next open's list says for each.
    fn record(&self, resolutions: Vec<Resolution>) -> StoreResult<()> {
        if let Some(dir) = self.dir.as_ref().filter(|_| !resolutions.is_empty()) {
            self.append_resolutions(dir, &resolutions)
                .map_err(|error| match error {
                    AppendError::Clean(error) => StoreError::Io(error),
                    AppendError::Unknown(error) => StoreError::Unsettled(error),
                })?;
        }
        let of = |resolution: Resolution| (resolution.id.clone(), resolution);
        (self.state().resolutions).extend(resolutions.into_iter().map(of));
        Ok(())
    }

    /// Appends `resolutions` to the resolutions log in `dir`: the one way any resolution is
    /// written (a discard, a readmission's commit note, its record after a commit that
    /// published nothing). An append that fails takes back what it may have written, so that
    /// no later record joins it; where that fails too, the log is latched [`Self::unknown`]
    /// and refuses every append until the next open repairs it.
    fn append_resolutions(&self, dir: &Path, new: &[Resolution]) -> Result<(), AppendError> {
        self.appendable().map_err(AppendError::Clean)?;
        let before = log_len(dir).map_err(AppendError::Clean)?;
        let Err(error) = append(dir, new) else {
            return Ok(());
        };
        match take_back(dir, before) {
            Ok(()) => Err(AppendError::Clean(error)),
            Err(_) => {
                self.unknown.store(true, Ordering::Release);
                Err(AppendError::Unknown(error))
            }
        }
    }

    /// An error once the log may end in bytes an append couldn't take back ([`Self::unknown`]).
    fn appendable(&self) -> io::Result<()> {
        match self.unknown.load(Ordering::Acquire) {
            true => Err(io::Error::other(
                "the quarantine's resolutions log may end in a failed append's bytes: no \
                 resolution is recorded until the store opens again",
            )),
            false => Ok(()),
        }
    }

    /// The write that admits the open statement `id` as `request` asks, and the text it
    /// admits (`None`: the quarantined text). The text must read now: an error otherwise.
    fn readmission(
        &self,
        id: &str,
        request: &Readmission,
    ) -> StoreResult<(MutationCommand, Option<String>)> {
        let statement = self.open_statement(id)?;
        let format = RdfFormat::from_extension(&statement.format)
            .and_then(payload_format)
            .ok_or_else(|| {
                StoreError::Quarantine(format!(
                    "quarantined statement {id}: format {} can't be admitted",
                    statement.format
                ))
            })?;
        if let Some(repair) = request.repairs.first()
            && matches!(
                format,
                GraphResultFormat::RdfXml | GraphResultFormat::JsonLd
            )
        {
            return Err(StoreError::Quarantine(format!(
                "quarantined statement {id}: the repair {} is for IRIs in <…>, which {} doesn't \
                 have; give the text to admit",
                repair.name(),
                format.rdf_format().name()
            )));
        }
        let kept = match (&request.text, &statement.text) {
            (Some(text), _) => text.clone(),
            (None, Some(text)) if !statement.truncated && !statement.not_utf8 => text.clone(),
            (None, _) => {
                return Err(StoreError::Quarantine(format!(
                    "quarantined statement {id}: its text wasn't kept whole; give the text to admit"
                )));
            }
        };
        let text = request
            .repairs
            .iter()
            .fold(kept, |text, repair| repair.apply(&text));
        let body = match &statement.graph {
            Some(graph) => format!("{graph} {{\n{text}\n}}\n"),
            None => format!("{text}\n"),
        };
        let context = &statement.context;
        let document = match format {
            GraphResultFormat::RdfXml => format!("{context}{body}{}", rdf_end_tag(context)),
            GraphResultFormat::JsonLd if !context.is_empty() => {
                format!("{{\"@context\": {context}, \"@graph\": [{body}]}}")
            }
            // An array's element, which alone would be read as a document.
            GraphResultFormat::JsonLd if statement.text.is_some() && !statement.truncated => {
                format!("[{body}]")
            }
            _ => format!("{context}{body}"),
        };
        // Read as it goes: whether a statement names a blank node.
        let mut has_blank_nodes = false;
        crate::rdf_io::each_payload_quad(
            format.rdf_format(),
            statement.base.as_deref(),
            document.as_bytes(),
            crate::rdf_io::BlankNodes::AsWritten,
            |quad| {
                has_blank_nodes |= has_blank_node(quad.subject.into())
                    || has_blank_node(quad.object)
                    || matches!(quad.graph_name, GraphNameRef::BlankNode(_));
                Ok(())
            },
        )?;
        if has_blank_nodes && !request.fresh_blank_nodes {
            return Err(StoreError::Quarantine(format!(
                "quarantined statement {id} has blank nodes, whose labels a re-admission \
                 can't keep: admit it with fresh ones, or fix it"
            )));
        }
        let contexts = match &statement.target {
            Some(graph) => vec![GraphName::NamedNode(
                NamedNode::new(graph.trim_start_matches('<').trim_end_matches('>'))
                    .map_err(|error| StoreError::InvalidGraphIri(error.to_string()))?,
            )],
            None => Vec::new(),
        };
        let command = MutationCommand::Statements(StatementsRequest::new(vec![StatementOp::Add {
            data: RdfPayload {
                payload: document.into_bytes().into(),
                format,
                base_iri: statement.base.clone(),
            },
            contexts,
        }]));
        let admitted = (statement.text.as_deref() != Some(text.as_str())).then_some(text);
        Ok((command, admitted))
    }

    /// Starts the quarantine of a load (`load`'s statements, its blank-node labels prefixed
    /// with `blank_nodes`, its triple formats read into `target`).
    pub(crate) fn begin(
        &self,
        files: Vec<LoadFile>,
        target: &GraphName,
        blank_nodes: String,
    ) -> Collector<'_> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        let (millis, sequence) = tests::CLOCK_AND_SEQUENCE
            .take()
            .unwrap_or((millis, sequence));
        let mut load = format!("{millis}-{sequence}");
        if self.dir.is_some() {
            // Opening the store inventories all surviving load files. The process-wide
            // sequence keeps collectors in this process distinct, including active loads.
            let state = self.state();
            while state.counted.contains(&load) {
                load = format!("{millis}-{}", SEQUENCE.fetch_add(1, Ordering::Relaxed));
            }
        }
        Collector {
            quarantine: self,
            partial: self
                .dir
                .as_ref()
                .map(|dir| dir.join(format!("load-{load}.{PARTIAL}"))),
            load,
            files,
            target: match target {
                GraphName::NamedNode(graph) => Some(graph.to_string()),
                _ => None,
            },
            blank_nodes,
            count: AtomicU64::new(0),
            #[cfg(test)]
            before_reading: Mutex::new(tests::BEFORE_READING.take()),
            inner: Mutex::default(),
        }
    }
}

/// Why a resolution's append failed, as the log is afterwards
/// ([`Quarantine::append_resolutions`]).
enum AppendError {
    /// The log is as it was before the append.
    Clean(io::Error),
    /// The log may end in the append's bytes; the quarantine refuses appends until it opens again.
    Unknown(io::Error),
}

/// Writes `resolutions` to the resolutions log in `dir`. Only through
/// [`Quarantine::append_resolutions`], which takes back a failed write.
fn append(dir: &Path, resolutions: &[Resolution]) -> io::Result<()> {
    #[cfg(test)]
    if tests::FAIL_RESOLUTION_APPEND.get() {
        return Err(io::Error::other(
            "the resolution's append failed (a test's)",
        ));
    }
    // Durably named, the directory and the log (DUR-3): the quarantine reads them at open. The
    // directory is synced after every append, not only when the log is made: a log made by a
    // call whose sync then failed is in place but not known durable, and the next call must not
    // take it for so.
    nrese_engine::place::create_last_levels(dir, 1)?;
    let path = dir.join(RESOLUTIONS);
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let line = |resolution| {
        let json = serde_json::to_string(resolution).expect("a resolution serialises");
        json + "\n"
    };
    let lines: String = resolutions.iter().map(line).collect();
    #[cfg(test)]
    if tests::TORN_RESOLUTION_APPEND.get() {
        log.write_all(&lines.as_bytes()[..lines.len() / 2])?;
        return Err(io::Error::other("the resolution's append tore (a test's)"));
    }
    log.write_all(lines.as_bytes())?;
    log.sync_data()?;
    // A log that is a link to a file elsewhere: its target's names are durable before the
    // resolution is acknowledged. After the append, which
    // makes a target not there yet; a failure refuses the resolution, written
    // but not known durable, as a failed sync below does, and every resolution's append, a
    // commit note's included, takes it back through [`Quarantine::append_resolutions`].
    nrese_engine::place::name_existing_file(&path)?;
    #[cfg(test)]
    if tests::FAIL_LOG_DIR_SYNC.get() {
        return Err(io::Error::other(
            "the quarantine's directory sync failed (a test's)",
        ));
    }
    nrese_engine::place::sync_dir(dir)
}

impl Resolution {
    /// A readmission in a revision past `recovered`: not in a store recovered there.
    fn beyond(&self, recovered: u64) -> bool {
        matches!(self.outcome, Outcome::Readmitted { revision } if revision > recovered)
    }
}

/// Takes every readmission past `recovered` out of the framed resolutions log at `path`,
/// durably (written aside and renamed), and `resolutions` becomes what the log keeps. Lines
/// that don't read stay as they are.
fn drop_beyond(
    path: &Path,
    recovered: u64,
    resolutions: &mut HashMap<String, Resolution>,
) -> StoreResult<()> {
    let bytes = fs::read(path)?;
    let mut kept = Vec::with_capacity(bytes.len());
    resolutions.clear();
    for line in bytes.split_inclusive(|&b| b == b'\n') {
        if let Ok(resolution) = serde_json::from_slice::<Resolution>(line) {
            if resolution.beyond(recovered) {
                tracing::warn!(
                    id = %resolution.id,
                    ?resolution.outcome,
                    recovered,
                    "a readmission whose revision the store doesn't hold is open again"
                );
                continue;
            }
            resolutions.insert(resolution.id.clone(), resolution);
        }
        kept.extend_from_slice(line);
    }
    crate::metadata::write(path, &kept).map_err(|error| error.error)?;
    Ok(())
}

/// The resolutions log's length in `dir` (0 where there is none).
fn log_len(dir: &Path) -> io::Result<u64> {
    match fs::metadata(dir.join(RESOLUTIONS)) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// Takes the resolutions log in `dir` back to its first `len` bytes, durably: what an append
/// that failed may have written is gone.
fn take_back(dir: &Path, len: u64) -> io::Result<()> {
    #[cfg(test)]
    if tests::FAIL_TAKE_BACK.get() {
        return Err(io::Error::other(
            "taking back the resolution failed (a test's)",
        ));
    }
    let log = match fs::OpenOptions::new()
        .write(true)
        .open(dir.join(RESOLUTIONS))
    {
        Ok(log) => log,
        // Never made: nothing to take back.
        Err(error) if error.kind() == io::ErrorKind::NotFound && len == 0 => return Ok(()),
        Err(error) => return Err(error),
    };
    log.set_len(len)?;
    log.sync_data()
}

/// The files `load-*.<extension>` in `dir`, in the order their loads ran.
fn load_files(dir: &Path, extension: &str) -> StoreResult<Vec<PathBuf>> {
    let mut files: Vec<(u128, u64, PathBuf)> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .filter_map(|path| {
            let stem = path.file_stem()?.to_str()?.strip_prefix("load-")?;
            let (millis, sequence) = stem.split_once('-')?;
            Some((millis.parse().ok()?, sequence.parse().ok()?, path))
        })
        .collect();
    files.sort();
    Ok(files.into_iter().map(|(_, _, path)| path).collect())
}

/// The load and the revision of a load's file that waits for its decision,
/// `load-<load>.<revision>.waiting` ([`Collector::stage`]).
fn waiting_for(path: &Path) -> Option<(&str, u64)> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("load-")?.strip_suffix(WAITING)?;
    let (load, revision) = stem.strip_suffix('.')?.rsplit_once('.')?;
    Some((load, revision.parse().ok()?))
}

/// Whether a store recovered at `recovered` holds the load whose file waits for `revision`:
/// the one comparison that decides about a waiting file ([`Quarantine::open`]).
fn holds_load(recovered: u64, revision: u64) -> bool {
    revision <= recovered
}

/// The load of the quarantined statement `id`, named `<load>.<file>.<offset>`
/// ([`Collector::add`]).
fn statement_load(id: &str) -> &str {
    id.split_once('.').map_or(id, |(load, _)| load)
}

fn has_blank_node(term: TermRef<'_>) -> bool {
    match term {
        TermRef::BlankNode(_) => true,
        TermRef::Triple(triple) => {
            has_blank_node(NamedOrBlankNodeRef::from(&triple.subject).into())
                || has_blank_node((&triple.object).into())
        }
        _ => false,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The end tag of the `rdf:RDF` element an RDF/XML record's `context` opens: its start tag is
/// at the last `<`, which no attribute can hold. None after a document type alone, which ends
/// its line.
fn rdf_end_tag(context: &str) -> String {
    match context.rsplit_once('<') {
        Some((_, tag)) if !context.ends_with('\n') => {
            let name = tag.split([' ', '\t', '\r', '\n', '>']).next();
            format!("</{}>", name.unwrap_or_default())
        }
        _ => String::new(),
    }
}

/// What is read at a time of a file whose bad statements come in its order.
const WINDOW: usize = 64 << 10;

/// A file of a load, open to be read again for its bad statements. `None` from its methods: it is
/// no longer the one the parser read.
struct Reread {
    file: File,
    version: FileVersion,
    /// The bytes read last by [`Self::window`], and where they start.
    window: (u64, Vec<u8>),
    /// The last position whose line was counted.
    counted: TextPosition,
}

impl Reread {
    fn open(path: &Path, version: FileVersion) -> Option<Self> {
        Some(Self {
            file: version.open(path)?,
            version,
            window: (0, Vec::new()),
            counted: TextPosition::default(),
        })
    }

    /// The place of the statement that starts at `start`, and its first `length` bytes. `in_order`:
    /// its parser reads the file in order and counts no lines.
    fn statement(
        &mut self,
        start: TextPosition,
        length: u64,
        in_order: bool,
    ) -> Option<(TextPosition, Vec<u8>)> {
        let place = match in_order {
            true => self.place(start.offset)?,
            false => start,
        };
        let text = self.text(start.offset, length, in_order)?;
        // Asked after any reading, and of a window held too: a parser that has read on since can have
        // read a changed file.
        self.version.is(&self.file).then_some((place, text))
    }

    /// The bytes from `from` on, at most `length`: fewer at the file's end.
    fn read(&mut self, from: u64, length: u64) -> Option<Vec<u8>> {
        // Its length known, one call to the system reads them: `read_to_end` feels its way with five.
        let mut bytes = vec![0; usize::try_from(length.min(self.version.after(from))).ok()?];
        self.file.seek(SeekFrom::Start(from)).ok()?;
        self.file.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }

    /// The bytes held from `from` on, one at least but at the file's end.
    fn window(&mut self, from: u64) -> Option<&[u8]> {
        let (start, held) = &self.window;
        if !(*start..start + held.len() as u64).contains(&from) {
            self.window = (from, self.read(from, WINDOW as u64)?);
        }
        let (start, held) = &self.window;
        Some(&held[(from - start) as usize..])
    }

    /// The `length` bytes at `from`, where `in_order` out of a window that serves the statements
    /// after it too.
    fn text(&mut self, from: u64, length: u64, in_order: bool) -> Option<Vec<u8>> {
        let end = usize::try_from(length).ok()?;
        if in_order && let Some(text) = self.window(from)?.get(..end) {
            return Some(text.to_vec());
        }
        let text = self.read(from, length)?;
        (text.len() as u64 == length).then_some(text)
    }

    /// The position of the byte `offset`: the lines and characters since the last one are counted,
    /// so that the bad statements of a file read it once.
    fn place(&mut self, offset: u64) -> Option<TextPosition> {
        let mut at = match self.counted {
            at if at.offset <= offset => at,
            _ => TextPosition::default(),
        };
        while at.offset < offset {
            let held = self.window(at.offset)?;
            let bytes = &held[..(held.len() as u64).min(offset - at.offset) as usize];
            if bytes.is_empty() {
                return None;
            }
            let line = memchr::memrchr(b'\n', bytes).map_or(0, |last| last + 1);
            if line > 0 {
                at.line += memchr::memchr_iter(b'\n', bytes).count() as u64;
                at.column = 0;
            }
            // A character's first byte.
            let characters = bytes[line..].iter().filter(|&&byte| byte & 0xC0 != 0x80);
            at.column += characters.count() as u64;
            at.offset += bytes.len() as u64;
        }
        self.counted = at;
        Some(at)
    }
}

/// Where a text of at most `longest` of `bytes` ends: there, or before the character that
/// starts before it and ends past it. Bytes that aren't UTF-8 are no character.
fn cut(bytes: &[u8], longest: u64) -> usize {
    let end = longest.min(bytes.len() as u64) as usize;
    let crosses = |&at: &usize| {
        let valid = bytes[at..].utf8_chunks().next().map(|chunk| chunk.valid());
        let first = valid.and_then(|valid| valid.chars().next());
        first.is_some_and(|first| at + first.len_utf8() > end)
    };
    (end.saturating_sub(3)..end).find(crosses).unwrap_or(end)
}

/// The payload format a statement of `format` is admitted in.
fn payload_format(format: RdfFormat) -> Option<GraphResultFormat> {
    Some(match format {
        RdfFormat::NTriples => GraphResultFormat::NTriples,
        RdfFormat::NQuads => GraphResultFormat::NQuads,
        RdfFormat::Turtle => GraphResultFormat::Turtle,
        RdfFormat::TriG => GraphResultFormat::TriG,
        RdfFormat::RdfXml => GraphResultFormat::RdfXml,
        RdfFormat::JsonLd => GraphResultFormat::JsonLd,
        _ => return None,
    })
}

/// Admits the open quarantined statement `id` as `request` asks, through `pipeline` for
/// `requester`: its gates decide as for any write. A refused or still-invalid statement stays
/// open.
///
/// The resolution and the commit are one outcome, keyed by the commit's revision (Q06
/// remainder, invariant D): on disk the resolution is the commit's note
/// ([`nrese_engine::Transaction::note_commit`]), durable before any of the commit's record is
/// in the store's log, and `Quarantine::open` holds it in effect only where the store holds
/// its revision. So a readmission stopped anywhere is in the data once or not at all, and its
/// statement resolved exactly when it is in. A commit that publishes nothing (the statement
/// was in the data already) is recorded after it, as it changes nothing to admit again. A
/// commit whose record failed after its note leaves the statement undecided until the store
/// opens again: its other resolutions are refused meanwhile.
pub fn readmit(
    pipeline: &MutationPipeline,
    requester: &crate::Requester,
    ticket: &MutationTicket,
    id: &str,
    request: &Readmission,
) -> Result<Resolution, MutationError> {
    ticket.claim(MutationKind::Statements)?;
    let quarantine = pipeline.store().quarantine();
    let _one = quarantine
        .resolving
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let store_error = |source| MutationError::Store {
        kind: MutationKind::Statements,
        source,
    };
    let (command, text) = quarantine.readmission(id, request).map_err(store_error)?;
    let mut resolution = Resolution {
        id: id.to_owned(),
        outcome: Outcome::Readmitted { revision: 0 },
        at: now(),
        repairs: request.repairs.clone(),
        text,
        note: request.note.clone(),
    };
    let noted = std::sync::Arc::new(std::sync::OnceLock::new());
    let note = quarantine.dir.clone().map(|dir| {
        let mut resolution = resolution.clone();
        let noted = std::sync::Arc::clone(&noted);
        let note: nrese_engine::CommitNote<'_> = Box::new(move |revision| {
            resolution.outcome = Outcome::Readmitted { revision };
            match quarantine.append_resolutions(&dir, std::slice::from_ref(&resolution)) {
                Ok(()) => {
                    let _ = noted.set(revision);
                    #[cfg(test)]
                    tests::stop_at(tests::Stop::InNote);
                    Ok(())
                }
                Err(AppendError::Clean(error)) => Err(nrese_engine::NoteError::Refused(error)),
                // The log may name the revision: the engine lets no other commit take it.
                Err(AppendError::Unknown(error)) => Err(nrese_engine::NoteError::Unknown(error)),
            }
        });
        note
    });
    let applied = pipeline.apply_noted(command, requester, ticket, note);
    let (revision, later) = match (applied, ticket.write_effect().revision()) {
        (Ok(MutationCommitReport::Applied { revision }), _) => (revision, Ok(())),
        (Ok(other), _) => unreachable!("statements produced {other:?}"),
        // Admitted, should a later step ever fail: resolved, and told of both.
        (Err(error), Some(revision)) => (revision, Err(error)),
        (Err(error), None) => {
            if noted.get().is_some() {
                quarantine.state().deciding.insert(id.to_owned());
            }
            return Err(error);
        }
    };
    #[cfg(test)]
    tests::stop_at(tests::Stop::AfterCommit);
    resolution.outcome = Outcome::Readmitted { revision };
    match noted.get() {
        Some(&at) => {
            debug_assert_eq!(at, revision, "the note has the published revision");
            quarantine
                .state()
                .resolutions
                .insert(resolution.id.clone(), resolution.clone());
        }
        None => (quarantine.record(vec![resolution.clone()])).map_err(store_error)?,
    }
    later.map(|()| resolution)
}

/// A file of a load, as its quarantine records it.
pub(crate) struct LoadFile {
    pub path: PathBuf,
    pub format: RdfFormat,
    pub base: Option<String>,
}

/// An I/O failure making one load's quarantine records durable before it publishes: the load
/// is refused, and none of its records is listed.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct QuarantineCommitError(#[from] io::Error);

impl QuarantineCommitError {
    /// Tells the caller that the load published nothing; `retry_action` is how the caller
    /// sends it again (`send`, `load`).
    pub fn unpublished_message(&self, retry_action: &str) -> String {
        format!(
            "the load published nothing. The quarantine record couldn't be kept: {self}. It's safe to {retry_action} it again once the cause is resolved."
        )
    }
}

/// The quarantine of one load: its statements go to a file named for the load, which waits
/// for the load's revision before it publishes ([`Self::stage`]) and is listed once the load
/// is in the store ([`Self::commit`]). Dropped before it waits, the load leaves nothing.
pub(crate) struct Collector<'q> {
    quarantine: &'q Quarantine,
    load: String,
    /// The load's file until it waits (on disk).
    partial: Option<PathBuf>,
    files: Vec<LoadFile>,
    target: Option<String>,
    blank_nodes: String,
    count: AtomicU64,
    #[cfg(test)]
    before_reading: Mutex<Option<tests::BeforeReading>>,
    inner: Mutex<Collecting>,
}

#[derive(Default)]
struct Collecting {
    /// The load's file, from its first statement (on disk).
    out: Option<BufWriter<File>>,
    /// Its waiting name, from the rename to it ([`Collector::stage`]).
    waiting: Option<PathBuf>,
    /// The statements (in memory).
    held: Vec<QuarantinedStatement>,
    /// The file of the load read again last, open for its next statements. A load reads its files
    /// one after another: none of an earlier one stays open.
    source: Option<(usize, Reread)>,
    /// The bytes of the contexts kept.
    contexts: u64,
    /// The sum of what each skipped statement held ([`nrese_rdf_io::SkippedStatement::lost`]).
    lost: (u64, bool),
    /// The first statements in the files' order, by file and offset.
    examples: Vec<((usize, u64), QuarantinedStatement)>,
}

/// What a load quarantined.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quarantined {
    pub load: Option<String>,
    /// Its records.
    pub count: u64,
    /// The statements lost with them, and whether there may be more: with a record, one at least.
    pub lost: (u64, bool),
    pub examples: Vec<QuarantinedStatement>,
}

impl Collector<'_> {
    /// Quarantines the statement of `error` in the load's file `file`. The file is read again
    /// for its text, and what isn't `version`, the one the parser read, gives none.
    pub(crate) fn add(
        &self,
        file: usize,
        version: Option<FileVersion>,
        error: &RdfSyntaxError,
    ) -> StoreResult<()> {
        let source = &self.files[file];
        let skipped = error.statement();
        let longest = self.quarantine.text_bound;
        let mut start = skipped.map_or(error.location().start, |s| s.span.start);
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if let Some(run) = self.before_reading.lock().unwrap().as_mut() {
            run(n);
        }
        let unplaced = FileVersion::unplaced(version, (source.format, &source.path), error);
        let error = unplaced.as_ref().unwrap_or(error);
        if n < LOGGED {
            tracing::warn!(file = %source.path.display(), %error, "quarantined a statement");
        } else if n == LOGGED {
            tracing::warn!(file = %source.path.display(), "more statements quarantined; only counted from here");
        }
        let lost = skipped.map_or((1, true), |s| s.lost);
        let line = matches!(source.format, RdfFormat::NTriples | RdfFormat::NQuads);
        // Counted here for a parser that knows no lines.
        let count_lines = !line && !error.knows_lines();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let length = skipped.map_or(0, |s| s.span.end.offset.saturating_sub(start.offset));
        // Taken out, and put back only where the file is still the one read.
        let bytes = version.and_then(|version| {
            skipped?;
            let mut reread = match inner.source.take() {
                Some((of, open)) if of == file && open.version == version => open,
                _ => Reread::open(&source.path, version)?,
            };
            // With what a character that starts before the cut can have after it.
            let read = length.min(longest.saturating_add(3));
            // A parser that knows no lines reads its file in order, not in parts.
            let (place, bytes) = reread.statement(start, read, count_lines)?;
            start = place;
            inner.source = Some((file, reread));
            Some(bytes)
        });
        let placed = error.knows_lines() || count_lines && bytes.is_some();
        let (mut truncated, mut not_utf8) = (false, false);
        let text = bytes.map(|mut bytes| {
            if length > longest {
                truncated = true;
                bytes.truncate(cut(&bytes, longest));
                bytes.shrink_to_fit();
            }
            String::from_utf8(bytes).unwrap_or_else(|error| {
                not_utf8 = true;
                String::from_utf8_lossy(error.as_bytes()).into_owned()
            })
        });
        inner.lost = (inner.lost.0 + lost.0, inner.lost.1 || lost.1);
        let mut context = skipped.map_or("", |s| s.context.as_str());
        let length = context.len() as u64;
        // Left out whole: part of an RDF/XML or JSON-LD one reads as nothing.
        if length > longest && matches!(source.format, RdfFormat::RdfXml | RdfFormat::JsonLd)
            || inner.contexts + length > self.quarantine.contexts_bound
        {
            (context, truncated) = ("", true);
        }
        inner.contexts += context.len() as u64;
        let statement = QuarantinedStatement {
            id: format!("{}.{file}.{}", self.load, start.offset),
            load: self.load.clone(),
            file: source.path.display().to_string(),
            line: if placed { start.line + 1 } else { 0 },
            column: if placed { start.column + 1 } else { 0 },
            reason: if error.knows_lines() {
                error.message().to_owned()
            } else {
                error.to_string()
            },
            format: source.format.file_extension().to_owned(),
            text,
            truncated,
            not_utf8,
            context: context.to_owned(),
            graph: skipped.and_then(|s| s.graph.clone()),
            target: (!source.format.supports_datasets())
                .then(|| self.target.clone())
                .flatten(),
            base: source.base.clone(),
            blank_nodes: self.blank_nodes.clone(),
        };
        let key = (file, start.offset);
        let at = inner.examples.partition_point(|(other, _)| *other < key);
        if at < EXAMPLES {
            inner.examples.insert(at, (key, statement.clone()));
            inner.examples.truncate(EXAMPLES);
        }
        match &self.partial {
            Some(partial) => {
                if inner.out.is_none() {
                    nrese_engine::place::create_last_levels(
                        partial.parent().expect("in the quarantine directory"),
                        1,
                    )?;
                    inner.out = Some(BufWriter::new(File::create(partial)?));
                }
                let out = inner.out.as_mut().expect("opened");
                serde_json::to_writer(&mut *out, &statement).map_err(io::Error::from)?;
                out.write_all(b"\n")?;
            }
            None => inner.held.push(statement),
        }
        Ok(())
    }

    /// Before the load publishes `revision` (or, changing nothing, keeps it): its file written,
    /// synced and named as waiting for that revision, so that whatever follows, this process
    /// or the next open decides about it ([`Self::commit`], [`Self::withdraw`],
    /// [`Quarantine::open`]). A load without a file pays nothing. An error refuses the load,
    /// which then withdraws the file.
    pub(crate) fn stage(&self, revision: u64) -> Result<(), QuarantineCommitError> {
        #[cfg(feature = "fault-points")]
        if self.count.load(Ordering::Relaxed) > 0
            && self.quarantine.fail_commit.swap(false, Ordering::Relaxed)
        {
            return Err(io::Error::other("simulated failure").into());
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (Some(out), Some(partial)) = (inner.out.take(), &self.partial) else {
            return Ok(());
        };
        let file = out.into_inner().map_err(|error| error.into_error())?;
        file.sync_data()?;
        drop(file);
        let dir = partial.parent().expect("in the quarantine directory");
        let waiting = dir.join(format!("load-{}.{revision}.{WAITING}", self.load));
        // Set first: a rename that reports an error may have moved the file anyway (Windows'
        // write-through move).
        inner.waiting = Some(waiting.clone());
        self.rename_into_place(partial, &waiting)?;
        Ok(self.sync_placement(dir)?)
    }

    /// The load is in the store (published, or changing nothing): its statements join the
    /// quarantine, its file under its listed name. Returns what it quarantined. A rename that
    /// reports an error may have moved the file anyway (Windows' write-through move): found
    /// under its listed name, it is listed and counted as any; otherwise it stays waiting,
    /// listed from the next open on.
    pub(crate) fn commit(self) -> Quarantined {
        let count = self.count.load(Ordering::Relaxed);
        let mut inner =
            std::mem::take(&mut *self.inner.lock().unwrap_or_else(PoisonError::into_inner));
        if count == 0 {
            return Quarantined::default();
        }
        // A listing reads the directory under the state lock ([`Quarantine::each`]).
        let mut state = self.quarantine.state();
        let named = inner.waiting.take().is_none_or(|waiting| {
            let listed = waiting.with_file_name(format!("load-{}.jsonl", self.load));
            let Err(error) = self.name(&waiting, &listed) else {
                return true;
            };
            let moved = listed.try_exists().is_ok_and(|there| there);
            if !moved {
                tracing::warn!(load = %self.load, %error, "a load's quarantine is listed once the store opens again");
            }
            moved
        });
        if named {
            state.held.append(&mut inner.held);
            state.total += count;
            state.counted.insert(self.load.clone());
        }
        drop(state);
        Quarantined {
            load: Some(self.load.clone()),
            count,
            // Never none beside a record: who asks whether anything was lost is told so.
            lost: (inner.lost.0.max(1), inner.lost.1 || inner.lost.0 == 0),
            examples: inner.examples.drain(..).map(|(_, s)| s).collect(),
        }
    }

    /// The load was refused: a later commit takes the revision its file waits for, so no open
    /// may keep it. The file is emptied and synced first, which an open reads as withdrawn,
    /// then removed; what can't be withdrawn is logged.
    pub(crate) fn withdraw(&self) {
        let waiting = (self.inner.lock().unwrap_or_else(PoisonError::into_inner))
            .waiting
            .take();
        let Some(waiting) = waiting else {
            return;
        };
        let missing = |result: io::Result<()>| match result {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
        let emptied = fs::OpenOptions::new()
            .write(true)
            .open(&waiting)
            .and_then(|file| {
                file.set_len(0)?;
                file.sync_data()
            });
        let withdrawn = match (missing(emptied), missing(self.remove_record(&waiting))) {
            (Ok(()), _) => Ok(()),
            (Err(_), Ok(())) => nrese_engine::place::sync_dir(
                waiting.parent().expect("in the quarantine directory"),
            ),
            (Err(error), Err(_)) => Err(error),
        };
        if let Err(error) = withdrawn {
            tracing::error!(file = %waiting.display(), %error, "couldn't withdraw a refused load's quarantine: the next open may list its statements");
        }
    }

    /// Moves the load's file `partial` to its waiting name `waiting`.
    fn rename_into_place(&self, partial: &Path, waiting: &Path) -> io::Result<()> {
        nrese_engine::place::rename(partial, waiting)?;
        #[cfg(test)]
        if self
            .quarantine
            .placement_faults
            .rename
            .swap(false, Ordering::Relaxed)
        {
            return Err(io::Error::other(
                "the rename reported a failure after moving the file (a test's)",
            ));
        }
        Ok(())
    }

    /// Moves the load's file from its waiting name `waiting` to its listed name `listed`.
    fn name(&self, waiting: &Path, listed: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self
            .quarantine
            .placement_faults
            .naming
            .swap(false, Ordering::Relaxed)
        {
            return Err(io::Error::other("the rename failed (a test's)"));
        }
        nrese_engine::place::rename(waiting, listed)?;
        #[cfg(test)]
        if self
            .quarantine
            .placement_faults
            .named
            .swap(false, Ordering::Relaxed)
        {
            return Err(io::Error::other(
                "the rename reported a failure after moving the file (a test's)",
            ));
        }
        Ok(())
    }

    /// Makes the load's file, just renamed into `dir`, durably named.
    fn sync_placement(&self, dir: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self
            .quarantine
            .placement_faults
            .sync
            .swap(false, Ordering::Relaxed)
        {
            return Err(io::Error::other(
                "the quarantine's directory sync failed (a test's)",
            ));
        }
        nrese_engine::place::sync_dir(dir)
    }

    /// Removes a refused load's file `path`.
    fn remove_record(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self
            .quarantine
            .placement_faults
            .removal
            .swap(false, Ordering::Relaxed)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "removing the load's file failed (a test's)",
            ));
        }
        fs::remove_file(path)
    }
}

impl Drop for Collector<'_> {
    fn drop(&mut self) {
        // Waiting, the file was renamed, and is decided by this process or the next open;
        // otherwise the load left nothing.
        let inner = self.inner.get_mut().unwrap_or_else(PoisonError::into_inner);
        drop(inner.out.take());
        if let Some(partial) = &self.partial
            && partial.exists()
        {
            let _ = fs::remove_file(partial);
            // The directory too, if this load made it: only an empty one is removed.
            // Resolutions need a stored statement, and a stop drops the collector under the
            // load's writer slot, so nothing else writes into an empty one then. (After a
            // failed `finish` the slot is gone: a load starting at once could lose its new
            // directory before its first record, and stop.)
            if let Some(dir) = partial.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
    }
}

/// [`Repair::PercentEncodeIris`].
fn percent_encode_iris(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let taken = match c {
            // A comment, to the end of its line.
            '#' => rest.find('\n').unwrap_or(rest.len()),
            '"' | '\'' => string_end(rest),
            // A triple term's brackets.
            '<' if rest.starts_with("<<") => 2,
            '<' => {
                let end = rest[1..].find('>').map_or(rest.len(), |at| at + 2);
                encode_iri(&rest[..end], &mut out);
                rest = &rest[end..];
                continue;
            }
            c => c.len_utf8(),
        };
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    out
}

/// The length of the string literal `rest` starts with (to the end of the line if it
/// isn't closed there, or of the text if a long one isn't).
fn string_end(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let quote = bytes[0];
    let long = bytes.len() >= 3 && bytes[1] == quote && bytes[2] == quote;
    let close: &[u8] = match long {
        true => &bytes[..3],
        false => &bytes[..1],
    };
    let mut at = close.len();
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at += 2;
            continue;
        }
        if bytes[at..].starts_with(close) {
            return at + close.len();
        }
        if !long && bytes[at] == b'\n' {
            return at;
        }
        at += 1;
    }
    bytes.len()
}

/// `iri` (`<…>`, or `<…` unclosed) to `out` with what IRIs can't hold percent-encoded.
fn encode_iri(iri: &str, out: &mut String) {
    let bytes = iri.as_bytes();
    for (at, c) in iri.char_indices() {
        let first = at == 0;
        let last = at + 1 == bytes.len() && c == '>';
        match c {
            '<' if first => out.push(c),
            '>' if last => out.push(c),
            '%' if bytes.len() > at + 2
                && bytes[at + 1].is_ascii_hexdigit()
                && bytes[at + 2].is_ascii_hexdigit() =>
            {
                out.push(c)
            }
            '%' | ' ' | '"' | '{' | '}' | '|' | '^' | '`' | '<' | '>' => percent_encode(c, out),
            c if c.is_control() => percent_encode(c, out),
            c => out.push(c),
        }
    }
}

fn percent_encode(c: char, out: &mut String) {
    let mut buffer = [0; 4];
    for byte in c.encode_utf8(&mut buffer).bytes() {
        out.push_str(&format!("%{byte:02X}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs before each of a load's statements is read again in its file, with its number.
    pub(super) type BeforeReading = Box<dyn FnMut(u64) + Send>;

    thread_local! {
        /// The next load's.
        pub(super) static BEFORE_READING: std::cell::Cell<Option<BeforeReading>> =
            const { std::cell::Cell::new(None) };
        /// Repeat a candidate load ID across simulated process restarts.
        pub(super) static CLOCK_AND_SEQUENCE: std::cell::Cell<Option<(u128, u64)>> =
            const { std::cell::Cell::new(None) };
        /// The quarantine directory's sync after a resolution's append fails.
        pub(super) static FAIL_LOG_DIR_SYNC: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// A resolution's append fails before it writes anything.
        pub(super) static FAIL_RESOLUTION_APPEND: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// A resolution's append writes half its record, then fails.
        pub(super) static TORN_RESOLUTION_APPEND: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// Taking back what a failed append wrote fails.
        pub(super) static FAIL_TAKE_BACK: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
        /// The process stops (exits with [`STOPPED`], nothing unwound) at this point of a
        /// readmission.
        static STOP_AT: std::cell::Cell<Option<Stop>> = const { std::cell::Cell::new(None) };
    }

    /// Where a readmission can be stopped as by a crash.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Stop {
        /// The readmission's commit has returned; its resolution is in whatever state the
        /// readmission left it.
        AfterCommit,
        /// The readmission's resolution is durable, and its commit's record not yet written.
        InNote,
    }

    /// The exit status of a process stopped at a [`Stop`].
    const STOPPED: i32 = 86;

    pub(super) fn stop_at(point: Stop) {
        if STOP_AT.get() == Some(point) {
            std::process::exit(STOPPED);
        }
    }

    const P: &str = "<http://example.com/p>";
    const O: &str = "<http://example.com/o>";

    // Spec: docs/design/quarantine.md sections 2 and 3 require distinct load IDs and
    // persistent resolutions. Repeating the allocator inputs across a restart must
    // retain the two old discards and list the new statement as open.
    #[test]
    fn restart_preserves_resolved_and_new_records() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let file = dir.path().join("bad.nt");
        let request = crate::BulkLoadRequest {
            files: vec![file.clone()],
            replace: false,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: None,
        };
        let repeated_inputs = Some((1_800_000_000_000, 0));
        let open = || crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let all = QuarantineFilter {
            state: EntryState::All,
            ..Default::default()
        };

        fs::write(
            &file,
            "<http://example.com/a> <http://example.com/p> .\n\
             <http://example.com/b> <http://example.com/p> .\n",
        )
        .unwrap();
        let old = {
            let store = open();
            CLOCK_AND_SEQUENCE.set(repeated_inputs);
            let report = store.bulk_load(&request).unwrap();
            let ids: Vec<_> = report
                .examples
                .iter()
                .map(|record| record.id.clone())
                .collect();
            assert_eq!(store.quarantine().discard(&ids, None).unwrap(), 2);
            report
        };
        // The forced clock and sequence took effect, so the second load really meets an id
        // that is already on disk.
        assert_eq!(old.load.as_deref(), Some("1800000000000-0"));
        fs::write(&file, "<http://example.com/c> <http://example.com/p> .\n").unwrap();
        let new = {
            let store = open();
            CLOCK_AND_SEQUENCE.set(repeated_inputs);
            store.bulk_load(&request).unwrap()
        };

        let store = open();
        let quarantine = store.quarantine();
        let records = quarantine.list(&all).unwrap();
        let resolved = records
            .iter()
            .filter(|record| record.resolution.is_some())
            .count();
        assert_eq!(
            (resolved, records.len() - resolved),
            (2, 1),
            "old load {:?}, new load {:?}, records: {records:?}",
            old.load,
            new.load,
        );
        assert_ne!(old.load, new.load);
        assert_eq!(quarantine.open_count(), 1);
    }

    /// An on-disk store in `dir` whose quarantine holds two statements from one Turtle load:
    /// one with a blank node, one without. Returns their ids, the blank node's first.
    fn quarantined(store_dir: &Path, dir: &Path) -> [String; 2] {
        let file = dir.join("bad.ttl");
        fs::write(
            &file,
            "@prefix : <http://example.com/> .\n_:b :p :o :extra .\n<http://example.com/x> :p :q :extra .\n",
        )
        .unwrap();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(store_dir)).unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![file],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let items = store
            .quarantine()
            .list(&QuarantineFilter::default())
            .unwrap();
        assert_eq!(items.len(), 2);
        let blank =
            |item: &QuarantineItem| item.statement.text.as_deref().unwrap().starts_with("_:");
        let first = items.iter().find(|item| blank(item)).unwrap();
        let second = items.iter().find(|item| !blank(item)).unwrap();
        [first.statement.id.clone(), second.statement.id.clone()]
    }

    /// Re-admits `id` as `_:b :p :o`, with fresh blank nodes: every admission writes a new one.
    fn readmit_fresh(store: &crate::StoreService, id: &str) -> Result<Resolution, MutationError> {
        let pipeline = crate::MutationPipeline::new(
            std::sync::Arc::new(store.clone()),
            std::sync::Arc::new(nrese_reasoner::ReasonerService::new(
                nrese_reasoner::ReasonerConfig::default(),
            )),
        );
        super::readmit(
            &pipeline,
            &crate::Requester::all(),
            &MutationTicket::new(),
            id,
            &Readmission {
                text: Some(format!("_:b {P} {O} .")),
                fresh_blank_nodes: true,
                ..Default::default()
            },
        )
    }

    /// How many `?b :p :o` the data holds: the readmitted statement's copies.
    fn copies(store: &crate::StoreService) -> u64 {
        let result = store
            .execute_query_str(&format!("SELECT (COUNT(*) AS ?n) WHERE {{ ?b {P} {O} }}"))
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&result.payload).unwrap();
        json["results"]["bindings"][0]["n"]["value"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }

    const CHILD: &str = "NRESE_Q06_STOP_CHILD";

    /// The child's part of [`a_readmission_stopped_as_by_a_crash_is_admitted_once`]: readmits
    /// the statement and stops at the point its environment names.
    fn readmit_and_stop(spec: &str) {
        let mut parts = spec.split('\t');
        let (point, store_dir, id) = (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        );
        STOP_AT.set(Some(match point {
            "after-commit" => Stop::AfterCommit,
            "in-note" => Stop::InNote,
            other => panic!("no stop point {other}"),
        }));
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(store_dir)).unwrap();
        // Where the point isn't reached, the readmission completes and the child passes.
        readmit_fresh(&store, id).unwrap();
    }

    /// A readmission whose process stops at any point is admitted once: after the restart the
    /// statement is either resolved with its data in, or open with its data out, and a
    /// re-admission of an open one makes exactly one copy (`Readmission::fresh_blank_nodes`;
    /// docs/design/quarantine.md). The child process (this test binary again) readmits `_:b :p
    /// :o` with fresh blank nodes and exits, unwinding nothing, at the point; the parent
    /// reopens, readmits it if it is open, and counts. Before the fix the resolution was
    /// appended after the commit: stopped between them, the statement reopened open with its
    /// data in, and the re-admission made a second copy. Row `in-note` is a guard on trees
    /// without that point (the child completes, nothing stops).
    #[test]
    fn a_readmission_stopped_as_by_a_crash_is_admitted_once() {
        if let Ok(spec) = std::env::var(CHILD) {
            readmit_and_stop(&spec);
            return;
        }
        let mut wrong = Vec::new();
        for point in ["after-commit", "in-note"] {
            let dir = tempfile::tempdir().unwrap();
            let store_dir = dir.path().join("store");
            let [id, _] = quarantined(&store_dir, dir.path());
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "quarantine::tests::a_readmission_stopped_as_by_a_crash_is_admitted_once",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, format!("{point}\t{}\t{id}", store_dir.display()))
                .status()
                .unwrap();
            let stopped = status.code() == Some(STOPPED);
            if !stopped && !status.success() {
                wrong.push(format!("row {point}: the child failed: {status}"));
                continue;
            }
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            let open = store
                .quarantine()
                .get(&id)
                .unwrap()
                .unwrap()
                .resolution
                .is_none();
            let before = copies(&store);
            if open && let Err(error) = readmit_fresh(&store, &id) {
                wrong.push(format!("row {point}: the re-admission: {error}"));
            }
            let after = copies(&store);
            eprintln!(
                "row {point}: stopped {stopped}, reopened open {open} with {before} copies, \
                 {after} after"
            );
            if after != 1 {
                wrong.push(format!(
                    "row {point}: {after} copies of the statement, not 1"
                ));
            }
            if store
                .quarantine()
                .get(&id)
                .unwrap()
                .unwrap()
                .resolution
                .is_none()
            {
                wrong.push(format!("row {point}: still open at the end"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A readmission whose resolution can't be recorded doesn't stay committed: retried once
    /// the fault is gone, the statement has exactly one copy. Rows: the append fails before it
    /// writes; the quarantine directory's sync after it fails. Before the fix the commit came
    /// first: the error left the statement open with its data in, and the retry made a second
    /// copy.
    #[test]
    fn a_readmission_whose_resolution_fails_is_not_committed_twice() {
        let rows: [(&str, &'static std::thread::LocalKey<std::cell::Cell<bool>>); 2] = [
            ("the append fails", &FAIL_RESOLUTION_APPEND),
            ("the directory sync fails", &FAIL_LOG_DIR_SYNC),
        ];
        let mut wrong = Vec::new();
        for (row, fault) in rows {
            let dir = tempfile::tempdir().unwrap();
            let store_dir = dir.path().join("store");
            let [id, _] = quarantined(&store_dir, dir.path());
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            fault.set(true);
            let first = readmit_fresh(&store, &id);
            fault.set(false);
            if first.is_ok() {
                wrong.push(format!(
                    "row {row}: acknowledged though its resolution failed"
                ));
            }
            let retried = readmit_fresh(&store, &id);
            let copies = copies(&store);
            eprintln!(
                "row {row}: first ok {}, retry {retried:?}, {copies} copies",
                first.is_ok()
            );
            if retried.is_err() {
                wrong.push(format!("row {row}: the retry failed: {retried:?}"));
            }
            if copies != 1 {
                wrong.push(format!(
                    "row {row}: {copies} copies of the statement, not 1"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The resolutions log's line for `resolution`.
    fn line(resolution: &Resolution) -> String {
        format!("{}\n", serde_json::to_string(resolution).unwrap())
    }

    /// A readmission is in effect only where its revision is in the data (§ invariant D of the
    /// Q06 remainder design): one logged for a revision the store doesn't hold (its commit lost
    /// to a power loss under `OsBuffered`, or an older image under this quarantine) is open
    /// again after a start, and stays open once later commits pass that revision. A discard
    /// after it is kept. Before the fix the store listed it readmitted, its data never in.
    #[test]
    fn a_readmission_beyond_the_stores_revision_is_open_again() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let [readmitted, discarded] = quarantined(&store_dir, dir.path());
        let revision = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store.engine().snapshot().revision()
        };
        let log = store_dir.join(DIR).join(RESOLUTIONS);
        let mut text = fs::read_to_string(&log).unwrap_or_default();
        text.push_str(&line(&Resolution {
            id: readmitted.clone(),
            outcome: Outcome::Readmitted {
                revision: revision + 3,
            },
            at: 0,
            repairs: Vec::new(),
            text: None,
            note: None,
        }));
        text.push_str(&line(&Resolution {
            id: discarded.clone(),
            outcome: Outcome::Discarded,
            at: 0,
            repairs: Vec::new(),
            text: None,
            note: None,
        }));
        fs::write(&log, text).unwrap();
        let mut wrong = Vec::new();
        let check = |store: &crate::StoreService, when: &str, wrong: &mut Vec<String>| {
            let readmission = store.quarantine().get(&readmitted).unwrap().unwrap();
            let discard = store.quarantine().get(&discarded).unwrap().unwrap();
            eprintln!(
                "{when}: readmission {:?}, discard {:?}",
                readmission.resolution, discard.resolution
            );
            if readmission.resolution.is_some() {
                wrong.push(format!(
                    "{when}: listed readmitted, its revision not in the data"
                ));
            }
            if discard.resolution.is_none() {
                wrong.push(format!("{when}: the discard after it was lost"));
            }
        };
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        check(&store, "after a start", &mut wrong);
        let pipeline = crate::MutationPipeline::new(
            std::sync::Arc::new(store.clone()),
            std::sync::Arc::new(nrese_reasoner::ReasonerService::new(
                nrese_reasoner::ReasonerConfig::default(),
            )),
        );
        for n in 0..4 {
            pipeline
                .execute_update_str(&format!(
                    "INSERT DATA {{ <http://example.com/n{n}> {P} {O} }}"
                ))
                .unwrap();
        }
        drop(pipeline);
        if store.engine().snapshot().revision() < revision + 3 {
            wrong.push("the commits didn't pass the logged revision".to_owned());
        }
        drop(store);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        check(&store, "after commits past it and a restart", &mut wrong);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // Spec: docs/design/quarantine.md section 2: past the bound on the contexts of one
    // load's records together, whatever their formats, a record keeps its text without its
    // context and says it isn't whole.
    #[test]
    fn a_loads_records_keep_contexts_up_to_a_bound_together() {
        let dir = tempfile::tempdir().unwrap();
        let context = r#"{"p": "urn:p"}"#;
        let bad = r#"{"@id": 42}"#;
        let json = dir.path().join("a.jsonld");
        fs::write(
            &json,
            format!(r#"{{"@context": {context}, "@graph": [{bad}, {bad}, {bad}]}}"#),
        )
        .unwrap();
        let turtle = dir.path().join("b.ttl");
        fs::write(&turtle, "@prefix e: <urn:e:> .\ne:s e:p .\n").unwrap();
        let store = crate::StoreService::new(crate::StoreConfig {
            quarantine_context_bytes: 2 * context.len() as u64,
            ..crate::StoreConfig::in_memory()
        })
        .unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![json, turtle],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let listed = store.quarantine().list(&QuarantineFilter::default());
        let listed = listed.unwrap();
        let kept: Vec<_> = listed
            .iter()
            .map(|item| &item.statement)
            .map(|s| (s.text.as_deref(), &*s.context, s.truncated))
            .collect();
        assert_eq!(
            kept,
            [
                (Some(bad), context, false),
                (Some(bad), context, false),
                (Some(bad), "", true),
                (Some("e:s e:p ."), "", true),
            ]
        );
    }

    // Spec: docs/design/quarantine.md section 1: a load goes on where its file was removed
    // meanwhile, and counts what it lost as if the file were there.
    #[test]
    fn an_error_is_counted_though_its_file_was_removed_during_the_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ttl");
        let text = "<urn:s> <urn:p> 1, <urn:a b> .\n<urn:s> <urn:p> 1, <urn:c d> .\n";
        fs::write(&path, text).unwrap();
        let read = nrese_rdf_io::RdfParser::from_format(RdfFormat::Turtle)
            .recovering()
            .for_slice(text.as_bytes());
        let errors: Vec<_> = read
            .filter_map(|quad| match quad {
                Err(nrese_rdf_io::RdfParseError::Syntax(error)) => Some(error),
                _ => None,
            })
            .collect();
        let version = FileVersion::of(fs::metadata(&path));
        let quarantine = Quarantine::open(None, 0, &crate::StoreConfig::in_memory()).unwrap();
        let file = LoadFile {
            path: path.clone(),
            format: RdfFormat::Turtle,
            base: None,
        };
        let collector = quarantine.begin(vec![file], &GraphName::DefaultGraph, String::new());
        collector.add(0, version, &errors[0]).unwrap();
        fs::remove_file(&path).unwrap();
        collector.add(0, version, &errors[1]).unwrap();
        let quarantined = collector.commit();
        assert_eq!((quarantined.count, quarantined.lost), (2, (4, true)));
    }

    // Spec: docs/design/quarantine.md section 2: a text longer than
    // `store.quarantine_text_bytes` keeps its start, and an RDF/XML or JSON-LD context longer
    // than it is left out; both are marked. A Turtle context isn't bounded by it.
    #[test]
    fn a_statements_text_and_document_context_are_kept_up_to_the_setting() {
        let dir = tempfile::tempdir().unwrap();
        let bad = r#"{"@id": 42}"#;
        let json = |name: &str, context: &str| {
            let path = dir.path().join(name);
            let document =
                format!(r#"{{"@context": {context}, "@graph": [{bad}, {{"@id": 422}}]}}"#);
            fs::write(&path, document).unwrap();
            path
        };
        let fits = json("a.jsonld", r#"{"p":"u:p"}"#);
        let longer = json("b.jsonld", r#"{"p":"u:pp"}"#);
        let turtle = dir.path().join("c.ttl");
        fs::write(&turtle, "@prefix e: <urn:e:> .\ne:ss e:pp .\n").unwrap();
        let store = crate::StoreService::new(crate::StoreConfig {
            quarantine_text_bytes: bad.len() as u64,
            ..crate::StoreConfig::in_memory()
        })
        .unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![fits, longer, turtle],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let listed = store.quarantine().list(&QuarantineFilter::default());
        let listed = listed.unwrap();
        let kept: Vec<_> = listed
            .iter()
            .map(|item| &item.statement)
            .map(|s| {
                // Without the line of the file's own base IRI, which a Turtle context starts with.
                let context = &s.context[s.context.find("@prefix").unwrap_or(0)..];
                (s.text.as_deref().unwrap(), context, s.truncated)
            })
            .collect();
        let (context, prefix) = (r#"{"p":"u:p"}"#, "@prefix e: <urn:e:> .\n");
        assert_eq!(
            kept,
            [
                (bad, context, false),
                (r#"{"@id": 422"#, context, true),
                (bad, "", true),
                (r#"{"@id": 422"#, "", true),
                ("e:ss e:pp .", prefix, false),
            ]
        );
    }

    // Spec: docs/design/quarantine.md section 2: an RDF/XML or JSON-LD statement's line and
    // column are counted in the file. Wherever a buffer of it ends and the count starts, they are
    // those of a plain count of its bytes.
    #[test]
    fn a_place_is_the_same_wherever_a_buffer_ends() {
        let plain = |bytes: &[u8]| {
            bytes
                .iter()
                .fold((0, 0), |(line, column), byte| match byte {
                    b'\n' => (line + 1, 0),
                    0x80..=0xBF => (line, column),
                    _ => (line, column + 1),
                })
        };
        let after = |length: usize, end: &[u8]| [&b"x".repeat(length)[..], end].concat();
        let texts = [
            // A line feed as a buffer's last byte, and as its first; one alone in a buffer.
            after(WINDOW - 1, b"\nab\nc"),
            after(WINDOW, b"\nab"),
            after(WINDOW, &after(WINDOW, b"\n")),
            // A character across two buffers, after each of its bytes; after a line feed, too.
            after(WINDOW - 1, "éa\nb".as_bytes()),
            after(WINDOW - 1, "😀a".as_bytes()),
            after(WINDOW - 2, "😀a".as_bytes()),
            after(WINDOW - 3, "😀a".as_bytes()),
            after(WINDOW - 2, "\né".as_bytes()),
            // A line longer than two buffers, of characters of two bytes.
            [&b"a\n"[..], "é".repeat(WINDOW + 3).as_bytes(), b"\nb"].concat(),
            // Bytes that aren't UTF-8.
            after(WINDOW - 1, b"\xC3(\xFF\x80\n\x80\xE2\x82"),
            b"\n".repeat(2 * WINDOW + 1),
            Vec::new(),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rdf");
        let mut wrong = Vec::new();
        for (n, text) in texts.iter().enumerate() {
            fs::write(&path, text).unwrap();
            let version = FileVersion::of(fs::metadata(&path)).unwrap();
            let edges = [0, 1, WINDOW - 1, WINDOW, WINDOW + 1, 2 * WINDOW, text.len()];
            let edges = edges.map(|edge| edge.min(text.len()));
            // From the start, then on from there, or back to an earlier byte.
            for first in edges {
                for then in edges {
                    let mut file = Reread::open(&path, version).unwrap();
                    for offset in [first, then] {
                        let at = file.place(offset as u64).unwrap();
                        let right = plain(&text[..offset]);
                        if ((at.line, at.column), at.offset) != (right, offset as u64) {
                            wrong.push(format!(
                                "text {n}, {first} then {then}: {at:?} for {right:?}"
                            ));
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // Spec: docs/design/quarantine.md section 2: a text is cut before a character that would
    // pass the setting; only bytes that aren't UTF-8 in the file make it `not_utf8`.
    #[test]
    fn a_text_cut_inside_a_character_ends_before_it() {
        let dir = tempfile::tempdir().unwrap();
        // The text kept is cut after the seventh byte.
        let lines: [(&[u8], &str, bool); 5] = [
            // The first of two bytes of `é`; the second; the third of four.
            ("<urn:aé> bad .\n".as_bytes(), "<urn:a", false),
            ("<ur:aé> bad .\n".as_bytes(), "<ur:aé", false),
            ("<u:a😀> bad .\n".as_bytes(), "<u:a", false),
            // Inside `é`, after a byte that isn't UTF-8.
            (b"<ur\xff:a\xc3\xa9> bad .\n", "<ur\u{fffd}:a", true),
            // The start of a character that doesn't go on: a byte that isn't UTF-8.
            (b"<urn:a\xc3(> bad .\n", "<urn:a\u{fffd}", true),
        ];
        let mut files = Vec::new();
        for (n, (line, ..)) in lines.iter().enumerate() {
            let path = dir.path().join(format!("{n}.nt"));
            fs::write(&path, line).unwrap();
            files.push(path);
        }
        let store = crate::StoreService::new(crate::StoreConfig {
            quarantine_text_bytes: 7,
            ..crate::StoreConfig::in_memory()
        })
        .unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files,
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let listed = store.quarantine().list(&QuarantineFilter::default());
        let listed = listed.unwrap();
        let kept: Vec<_> = listed
            .iter()
            .map(|item| &item.statement)
            .map(|s| (s.text.as_deref().unwrap(), s.truncated, s.not_utf8))
            .collect();
        assert_eq!(kept, lines.map(|(_, text, bad)| (text, true, bad)));
    }

    type Loaded = (
        StoreResult<crate::BulkLoadReport>,
        Vec<QuarantinedStatement>,
    );

    /// [`load_here`] on `threads` threads, its bad statements quarantined.
    fn load_on(threads: usize, path: &Path, before: BeforeReading) -> Loaded {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
        let quarantine = InvalidStatements::Quarantine;
        (pool.build().unwrap()).install(|| load_here(path, quarantine, before))
    }

    /// Loads `path` into a new store in memory, `before` running before each of its bad
    /// statements is read again.
    fn load_here(path: &Path, invalid: InvalidStatements, before: BeforeReading) -> Loaded {
        BEFORE_READING.set(Some(before));
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let loaded = store.bulk_load(&crate::BulkLoadRequest {
            files: vec![path.to_owned()],
            replace: false,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: Some(invalid),
        });
        let listed = store.quarantine().list(&QuarantineFilter::default());
        let listed = listed.unwrap().into_iter().map(|item| item.statement);
        (loaded, listed.collect())
    }

    /// Spec: docs/design/quarantine.md section 2: `line` is where the statement starts in the
    /// document, whose lines end in `\n`, `\r` or `\r\n`. The message of a load that stops there, a
    /// load's report and the quarantine's record name the same one, read whole and in parts.
    #[test]
    fn a_bad_line_has_one_number_however_lines_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut wrong = Vec::new();
        for (name, end) in [
            ("a.nt", "\n"),
            ("a.nt", "\r\n"),
            ("a.nq", "\r\n"),
            ("a.nt", "\r"),
        ] {
            let path = dir.path().join(name);
            // On four threads the parts begin at the lines 1, 12, 22 and 32.
            for bad in [1, 12, 13, 22, 40] {
                let subject = |n| if n == bad { "<urn:a b>" } else { "<urn:a_b>" };
                let document: String = (1..=40)
                    .map(|n| format!("{} <urn:p> <urn:o> .{end}", subject(n)))
                    .collect();
                fs::write(&path, document).unwrap();
                for threads in [1, 4] {
                    let (loaded, listed) = load_on(threads, &path, Box::new(|_| ()));
                    let reported = loaded.unwrap().examples[0].line;
                    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
                    let strict = || load_here(&path, InvalidStatements::Strict, Box::new(|_| ()));
                    let message = pool
                        .build()
                        .unwrap()
                        .install(strict)
                        .0
                        .unwrap_err()
                        .to_string();
                    if (reported, listed[0].line) != (bad, bad)
                        || !message.contains(&format!("line {bad}, "))
                    {
                        wrong.push((name, end, bad, threads, reported, listed[0].line, message));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Overwrites `path` with another text of `document`'s length.
    fn overwrite(path: &Path, document: &str) {
        fs::write(path, document.replace("old", "new")).unwrap();
    }

    fn set_written(path: &Path, at: SystemTime) {
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(at).unwrap();
    }

    /// Spec: docs/design/quarantine.md sections 1 and 2: what a record has of a file is of the
    /// file the load read. Where that file is changed or gone before a bad statement is read
    /// again, its record is without its text, those before it keep theirs, the load goes on, and
    /// counts what it lost all the same.
    #[test]
    fn a_record_has_nothing_of_a_file_changed_during_the_load() {
        // Two bad statements around a good one; how many a bad one holds, and whether that is
        // told exactly.
        let documents = [
            (
                "a.nt",
                "<urn:a b> <urn:p> \"old\" .\n<urn:s> <urn:p> \"kept\" .\n<urn:c d> <urn:p> \"old\" .\n",
                (1, false),
            ),
            (
                "a.ttl",
                "<urn:a b> <urn:p> \"old\", \"old2\" .\n<urn:s> <urn:p> \"kept\" .\n<urn:c d> <urn:p> \"old\", \"old2\" .\n",
                (2, true),
            ),
            (
                "a.rdf",
                r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="urn:e:">
<r:Description r:about="urn:a b" e:p="old" e:q="old"/>
<r:Description r:about="urn:s" e:p="kept"/>
<r:Description r:about="urn:c d" e:p="old" e:q="old"/>
</r:RDF>"#,
                (2, false),
            ),
            (
                "a.jsonld",
                r#"[{"@id": 1, "urn:p": "old"}, {"@id": "urn:s", "urn:p": "kept"}, {"@id": 2, "urn:p": "old"}]"#,
                (1, true),
            ),
        ];
        type Change = fn(&Path, &str);
        let changes: [(&str, Change); 3] = [
            ("overwritten", |path, document| {
                overwrite(path, document);
                let later = SystemTime::now() + std::time::Duration::from_secs(10);
                set_written(path, later);
            }),
            ("cut", |path, document| {
                fs::write(path, &document[..40]).unwrap();
            }),
            ("removed", |path, _| fs::remove_file(path).unwrap()),
        ];
        // As long and as old as before: told by the file's number and the time of its last change.
        #[cfg(not(unix))]
        let unseen: [(&str, Change); 0] = [];
        #[cfg(unix)]
        let unseen: [(&str, Change); 3] = [
            ("overwritten, its time set back", |path, document| {
                use std::os::unix::fs::MetadataExt;
                let before = fs::metadata(path).unwrap();
                let changed = |file: &fs::Metadata| (file.ctime(), file.ctime_nsec());
                // The clock of a file system can be coarse.
                while changed(&fs::metadata(path).unwrap()) == changed(&before) {
                    overwrite(path, document);
                    set_written(path, before.modified().unwrap());
                }
            }),
            ("another file of its name", |path, document| {
                let written = fs::metadata(path).unwrap().modified().unwrap();
                let other = path.with_extension("other");
                overwrite(&other, document);
                set_written(&other, written);
                fs::rename(&other, path).unwrap();
            }),
            ("a directory of its name", |path, _| {
                fs::remove_file(path).unwrap();
                fs::create_dir(path).unwrap();
            }),
        ];
        let mut wrong = Vec::new();
        for (name, document, holds) in documents {
            for (what, change) in changes.iter().chain(&unseen) {
                // Before the first bad statement is read again, or the second.
                for at in [0, 1] {
                    let dir = tempfile::tempdir().unwrap();
                    let path = dir.path().join(name);
                    fs::write(&path, document).unwrap();
                    let (read, change) = (path.clone(), *change);
                    let before = move |n| {
                        if n == at {
                            change(&read, document);
                        }
                    };
                    let (loaded, listed) = load_on(1, &path, Box::new(before));
                    let loaded = loaded.map(|report| {
                        let lost = (report.quarantined, report.quarantined_at_least);
                        (report.inserted, lost)
                    });
                    // Whether each has its text, and whether its line is known: a Turtle parser
                    // counts the lines itself.
                    let kept: Vec<_> = (listed.into_iter())
                        .map(|s| (s.text.map(|text| text.contains("old")), s.line > 0))
                        .collect();
                    let gone = (None, name == "a.ttl");
                    let first = match at {
                        0 => gone,
                        _ => (Some(true), true),
                    };
                    // On Windows a file that is open stays as it was once it is removed: what
                    // is read there is of the file read. Only its path no longer leads to it.
                    let second = match cfg!(windows) && *what == "removed" && at == 1 {
                        true => (Some(true), name != "a.nt"),
                        false => gone,
                    };
                    if !matches!(loaded, Ok((1, told)) if told == (2 * holds.0, holds.1))
                        || kept != [first, second]
                    {
                        wrong.push((name, what, at, loaded, kept));
                    }
                }
            }
            // Left as it is, the file gives both texts, lines and counts.
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            fs::write(&path, document).unwrap();
            let (loaded, listed) = load_on(1, &path, Box::new(|_| ()));
            let loaded = loaded.unwrap();
            assert_eq!(
                (loaded.quarantined, loaded.quarantined_at_least),
                (2 * holds.0, holds.1),
                "{name}"
            );
            assert!(listed.iter().all(|s| s.text.is_some() && s.line > 0));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec: docs/design/quarantine.md section 2: a record has its element verbatim, and the line and
    /// column it starts at, wherever a piece of the file that is read back ends.
    ///
    /// - Input: bad elements one after another over some ten pieces, of many lengths, one of them
    ///   longer than a piece, with characters of two bytes. More than may wait for their records, which
    ///   are made on the parser's thread or beside it, where the first takes long enough for the parser
    ///   to come and wait: one after another in either case.
    #[test]
    fn a_text_and_its_place_are_right_wherever_a_piece_ends() {
        let elements: Vec<String> = (0..1_200)
            .map(|i| {
                let long = if i == 200 { WINDOW } else { i * 7 % 1000 };
                format!(
                    "<r:Description r:about=\"urn:a {i}\" e:p=\"{}\"/>",
                    "é".repeat(long / 2)
                )
            })
            .collect();
        // Two on each line, the second behind a character of two bytes in a comment.
        let mut document = String::from(
            "<r:RDF xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"urn:e:\">\n",
        );
        let mut right = Vec::new();
        for (line, pair) in elements.chunks(2).enumerate() {
            document += &format!("{}<!--é-->{}\n", pair[0], pair[1]);
            let column = pair[0].chars().count() + "<!--é-->".chars().count();
            right.push((line as u64 + 2, 1, pair[0].clone()));
            right.push((line as u64 + 2, column as u64 + 1, pair[1].clone()));
        }
        document += "</r:RDF>";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rdf");
        fs::write(&path, document).unwrap();
        for threads in [1, 4] {
            let slow = |n| {
                if n == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            };
            let (loaded, listed) = load_on(threads, &path, Box::new(slow));
            assert_eq!(loaded.unwrap().quarantined_records, 1_200);
            assert_eq!(listed.len(), 1_200);
            let kept = (listed.into_iter()).map(|s| (s.line, s.column, s.text.unwrap()));
            for (kept, right) in kept.zip(&right) {
                assert_eq!(kept, *right, "{threads} threads");
            }
        }
    }

    /// An RDF/XML document of a good element, `bad` ones and `end`.
    fn elements(bad: usize, end: &str) -> String {
        let elements: String = (0..bad)
            .map(|i| format!("<r:Description r:about=\"urn:a {i}\" e:p=\"bad\"/>"))
            .collect();
        format!(
            "<r:RDF xmlns:r=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"urn:e:\">\
             <r:Description r:about=\"urn:s\" e:p=\"good\"/>{elements}{end}"
        )
    }

    /// Spec: docs/design/quarantine.md section 1: malformed XML stops the load, also behind bad
    /// elements that wait for their records, and nothing of them is kept.
    #[test]
    fn malformed_xml_behind_many_bad_elements_keeps_none_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rdf");
        fs::write(&path, elements(300, "<r:Description></e:other>")).unwrap();
        for threads in [1, 4] {
            let (loaded, listed) = load_on(threads, &path, Box::new(|_| ()));
            assert!(
                matches!(loaded, Err(StoreError::FileParse { .. })),
                "{loaded:?}"
            );
            assert!(listed.is_empty(), "{threads} threads: {}", listed.len());
        }
    }

    /// Spec: a panic while a record is made reaches the load's caller, wherever the record is made; the
    /// parser doesn't wait for a task that is gone.
    #[test]
    fn a_panic_beside_the_parser_reaches_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rdf");
        fs::write(&path, elements(200, "</r:RDF>")).unwrap();
        for threads in [1, 4] {
            for at in [0, 20, 199] {
                let before: BeforeReading = Box::new(move |n| assert_ne!(n, at, "as meant"));
                let load = std::panic::AssertUnwindSafe(|| load_on(threads, &path, before));
                let loaded = std::panic::catch_unwind(load);
                assert!(loaded.is_err(), "{threads} threads, at {at}");
            }
        }
    }

    /// Spec: docs/design/quarantine.md section 2: of many bad elements, those read again before their
    /// file is removed keep their texts and lines, and no later one has any. On Windows a file that is
    /// open stays readable.
    #[test]
    fn a_file_removed_between_many_bad_elements_keeps_the_texts_before() {
        for threads in [1, 4] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.rdf");
            fs::write(&path, elements(300, "</r:RDF>")).unwrap();
            let read = path.clone();
            let before = move |n| {
                if n == 100 {
                    // The clock of a file system can be coarse.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    fs::remove_file(&read).unwrap();
                }
            };
            let (loaded, listed) = load_on(threads, &path, Box::new(before));
            assert_eq!(loaded.unwrap().quarantined_records, 300);
            let kept: Vec<_> = (listed.iter())
                .map(|s| (s.text.is_some(), s.line > 0))
                .collect();
            let right: Vec<_> = (0..300)
                .map(|i| (i < 100 || cfg!(windows), i < 100 || cfg!(windows)))
                .collect();
            assert_eq!(kept, right, "{threads} threads");
        }
    }

    /// Spec: docs/design/quarantine.md section 3: a load whose bad statements can't be recorded fails,
    /// and publishes nothing, also where their records are made beside the parser.
    #[test]
    fn a_record_that_fails_beside_the_parser_ends_the_load() {
        for bad in [1, 200] {
            for threads in [1, 4] {
                let dir = tempfile::tempdir().unwrap();
                let store_dir = dir.path().join("store");
                let path = dir.path().join("a.rdf");
                fs::write(&path, elements(bad, "</r:RDF>")).unwrap();
                let store =
                    crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
                // A file where the quarantine's directory would be made for the first of them.
                fs::write(store_dir.join(DIR), "").unwrap();
                let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
                let loaded = pool.build().unwrap().install(|| {
                    store.bulk_load(&crate::BulkLoadRequest {
                        files: vec![path],
                        replace: false,
                        graph: crate::GraphTarget::DefaultGraph,
                        invalid: Some(InvalidStatements::Quarantine),
                    })
                });
                assert!(
                    matches!(loaded, Err(StoreError::Io(_))),
                    "{bad} bad, {threads} threads: {loaded:?}"
                );
                assert_eq!(store.quarantine().open_count(), 0);
                assert_eq!(store.engine().snapshot().revision(), 0);
            }
        }
    }

    /// Spec: docs/design/quarantine.md section 2: a record's line is the document's. A part of an
    /// N-Triples file is read on its own, and the lines before it are counted in the file: where
    /// that is gone by then, the line is told as unknown.
    #[test]
    fn a_line_that_cant_be_counted_in_the_file_read_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.nt");
        let lines = (1..=64).map(|n| format!("<urn:a b> <urn:p> \"{n}\" .\n"));
        let document = lines.collect::<String>();
        fs::write(&path, &document).unwrap();
        let read = path.clone();
        let before = move |n| {
            if n == 0 {
                fs::remove_file(&read).unwrap();
            }
        };
        let (loaded, listed) = load_on(4, &path, Box::new(before));
        assert_eq!(loaded.unwrap().quarantined_records, 64);
        // The parts' errors come in any order: some may have been read before the removal, and one
        // may have its line and no text. An id ends in the statement's byte.
        let wrong: Vec<_> = (listed.iter())
            .map(|s| {
                let (_, byte) = s.id.rsplit_once('.').unwrap();
                let before = &document[..byte.parse::<usize>().unwrap()];
                let line = before.matches('\n').count() as u64 + 1;
                (line, s.line, s.text.as_deref())
            })
            .filter(|&(line, told, text)| {
                let others = |text: &str| !text.contains(&format!("\"{line}\""));
                told != 0 && told != line || text.is_some_and(others)
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
        assert!(listed.iter().any(|s| s.line == 0));
    }

    /// What the log says of each bad statement this thread quarantines.
    #[derive(Clone, Default)]
    struct Logged(std::sync::Arc<Mutex<Vec<String>>>);

    impl tracing::field::Visit for Logged {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "error" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    impl tracing::Subscriber for Logged {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut self.clone());
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Spec: docs/design/quarantine.md section 2: a line of N-Triples or N-Quads is told only of
    /// the file that was read. Where that is changed or gone, the log, the record's reason and the
    /// error that ends the load all give the byte in its place.
    #[test]
    fn a_line_of_a_file_changed_during_the_load_is_told_nowhere() {
        let bad = "<urn:s> <urn:p> \"old\" .\n<urn:a b> <urn:p> \"old\" .\n";
        // The error is at the space in the second line; the last one ends inside a statement.
        let (at, cut) = (
            bad.find("a b").unwrap() + 1,
            format!("{bad}<urn:s> <urn:p> \"old"),
        );
        type Change = fn(&Path);
        let changes: [(&str, bool, Change); 3] = [
            ("left as it is", true, |_| ()),
            ("overwritten", false, |path| {
                overwrite(path, &fs::read_to_string(path).unwrap());
                set_written(path, SystemTime::now() + std::time::Duration::from_secs(10));
            }),
            ("removed", false, |path| fs::remove_file(path).unwrap()),
        ];
        let mut wrong = Vec::new();
        for name in ["a.nt", "a.nq"] {
            for (what, known, change) in changes {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join(name);
                let mut told = Vec::new();
                for document in [bad, &cut] {
                    fs::write(&path, document).unwrap();
                    let read = path.clone();
                    let before: BeforeReading = Box::new(move |_| change(&read));
                    let logged = Logged::default();
                    let load = || load_here(&path, InvalidStatements::Quarantine, before);
                    // One thread reads the file and writes the log. The outer call keeps other
                    // tests' threads from settling that nobody listens to this message.
                    let heard = || tracing::subscriber::with_default(logged.clone(), load);
                    let heard = || nrese_engine::fault_points::warnings_from("", heard).0;
                    let pool = rayon::ThreadPoolBuilder::new().num_threads(1);
                    let (loaded, listed) = pool.build().unwrap().install(heard);
                    told.extend(logged.0.lock().unwrap().drain(..));
                    told.extend(loaded.err().map(|error| error.to_string()));
                    told.extend(
                        listed
                            .into_iter()
                            .map(|s| format!("{}: {}", s.line, s.reason)),
                    );
                }
                // The log and the record of the first load, the log and the error of the second.
                let places = match known {
                    true => ["line 2, ", "2: ", "line 2, ", "line 3, "].map(str::to_owned),
                    false => {
                        let byte = format!("byte {at}: ");
                        let last = format!("byte {}: ", bad.len());
                        [byte.clone(), format!("0: {byte}"), byte, last]
                    }
                };
                let right = told.len() == places.len()
                    && (told.iter().zip(&places)).all(|(told, place)| {
                        told.contains(place) && (known || !told.contains("line "))
                    });
                if !right {
                    wrong.push((name, what, told, places));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec: docs/design/quarantine.md section 2: where the path of a file of N-Triples leads to
    /// another one by the time the lines before a part are counted, the part's records have their
    /// text, which is of the file read, and no line. A directory's link moves no time of the file.
    #[cfg(unix)]
    #[test]
    fn a_line_counted_in_another_file_of_the_path_is_unknown() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (read, other) = (dir.path().join("v1"), dir.path().join("v2"));
        let current = dir.path().join("current");
        let lines = (1..=8).map(|n| format!("<urn:a b> <urn:p> \"{n}\" .\n"));
        let document = lines.collect::<String>();
        // As long, with more lines.
        for (to, text) in [(&read, &document), (&other, &"\n".repeat(document.len()))] {
            fs::create_dir(to).unwrap();
            fs::write(to.join("a.nt"), text).unwrap();
        }
        symlink(&read, &current).unwrap();
        let path = current.join("a.nt");
        let parts = nrese_rdf_io::RdfParser::from_format(RdfFormat::NTriples)
            .recovering()
            .split_file_for_parallel_parsing(&path, 2)
            .unwrap();
        assert_eq!(parts.len(), 2);
        let quarantine = Quarantine::open(None, 0, &crate::StoreConfig::in_memory()).unwrap();
        let file = LoadFile {
            path,
            format: RdfFormat::NTriples,
            base: None,
        };
        let collector = quarantine.begin(vec![file], &GraphName::DefaultGraph, String::new());
        for mut part in parts {
            let opened = part.reader().unwrap().get_ref().get_ref().metadata();
            let version = FileVersion::of(opened);
            let Some(Err(nrese_rdf_io::RdfParseError::Syntax(error))) = part.next() else {
                panic!("each line is a syntax error")
            };
            collector.add(0, version, &error).unwrap();
            // Before the next part's first error.
            fs::remove_file(&current).unwrap();
            symlink(&other, &current).unwrap();
        }
        let kept = collector.commit().examples;
        let kept: Vec<_> = (kept.iter())
            .map(|s| (s.text.as_deref().unwrap(), s.line))
            .collect();
        let [first, second] = kept[..] else {
            panic!("one record a part: {kept:?}")
        };
        assert_eq!(first, ("<urn:a b> <urn:p> \"1\" .", 1));
        assert!(document.lines().any(|line| line == second.0), "{second:?}");
        assert_eq!(second.1, 0, "{second:?}");
    }

    /// Spec: docs/design/quarantine.md section 5: a listing, and the look for one record, hold
    /// what they return: in a store in memory they copy no other record.
    #[test]
    fn a_listing_copies_only_what_it_returns() {
        if !nrese_exec::measure::alone() {
            return;
        }
        const RECORDS: usize = 64;
        const TEXT: usize = 100_000;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.nt");
        let line = format!("<urn:a b> <urn:p> \"{}\" .\n", "x".repeat(TEXT));
        fs::write(&path, line.repeat(RECORDS)).unwrap();
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![path],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let last = QuarantineFilter {
            offset: RECORDS - 1,
            limit: Some(1),
            ..QuarantineFilter::default()
        };
        let quarantine = store.quarantine();
        let (listed, peak) = nrese_exec::measure::measure(|| quarantine.list(&last).unwrap());
        assert_eq!(listed.len(), 1);
        assert!(peak < 2 * TEXT, "a listing of one record held {peak} bytes");
        let id = &listed[0].statement.id;
        let (found, peak) = nrese_exec::measure::measure(|| quarantine.get(id).unwrap());
        assert_eq!(found.as_ref(), listed.first());
        assert!(peak < 2 * TEXT, "the look for one record held {peak} bytes");
    }

    /// A load of one invalid statement: it publishes nothing.
    const INVALID_LOAD: &str = "_:b <urn:p> \"invalid\" extra .\n";
    /// A load of one valid and one invalid statement: it publishes.
    const MIXED_LOAD: &str = "<urn:a> <urn:p> \"valid\" .\n_:b <urn:p> \"invalid\" extra .\n";
    /// The answer to a load refused because its records couldn't be made durable by `cause`.
    fn refused(cause: &str) -> String {
        format!(
            "the load published nothing. The quarantine record couldn't be kept: {cause}. It's safe to send it again once the cause is resolved."
        )
    }

    /// A load that a store with two quarantined statements ran, its quarantine's commit
    /// meeting the failures `fail` set up.
    struct FailedCommit {
        dir: tempfile::TempDir,
        store: crate::StoreService,
        result: StoreResult<crate::BulkLoadReport>,
        /// The quarantine's listing and open count before the load.
        before: Vec<QuarantineItem>,
        open: u64,
    }

    impl FailedCommit {
        /// Loads `content`; `fail` is called with the quarantine and its directory before
        /// the load, and this thread's directory sync fault point is cleared after it.
        fn run(content: &str, fail: impl FnOnce(&Quarantine, &Path)) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store_dir = dir.path().join("store");
            quarantined(&store_dir, dir.path());
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            let before = store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap();
            let open = store.quarantine().open_count();
            let file = dir.path().join("load.nt");
            fs::write(&file, content).unwrap();
            fail(store.quarantine(), &store_dir.join(DIR));
            let result = store.bulk_load(&crate::BulkLoadRequest {
                files: vec![file],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            });
            nrese_engine::fault_points::fail_dir_sync_of(None);
            Self {
                dir,
                store,
                result,
                before,
                open,
            }
        }

        fn listed(&self) -> Vec<QuarantineItem> {
            self.store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap()
        }

        fn message(&self) -> String {
            self.result.as_ref().unwrap_err().to_string()
        }

        /// The listing and open count of the store opened again.
        fn reopened(self) -> (Vec<QuarantineItem>, u64) {
            drop(self.store);
            let store_dir = self.dir.path().join("store");
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            let listed = store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap();
            (listed, store.quarantine().open_count())
        }
    }

    /// A load refused because its records couldn't be made durable: its answer, exactly.
    #[test]
    fn a_refused_load_says_that_sending_it_again_is_safe() {
        let run = FailedCommit::run(INVALID_LOAD, |quarantine, _| {
            quarantine.fail_next_placement_sync();
        });
        assert_eq!(
            run.message(),
            refused("the quarantine's directory sync failed (a test's)")
        );
    }

    /// Spec (docs/design/quarantine.md, section 3): a load whose records can't be made durable
    /// under their waiting name is refused and publishes nothing; its file is withdrawn, so
    /// nothing of it is listed or counted, now or after a restart, and the answer says that
    /// sending it again is safe. For each way that step can fail, a load of only invalid
    /// statements (its file waits for the store's own revision) and one that would publish.
    #[test]
    fn a_load_whose_records_cant_wait_durably_is_refused_and_leaves_nothing() {
        use nrese_engine::fault_points::fail_dir_sync_of;

        type Fail = fn(&Quarantine, &Path);
        let ways: [(&str, Fail); 4] = [
            ("the directory's sync fails", |quarantine, _| {
                quarantine.fail_next_placement_sync();
            }),
            ("its removal fails too", |quarantine, _| {
                quarantine.fail_next_placement_sync();
                quarantine.fail_next_record_removal();
            }),
            ("no sync of the directory works", |_, dir| {
                fail_dir_sync_of(Some((dir, io::ErrorKind::Other)));
            }),
            ("the rename moves it, then fails", |quarantine, _| {
                quarantine.fail_next_rename_after_moving();
            }),
        ];
        let (start, end) = refused("|")
            .split_once('|')
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .unwrap();
        let mut wrong = Vec::new();
        for (way, fail) in ways {
            for (kind, content) in [
                ("only invalid", INVALID_LOAD),
                ("would publish", MIXED_LOAD),
            ] {
                let row = format!("{way}, {kind}");
                let run = FailedCommit::run(content, fail);
                match &run.result {
                    Err(error @ StoreError::LoadQuarantineNotRecorded(_)) => {
                        let told = error.to_string();
                        if !(told.starts_with(&start) && told.ends_with(&end)) {
                            wrong.push(format!("{row}: told {told}"));
                        }
                    }
                    other => wrong.push(format!("{row}: answered {other:?}")),
                }
                if holds_the_valid_statement(&run.store) {
                    wrong.push(format!("{row}: published"));
                }
                let before = (run.before.clone(), run.open);
                let at_end = (run.listed(), run.store.quarantine().open_count());
                let reopened = run.reopened();
                for (when, (listed, open)) in [("at once", at_end), ("after a restart", reopened)] {
                    if listed != before.0 || open != before.1 {
                        wrong.push(format!(
                            "{row}, {when}: {} listed, {open} open",
                            listed.len()
                        ));
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (docs/design/quarantine.md, section 3): "if that rename reports an error and the
    /// file isn't under that name, it stays waiting and is listed from the next start on". A
    /// load that published, whose rename of its file into the listed name fails without
    /// moving it: after a restart, its left-out statement is listed.
    #[test]
    fn a_published_loads_left_out_statements_stay_listed_when_their_rename_fails() {
        let run = FailedCommit::run(MIXED_LOAD, |quarantine, _| {
            quarantine.fail_next_naming();
        });
        assert!(
            holds_the_valid_statement(&run.store),
            "the set-up: the load published: {:?}",
            run.result
        );
        let before = run.before.clone();
        let (listed, _) = run.reopened();
        let new = listed.iter().filter(|item| !before.contains(item)).count();
        assert_eq!(
            new, 1,
            "the published load's left-out statement after a restart: {listed:#?}"
        );
    }

    /// Whether `store` holds the valid statement of [`MIXED_LOAD`].
    fn holds_the_valid_statement(store: &crate::StoreService) -> bool {
        let answer = store
            .execute_query_str("ASK { <urn:a> <urn:p> \"valid\" }")
            .unwrap();
        String::from_utf8_lossy(&answer.payload).contains("true")
    }

    const CRASH_CHILD: &str = "NRESE_PUBLISHED_LIST_CRASH_CHILD";

    /// In the child of [`crash_before_the_list`]: loads its file into its store and stops,
    /// unwinding nothing, as by a crash, once the load has published (or, changing nothing,
    /// is done) and before its records are committed. Whether this is that child.
    fn crash_child() -> bool {
        let Ok(spec) = std::env::var(CRASH_CHILD) else {
            return false;
        };
        let (store_dir, file) = spec.split_once('\t').unwrap();
        crate::service::hooks::BEFORE_QUARANTINE_COMMIT
            .set(Some(Box::new(|| std::process::exit(STOPPED))));
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(store_dir)).unwrap();
        // Where the point isn't reached, the load completes and the child passes.
        let _ = store.bulk_load(&crate::BulkLoadRequest {
            files: vec![PathBuf::from(file)],
            replace: false,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: None,
        });
        true
    }

    /// Runs the test `name` (this module's) again as a child process that loads `content`
    /// into the store in `store_dir` and stops as [`crash_child`] says.
    fn crash_before_the_list(name: &str, store_dir: &Path, content: &str) {
        let file = store_dir.with_extension("nt");
        fs::write(&file, content).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("quarantine::tests::{name}"),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(
                CRASH_CHILD,
                format!("{}\t{}", store_dir.display(), file.display()),
            )
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(STOPPED),
            "the set-up: the child stops between the publication and the records: {status}"
        );
    }

    /// Spec (docs/design/quarantine.md, sections 1 and 3): a load keeps the statements it
    /// couldn't read for review; what a published load left out is part of its outcome. The
    /// child process runs a load of one valid and one invalid statement and stops, as by a
    /// crash, once the load has published and before its records are committed. After the
    /// restart the valid statement is in the store, and the invalid one must be listed.
    #[test]
    fn a_published_loads_left_out_statements_survive_a_crash_before_their_list() {
        if crash_child() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        crash_before_the_list(
            "a_published_loads_left_out_statements_survive_a_crash_before_their_list",
            &store_dir,
            MIXED_LOAD,
        );
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        assert!(
            holds_the_valid_statement(&store),
            "the set-up: the load published"
        );
        let listed = store
            .quarantine()
            .list(&QuarantineFilter::default())
            .unwrap();
        assert_eq!(
            listed.len(),
            1,
            "the published load's left-out statement after the restart: {listed:#?}"
        );
    }

    /// Spec (docs/design/quarantine.md, sections 1 and 3: a load "changing nothing" waits for
    /// its revision too): a load that changes nothing still keeps what it couldn't read. Its
    /// valid statement is in the store already; it stops, as by a crash, once it is done and
    /// before its records are committed. After the restart its invalid statement is listed.
    #[test]
    fn a_load_that_changes_nothing_keeps_its_left_out_statements_after_a_crash() {
        if crash_child() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let valid = dir.path().join("valid.nt");
        fs::write(&valid, "<urn:a> <urn:p> \"valid\" .\n").unwrap();
        let revision = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store
                .bulk_load(&crate::BulkLoadRequest {
                    files: vec![valid],
                    replace: false,
                    graph: crate::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .unwrap()
                .revision
        };
        crash_before_the_list(
            "a_load_that_changes_nothing_keeps_its_left_out_statements_after_a_crash",
            &store_dir,
            MIXED_LOAD,
        );
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        assert_eq!(
            store.current_revision(),
            revision,
            "the set-up: the load changed nothing"
        );
        let listed = store
            .quarantine()
            .list(&QuarantineFilter::default())
            .unwrap();
        assert_eq!(
            listed.len(),
            1,
            "the unchanged load's left-out statement after the restart: {listed:#?}"
        );
    }

    /// Spec (`crate::restore_image`: the target "must hold no store"; docs/design/quarantine.md,
    /// section 3: "a restored store starts with the quarantine its directory has"). A store
    /// stopped, as by a crash, before a load's records are committed, whether the load
    /// published or, into a new store, changed nothing: a restore into its directory is
    /// refused, and the next open lists the load's left-out statement.
    #[test]
    fn a_restore_into_a_store_whose_load_left_its_list_waiting_is_refused() {
        if crash_child() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        let other = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path().join("other")));
        other.unwrap().backup_image(&backup).unwrap();
        let mut wrong = Vec::new();
        for (row, content) in [("published", MIXED_LOAD), ("changed nothing", INVALID_LOAD)] {
            let store_dir = dir.path().join(row.replace(' ', "-"));
            crash_before_the_list(
                "a_restore_into_a_store_whose_load_left_its_list_waiting_is_refused",
                &store_dir,
                content,
            );
            let restored = crate::restore_image(&backup, &store_dir);
            if restored.is_ok() {
                wrong.push(format!(
                    "{row}: the restore into the store's directory was done"
                ));
            }
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            let listed = store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap();
            if listed.len() != 1 {
                wrong.push(format!("{row}: {} statements listed, not 1", listed.len()));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (docs/design/quarantine.md, section 3): a load's file waits, under the revision the
    /// load will have, until it is decided; the next open decides before anything commits. It
    /// keeps the file where the store holds that revision, under the name every version lists
    /// (`load-<id>.jsonl`), and drops it where the store doesn't, or where it is empty (a
    /// refused load's, withdrawn). Decided once: nothing is left waiting after the open.
    #[test]
    fn the_next_open_keeps_a_waiting_list_only_where_the_store_holds_its_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let [id, _] = quarantined(&store_dir, dir.path());
        let load = statement_load(&id).to_owned();
        let quarantine = store_dir.join(DIR);
        let listed_file = quarantine.join(format!("load-{load}.jsonl"));
        let records = fs::read_to_string(&listed_file).unwrap();
        fs::remove_file(&listed_file).unwrap();
        let revision = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store.current_revision()
        };
        let waiting =
            |load: &str, revision: u64| quarantine.join(format!("load-{load}.{revision}.waiting"));
        fs::write(waiting(&load, revision), &records).unwrap();
        fs::write(waiting("1-1", revision + 1), &records).unwrap();
        fs::write(waiting("1-2", revision), "").unwrap();

        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let listed = store
            .quarantine()
            .list(&QuarantineFilter::default())
            .unwrap();
        assert_eq!(
            listed.len(),
            2,
            "the waiting load's two statements, and no other: {listed:#?}"
        );
        assert_eq!(store.quarantine().open_count(), 2);
        let mut left: Vec<_> = fs::read_dir(&quarantine)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("load-"))
            .collect();
        left.sort();
        assert_eq!(left, [format!("load-{load}.jsonl")], "decided once");
    }

    /// A store in `dir` whose one load's file, of two records, waits instead of being listed:
    /// the store's directory, a writer of its file waiting for a revision, and the store's
    /// revision.
    fn a_store_whose_load_waits(dir: &Path) -> (PathBuf, impl Fn(u64), u64) {
        let store_dir = dir.join("store");
        let [id, _] = quarantined(&store_dir, dir);
        let load = statement_load(&id).to_owned();
        let quarantine = store_dir.join(DIR);
        let listed_file = quarantine.join(format!("load-{load}.jsonl"));
        let records = fs::read_to_string(&listed_file).unwrap();
        fs::remove_file(&listed_file).unwrap();
        let revision = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store.current_revision()
        };
        let wait = move |revision: u64| {
            let waiting = quarantine.join(format!("load-{load}.{revision}.waiting"));
            fs::write(waiting, &records).unwrap();
        };
        (store_dir, wait, revision)
    }

    /// The one waiting file in the quarantine directory `quarantine`, and its load.
    fn the_waiting_file(quarantine: &Path) -> (PathBuf, String) {
        let waiting: Vec<_> = fs::read_dir(quarantine)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter_map(|path| {
                let load = waiting_for(&path)?.0.to_owned();
                Some((path, load))
            })
            .collect();
        let [one] = &waiting[..] else {
            panic!("{waiting:#?}");
        };
        one.clone()
    }

    /// Spec (docs/design/quarantine.md, section 3): "A rename or removal that fails there
    /// fails the start; the next one decides." For a file kept, whose rename fails (a
    /// directory has its listed name), and one dropped, whose removal fails (a directory has
    /// its name): the open fails; once the directory is gone, the next one lists what it
    /// decides.
    #[test]
    fn an_open_whose_decision_fails_fails_and_the_next_decides() {
        let mut wrong = Vec::new();
        for (row, later, listed) in [("kept", 0, 2), ("dropped", 1, 0)] {
            let dir = tempfile::tempdir().unwrap();
            let (store_dir, wait, revision) = a_store_whose_load_waits(dir.path());
            wait(revision + later);
            let (waiting, load) = the_waiting_file(&store_dir.join(DIR));
            let in_the_way = match later {
                0 => store_dir.join(DIR).join(format!("load-{load}.jsonl")),
                _ => {
                    fs::remove_file(&waiting).unwrap();
                    waiting.clone()
                }
            };
            fs::create_dir(&in_the_way).unwrap();
            fs::write(in_the_way.join("inside"), "x").unwrap();
            let open = || crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir));
            if open().is_ok() {
                wrong.push(format!("{row}: the open whose decision failed opened"));
            }
            fs::remove_dir_all(&in_the_way).unwrap();
            if later > 0 {
                wait(revision + later);
            }
            let found = open()
                .unwrap()
                .quarantine()
                .list(&Default::default())
                .unwrap();
            if found.len() != listed {
                wrong.push(format!(
                    "{row}: {} listed after the next open, not {listed}",
                    found.len()
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (docs/design/quarantine.md, section 3: "then the directory is synced, whether
    /// anything waited or not, so that a decision whose sync failed is made durable by the next
    /// start"). A quarantine without a resolutions log: the open that decides fails with its
    /// directory's sync; the next one, nothing waiting any more, fails as well while the sync
    /// fails, and opens once it works.
    #[test]
    fn every_open_syncs_the_quarantine_also_where_nothing_waits() {
        use nrese_engine::fault_points::fail_dir_sync_of;
        let dir = tempfile::tempdir().unwrap();
        let (store_dir, wait, revision) = a_store_whose_load_waits(dir.path());
        wait(revision);
        let quarantine = store_dir.join(DIR);
        assert!(
            !quarantine.join(RESOLUTIONS).exists(),
            "the set-up: no resolutions log"
        );
        let open = || crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir));
        fail_dir_sync_of(Some((&quarantine, io::ErrorKind::Other)));
        let rows = ["the open that decides", "the next open"].map(|row| (row, open().is_ok()));
        fail_dir_sync_of(None);
        let mut wrong: Vec<_> = rows
            .iter()
            .filter(|(_, opened)| *opened)
            .map(|(row, _)| format!("{row}: opened with its directory's sync failing"))
            .collect();
        match open() {
            Ok(store) if store.quarantine().list(&Default::default()).unwrap().len() == 2 => {}
            Ok(_) => wrong.push("once the sync works: not the two statements".to_owned()),
            Err(error) => wrong.push(format!("once the sync works: {error}")),
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Whether the quarantine directory `quarantine` has a waiting file with records in it.
    fn a_file_waits(quarantine: &Path) -> bool {
        let entries = fs::read_dir(quarantine).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).any(|path| {
            waiting_for(&path).is_some() && fs::metadata(&path).is_ok_and(|m| m.len() > 0)
        })
    }

    /// Spec (docs/design/quarantine.md, section 3): "A refused load takes its waiting file away
    /// at once: the next commit takes the revision it waited for." Withdrawn before anything
    /// else of the load goes on: where its records can't be made durable, before a second load
    /// that waits for the writer's place gets it; where its publication is refused, before the
    /// load releases its memory.
    #[test]
    fn a_refused_loads_list_is_withdrawn_before_anything_else_goes_on() {
        let request = |file: &Path| crate::BulkLoadRequest {
            files: vec![file.to_owned()],
            replace: false,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let (mixed, valid) = (dir.path().join("mixed.nt"), dir.path().join("valid.nt"));
        fs::write(&mixed, MIXED_LOAD).unwrap();
        fs::write(&valid, "<urn:b> <urn:p> \"second\" .\n").unwrap();
        let mut wrong = Vec::new();

        // Its records can't be made durable; a second load waits for the writer's place.
        let store_dir = dir.path().join("staged");
        let quarantine = store_dir.join(DIR);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let seen = std::thread::scope(|scope| {
            let (first, valid, quarantine) = (&store, &valid, quarantine.clone());
            let second = scope.spawn(move || {
                gone.recv_timeout(std::time::Duration::from_secs(60)).ok()?;
                let (tell, told) = std::sync::mpsc::channel();
                crate::service::hooks::BEFORE_LOAD_READS.set(Some(Box::new(move || {
                    let _ = tell.send(a_file_waits(&quarantine));
                })));
                first.bulk_load(&request(valid)).unwrap();
                told.recv().ok()
            });
            crate::service::hooks::AFTER_INVALIDATION.set(Some(Box::new(move || {
                let _ = go.send(());
                // Time for the second load to wait for the writer's place.
                std::thread::sleep(std::time::Duration::from_millis(300));
            })));
            store.quarantine().fail_next_placement_sync();
            let refused = store.bulk_load(&request(&mixed));
            assert!(
                refused.is_err(),
                "the set-up: the first load is refused: {refused:?}"
            );
            second.join().unwrap()
        });
        match seen {
            Some(false) => {}
            Some(true) => wrong.push("a list waits when the second load gets the writer's place"),
            None => wrong.push("the set-up: the second load never started"),
        }

        // Its publication is refused.
        let store_dir = dir.path().join("refused");
        let quarantine = store_dir.join(DIR);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        crate::service::hooks::REFUSE_PUBLICATION.set(true);
        crate::service::hooks::BEFORE_MEMORY_RELEASE.set(Some(Box::new(move || {
            let _ = tell.send(a_file_waits(&quarantine));
        })));
        let refused = store.bulk_load(&request(&mixed));
        assert!(
            refused.is_err(),
            "the set-up: the load is refused: {refused:?}"
        );
        match told.try_recv() {
            Ok(false) => {}
            Ok(true) => wrong.push("a list waits when the refused load releases its memory"),
            Err(_) => wrong.push("the set-up: the load never reached its memory's release"),
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (docs/design/quarantine.md, section 3): a load's file whose rename into its listed
    /// name moved it and reported an error is under that name: listed and counted as any, at
    /// once and after a restart, and a resolution of its statement lowers the count and stays
    /// with it.
    #[test]
    fn a_file_whose_last_rename_moved_it_and_failed_is_listed_and_counted() {
        let run = FailedCommit::run(MIXED_LOAD, |quarantine, _| {
            quarantine.fail_next_naming_after_moving();
        });
        let report = run.result.as_ref().expect("the load");
        let load = report.load.clone().expect("its load");
        let (before, open) = (run.before.len(), run.open);
        let of_the_load = QuarantineFilter {
            load: Some(load),
            state: EntryState::All,
            ..QuarantineFilter::default()
        };
        let new = run.store.quarantine().list(&of_the_load).unwrap();
        assert_eq!(
            (run.listed().len(), run.store.quarantine().open_count()),
            (before + 1, open + 1),
            "at once: {new:#?}"
        );
        run.store
            .quarantine()
            .discard(&[new[0].statement.id.clone()], None)
            .unwrap();
        assert_eq!(
            run.store.quarantine().open_count(),
            open,
            "after the discard"
        );
        // All of its statements, resolved or not: one lost, or kept without its resolution,
        // shows here.
        drop(run.store);
        let store_dir = run.dir.path().join("store");
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let kept = store.quarantine().list(&of_the_load).unwrap();
        let discarded = |item: &QuarantineItem| {
            matches!(
                &item.resolution,
                Some(Resolution {
                    outcome: Outcome::Discarded,
                    ..
                })
            )
        };
        assert!(
            kept.len() == 1 && discarded(&kept[0]),
            "after a restart, the load's statement, discarded: {kept:#?}"
        );
        assert_eq!(store.quarantine().open_count(), open, "after a restart");
    }

    /// Spec (docs/design/quarantine.md, section 3: the start decides "before anything
    /// commits"): a store whose open loads an ontology, a commit that takes the next revision,
    /// keeps no file waiting for that revision: its load never was.
    #[test]
    fn a_waiting_list_stays_away_where_the_open_commits_an_ontology_first() {
        let dir = tempfile::tempdir().unwrap();
        let (store_dir, wait, revision) = a_store_whose_load_waits(dir.path());
        wait(revision + 1);
        let ontology = dir.path().join("ontology.nt");
        fs::write(&ontology, "<urn:o> <urn:p> <urn:q> .\n").unwrap();
        let config = crate::StoreConfig::on_disk(&store_dir).with_ontology(&ontology);
        let store = crate::StoreService::new(config).unwrap();
        assert_eq!(
            store.current_revision(),
            revision + 1,
            "the set-up: the open's ontology takes the revision"
        );
        let listed = store.quarantine().list(&Default::default()).unwrap();
        assert!(listed.is_empty(), "{listed:#?}");
    }

    /// Spec (docs/design/quarantine.md, section 3): a load whose file can't be made durable
    /// before it publishes is refused and publishes nothing, and its file is taken away: the
    /// next commit takes the revision the refused load would have had, and after a restart
    /// nothing of the refused load is listed, also where removing its file fails.
    #[test]
    fn a_refused_loads_list_stays_away_when_the_next_load_takes_its_revision() {
        type Fail = fn(&Quarantine);
        let rows: [(&str, Fail); 2] = [
            ("withdrawn", |quarantine| {
                quarantine.fail_next_placement_sync()
            }),
            ("its removal failed", |quarantine| {
                quarantine.fail_next_placement_sync();
                quarantine.fail_next_record_removal();
            }),
        ];
        for (row, fail) in rows {
            let dir = tempfile::tempdir().unwrap();
            let store_dir = dir.path().join("store");
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            let revision = store.current_revision();
            let load = |content: &str| {
                let file = dir.path().join("load.nt");
                fs::write(&file, content).unwrap();
                store.bulk_load(&crate::BulkLoadRequest {
                    files: vec![file],
                    replace: false,
                    graph: crate::GraphTarget::DefaultGraph,
                    invalid: None,
                })
            };
            fail(store.quarantine());
            let refused = load(MIXED_LOAD);
            assert!(
                refused.is_err() && store.current_revision() == revision,
                "{row}: the set-up: the load is refused and published nothing: {refused:?}"
            );
            let next = load("<urn:b> <urn:p> \"next\" .\n_:c <urn:p> \"next\" extra .\n").unwrap();
            assert_eq!(
                next.revision,
                revision + 1,
                "{row}: the set-up: the next load takes the refused one's revision"
            );
            drop(store);
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            let listed = store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap();
            let loads: Vec<_> = listed
                .iter()
                .map(|item| Some(&item.statement.load))
                .collect();
            assert_eq!(
                loads,
                [next.load.as_ref()],
                "{row}: only the next load's statement after a restart: {listed:#?}"
            );
        }
    }

    /// The log a start reads is the one a power loss keeps: a start that
    /// rewrote the log without a readmission past the store's revision renamed it into place,
    /// and the quarantine directory's sync then failed (`fault_points`). The next start, that
    /// sync still failing, must refuse too: its log is in place but not known durable, and a
    /// power loss could bring back the readmission once a later commit takes its revision.
    /// Once the sync works the store opens, the readmission open. Before the fix the next
    /// start found nothing to rewrite and opened without settling the rename.
    #[test]
    fn a_start_settles_the_log_an_earlier_start_rewrote() {
        use nrese_engine::fault_points::fail_dir_sync_of;
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let [readmitted, _] = quarantined(&store_dir, dir.path());
        let revision = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store.engine().snapshot().revision()
        };
        let quarantine = store_dir.join(DIR);
        fs::write(
            quarantine.join(RESOLUTIONS),
            line(&Resolution {
                id: readmitted.clone(),
                outcome: Outcome::Readmitted {
                    revision: revision + 3,
                },
                at: 0,
                repairs: Vec::new(),
                text: None,
                note: None,
            }),
        )
        .unwrap();
        let open = || crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir));
        let mut wrong = Vec::new();
        fail_dir_sync_of(Some((&quarantine, io::ErrorKind::Other)));
        let rows = ["the start that rewrites", "the next start"].map(|row| (row, open().is_ok()));
        fail_dir_sync_of(None);
        for (row, opened) in rows {
            eprintln!("row {row}: opened {opened}");
            if opened {
                wrong.push(format!("{row}: opened with its log's name not durable"));
            }
        }
        match open() {
            Ok(store)
                if store
                    .quarantine()
                    .get(&readmitted)
                    .unwrap()
                    .unwrap()
                    .resolution
                    .is_none() => {}
            Ok(_) => wrong.push("once the sync works: the readmission is resolved".to_owned()),
            Err(error) => wrong.push(format!("once the sync works: {error}")),
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// No resolution joins bytes a failed append left: a readmission's
    /// append writes half its record and fails, and taking it back fails too. A discard after
    /// it is either refused or, if acknowledged, kept after a restart; the readmission is
    /// open with no copy. Before the fix the discard was appended after the torn bytes,
    /// acknowledged, and skipped with them as one unreadable record at the next start.
    #[test]
    fn no_resolution_joins_an_append_that_couldnt_be_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let [readmitted, discarded] = quarantined(&store_dir, dir.path());
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        TORN_RESOLUTION_APPEND.set(true);
        FAIL_TAKE_BACK.set(true);
        let readmission = readmit_fresh(&store, &readmitted);
        TORN_RESOLUTION_APPEND.set(false);
        FAIL_TAKE_BACK.set(false);
        let discard = store
            .quarantine()
            .discard(std::slice::from_ref(&discarded), None);
        eprintln!(
            "readmission ok {}, discard {discard:?}",
            readmission.is_ok()
        );
        drop(store);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let mut wrong = Vec::new();
        if readmission.is_ok() {
            wrong.push("the readmission was acknowledged".to_owned());
        }
        let resolution = |id: &str| store.quarantine().get(id).unwrap().unwrap().resolution;
        if discard.is_ok() && resolution(&discarded).is_none() {
            wrong.push("the acknowledged discard was lost at the restart".to_owned());
        }
        if resolution(&readmitted).is_some() || copies(&store) != 0 {
            wrong.push(format!(
                "the readmission: resolved {}, {} copies",
                resolution(&readmitted).is_some(),
                copies(&store)
            ));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An ordinary resolution's torn append leaves nothing a later one joins: a
    /// discard's append writes half its record and fails (the fault then gone). A readmission
    /// with fresh blank nodes after it is acknowledged; after a restart it must still be
    /// resolved, its statement in the data once, and a second readmission refused. Before the
    /// fix the readmission's record was appended after the torn bytes, the two read as one
    /// unreadable record at the start, the statement was open again, and readmitting it made a
    /// second copy.
    #[test]
    fn a_torn_discard_leaves_nothing_a_readmission_joins() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let [readmitted, discarded] = quarantined(&store_dir, dir.path());
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        TORN_RESOLUTION_APPEND.set(true);
        let discard = store
            .quarantine()
            .discard(std::slice::from_ref(&discarded), None);
        TORN_RESOLUTION_APPEND.set(false);
        let readmission = readmit_fresh(&store, &readmitted);
        eprintln!(
            "discard {discard:?}, readmission ok {}",
            readmission.is_ok()
        );
        drop(store);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let mut wrong = Vec::new();
        if discard.is_ok() {
            wrong.push("the torn discard was acknowledged".to_owned());
        }
        let resolved = store
            .quarantine()
            .get(&readmitted)
            .unwrap()
            .unwrap()
            .resolution
            .is_some();
        if readmission.is_ok() && !resolved {
            wrong.push("the acknowledged readmission is open after the restart".to_owned());
        }
        if readmission.is_ok() && readmit_fresh(&store, &readmitted).is_ok() {
            wrong.push("readmitted a second time".to_owned());
        }
        let copies = copies(&store);
        eprintln!("after the restart: resolved {resolved}, {copies} copies");
        if copies != u64::from(readmission.is_ok()) {
            wrong.push(format!("{copies} copies of the statement"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A complete last resolution followed only by zero bytes is kept: a
    /// crash after the newline repair's write but before its sync can leave `{record}\0` where a
    /// filesystem extended the file before writing it. The record is an acknowledged
    /// readmission whose data is in; after a start it is still resolved, and a re-admission is
    /// refused. Before the fix the tail was taken for torn and cut: the statement reopened open
    /// with its data in.
    #[test]
    fn a_complete_resolution_before_zero_bytes_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let [id, _] = quarantined(&store_dir, dir.path());
        {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            readmit_fresh(&store, &id).unwrap();
        }
        let log = store_dir.join(DIR).join(RESOLUTIONS);
        let mut bytes = fs::read(&log).unwrap();
        assert_eq!(bytes.pop(), Some(b'\n'));
        bytes.push(0);
        fs::write(&log, bytes).unwrap();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let mut wrong = Vec::new();
        let resolution = store.quarantine().get(&id).unwrap().unwrap().resolution;
        eprintln!("after a start: {resolution:?}, {} copies", copies(&store));
        if resolution.is_none() {
            wrong.push("the acknowledged readmission was cut as a torn tail".to_owned());
        }
        if readmit_fresh(&store, &id).is_ok() {
            wrong.push("re-admitted a second time".to_owned());
        }
        if copies(&store) != 1 {
            wrong.push(format!("{} copies of the statement, not 1", copies(&store)));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A discard is acknowledged only once its log's name is durable.
    /// The first discard makes the resolutions log, appends and syncs it, and the sync
    /// of the quarantine directory, which must name the log, fails: refused. Tried again with
    /// that sync still failing, the log now there: refused too. Before the fix the log was taken
    /// for durably named and the discard acknowledged. Once the sync works: acknowledged, and
    /// kept across a reopen. Guard: a second discard into the durable log.
    #[test]
    fn a_discard_is_acknowledged_only_once_its_log_is_durably_named() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let file = dir.path().join("bad.nt");
        fs::write(
            &file,
            "<http://example.com/a> <http://example.com/p> .\n\
             <http://example.com/b> \"no predicate\" .\n",
        )
        .unwrap();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![file],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let ids: Vec<String> = store
            .quarantine()
            .list(&QuarantineFilter::default())
            .unwrap()
            .into_iter()
            .map(|item| item.statement.id)
            .collect();
        assert_eq!(ids.len(), 2);
        let mut wrong = Vec::new();
        FAIL_LOG_DIR_SYNC.set(true);
        for row in ["the first discard", "tried again"] {
            let discarded = store.quarantine().discard(&ids[..1], None);
            eprintln!(
                "row {row}: {}",
                if discarded.is_err() { "ok" } else { "FAILED" }
            );
            if discarded.is_ok() {
                wrong.push(format!(
                    "{row}: acknowledged with its log's name not durable"
                ));
            }
        }
        FAIL_LOG_DIR_SYNC.set(false);
        let discarded = store.quarantine().discard(&ids[..1], None);
        if !matches!(discarded, Ok(1)) {
            wrong.push(format!("once the sync works: {discarded:?}"));
        }
        let guard = store.quarantine().discard(&ids[1..], None);
        if !matches!(guard, Ok(1)) {
            wrong.push(format!("guard, the durable log: {guard:?}"));
        }
        drop(store);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        if store.quarantine().open_count() != 0 {
            wrong.push(format!(
                "after a reopen {} are open, not 0",
                store.quarantine().open_count()
            ));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An on-disk store in `dir` whose quarantine holds two statements, and their ids.
    fn two_open(dir: &Path) -> (crate::StoreService, Vec<String>) {
        let store_dir = dir.join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let ids = quarantined(&store_dir, dir).to_vec();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        (store, ids)
    }

    /// A discard whose record may or may not be in the log (its append failed, and taking it
    /// back failed too) is told as unknown until the store opens again, not as an I/O error,
    /// which would read as nothing recorded.
    #[test]
    fn a_discard_that_may_be_recorded_is_told_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (store, ids) = two_open(dir.path());
        FAIL_LOG_DIR_SYNC.set(true);
        FAIL_TAKE_BACK.set(true);
        let told = store.quarantine().discard(&ids[..1], None);
        FAIL_TAKE_BACK.set(false);
        FAIL_LOG_DIR_SYNC.set(false);
        let told = told.unwrap_err().to_string();
        assert!(
            told.contains("unknown until the store is opened again"),
            "{told}"
        );
    }

    /// A discard of several statements is recorded for all of them or for none, wherever a
    /// sync of its log's directory fails.
    #[test]
    fn a_discard_that_fails_discards_none_of_its_statements() {
        use nrese_engine::fault_points::fail_dir_sync_after;
        let mut failed = 0;
        for passes in 0..12 {
            let dir = tempfile::tempdir().unwrap();
            let (store, ids) = two_open(dir.path());
            let log_dir = dir.path().join("store").join(DIR);
            fail_dir_sync_after(Some((&log_dir, passes)));
            let discarded = store.quarantine().discard(&ids, None);
            fail_dir_sync_after(None);
            let left = if discarded.is_ok() { 0 } else { 2 };
            failed += usize::from(discarded.is_err());
            assert_eq!(
                store.quarantine().open_count(),
                left,
                "{passes}: {discarded:?}"
            );
            drop(store);
            let store_dir = dir.path().join("store");
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            assert_eq!(store.quarantine().open_count(), left, "{passes}, reopened");
        }
        assert!(
            failed > 0,
            "the setup: no sync of the log's directory failed"
        );
    }

    /// A resolution appended through a log that is a link to a file elsewhere is acknowledged
    /// only once the names its target's resolution reads are durable.
    /// The first discard makes the log; the store closed, the log moved to
    /// `data/new-parent/` and linked back, the store reopened. With the sync of `data/new-parent`
    /// (a target ancestor) failing with a non-permission error, a discard is refused. Once the
    /// sync works it is acknowledged, and after a reopen nothing is open. Windows runs it on a
    /// file symlink where the host may make one, else "not run". Before the fix the discard was
    /// acknowledged with `data/new-parent` never synced: a power loss could leave the link
    /// dangling, and the acknowledged resolutions with it.
    #[test]
    fn a_discard_through_a_linked_log_waits_for_its_targets_names() {
        use nrese_engine::fault_points::fail_dir_sync_of;
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let file = dir.path().join("bad.nt");
        fs::write(
            &file,
            "<http://example.com/a> <http://example.com/p> .\n\
             <http://example.com/b> \"no predicate\" .\n",
        )
        .unwrap();
        let ids: Vec<String> = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store
                .bulk_load(&crate::BulkLoadRequest {
                    files: vec![file],
                    replace: false,
                    graph: crate::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .unwrap();
            let ids: Vec<String> = store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap()
                .into_iter()
                .map(|item| item.statement.id)
                .collect();
            assert_eq!(ids.len(), 2);
            assert!(matches!(store.quarantine().discard(&ids[..1], None), Ok(1)));
            ids
        };
        let log = store_dir.join(DIR).join(RESOLUTIONS);
        let parent = dir.path().join("data").join("new-parent");
        fs::create_dir_all(&parent).unwrap();
        fs::rename(&log, parent.join(RESOLUTIONS)).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(parent.join(RESOLUTIONS), &log).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(parent.join(RESOLUTIONS), &log) {
            Ok(()) => {}
            // ERROR_PRIVILEGE_NOT_HELD
            Err(error) if error.raw_os_error() == Some(1314) => {
                eprintln!("not run (no privilege to make a file symlink on this host)");
                return;
            }
            Err(error) => panic!("symlink {}: {error}", log.display()),
        }
        let mut wrong = Vec::new();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        fail_dir_sync_of(Some((&parent, std::io::ErrorKind::Other)));
        let discarded = store.quarantine().discard(&ids[1..], None);
        fail_dir_sync_of(None);
        if discarded.is_ok() {
            wrong.push("acknowledged though a target ancestor's sync failed".to_owned());
        }
        let discarded = store.quarantine().discard(&ids[1..], None);
        if !matches!(discarded, Ok(1)) {
            wrong.push(format!("once the sync works: {discarded:?}"));
        }
        drop(store);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        if store.quarantine().open_count() != 0 {
            wrong.push(format!(
                "after a reopen {} are open, not 0",
                store.quarantine().open_count()
            ));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The first resolution through a log that is a link to a file not made yet:
    /// the append makes the target, as it did before naming linked logs, and the
    /// resolution is acknowledged and kept after a reopen. Windows runs it on a file symlink
    /// where the host may make one, else "not run". Before the fix the naming ahead of the
    /// append found no target and refused every resolution.
    #[test]
    fn a_first_discard_through_a_log_link_makes_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let file = dir.path().join("bad.nt");
        fs::write(
            &file,
            "<http://example.com/a> <http://example.com/p> .\n\
             <http://example.com/b> \"no predicate\" .\n",
        )
        .unwrap();
        let ids: Vec<String> = {
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
            store
                .bulk_load(&crate::BulkLoadRequest {
                    files: vec![file],
                    replace: false,
                    graph: crate::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .unwrap();
            store
                .quarantine()
                .list(&QuarantineFilter::default())
                .unwrap()
                .into_iter()
                .map(|item| item.statement.id)
                .collect()
        };
        assert_eq!(ids.len(), 2);
        let log = store_dir.join(DIR).join(RESOLUTIONS);
        assert!(!log.exists(), "no resolution yet, no log");
        let parent = dir.path().join("data").join("new-parent");
        fs::create_dir_all(&parent).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(parent.join(RESOLUTIONS), &log).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(parent.join(RESOLUTIONS), &log) {
            Ok(()) => {}
            // ERROR_PRIVILEGE_NOT_HELD
            Err(error) if error.raw_os_error() == Some(1314) => {
                eprintln!("not run (no privilege to make a file symlink on this host)");
                return;
            }
            Err(error) => panic!("symlink {}: {error}", log.display()),
        }
        let mut wrong = Vec::new();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        let discarded = store.quarantine().discard(&ids[..1], None);
        if !matches!(discarded, Ok(1)) {
            wrong.push(format!("the first discard: {discarded:?}"));
        }
        drop(store);
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(&store_dir)).unwrap();
        if store.quarantine().open_count() != 1 {
            wrong.push(format!(
                "after a reopen {} are open, not 1",
                store.quarantine().open_count()
            ));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn repairs_encode_inside_iris_only() {
        let repaired = percent_encode_iris(
            "<http://e.com/x?g=%&a=%41 b> <http://e.com/p> \"100% <not an iri>\" . # 50% <c>\n",
        );
        assert_eq!(
            repaired,
            "<http://e.com/x?g=%25&a=%41%20b> <http://e.com/p> \"100% <not an iri>\" . # 50% <c>\n"
        );
        // Triple terms, long strings with quotes, escapes.
        let repaired =
            percent_encode_iris("<< <a%> <p> <o> >> <q> \"\"\"a \"b\" <%>\"\"\" , 'it\\'s <%>' .");
        assert_eq!(
            repaired,
            "<< <a%25> <p> <o> >> <q> \"\"\"a \"b\" <%>\"\"\" , 'it\\'s <%>' ."
        );
    }

    #[test]
    fn settings_and_repairs_read_their_names() {
        for mode in [InvalidStatements::Quarantine, InvalidStatements::Strict] {
            assert_eq!(InvalidStatements::from_name(mode.name()), Some(mode));
        }
        assert_eq!(InvalidStatements::default(), InvalidStatements::Quarantine);
        let repair = Repair::PercentEncodeIris;
        assert_eq!(Repair::from_name(repair.name()), Some(repair));
        assert_eq!(
            serde_json::to_string(&repair).unwrap(),
            format!("\"{}\"", repair.name())
        );
    }
}
