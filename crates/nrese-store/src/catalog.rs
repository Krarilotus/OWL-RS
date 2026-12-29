//! The repository catalogue: several datasets in one server, as RDF4J and GraphDB serve
//! repositories. The configured store is the default repository ([`DEFAULT_REPOSITORY`]);
//! others are created and removed through the engine API or a protocol, each a store of
//! its own with the default's settings: on disk under `repositories/<id>/` of the data
//! directory (opened again at start), or in memory when the server is. A repository's
//! title, reasoning and rules are its [`RepositorySettings`] (the server's reasoning when
//! they name none, with the repository's rules in place of the server's if it has any), kept
//! in `repository.json` in its directory.
//!
//! A repository's lifecycle is serialised: creation and removal reserve its id, and a
//! change or removal holds the repository's lifecycle lock throughout. A change prepares
//! (checks, compiles, recomputes the inferences) with the old write path retired, writes
//! the settings whole (`crate::metadata`), then publishes; on failure the old reasoning
//! is published again, so the settings on disk are the acknowledged ones, except after a
//! write renamed in place but not made durable: the repository is then unavailable until a
//! restart. A removal
//! writes its mark beside the repositories before reclaiming the files (`crate::removal`):
//! a repository whose files can't be removed yet is never opened again. A repository whose stored settings or files can't be read is
//! listed as unavailable with the reason ([`Catalog::unavailable`]), not left out.
//!
//! The catalogue is the store's (ADR-0007): the server, the command line and embedders
//! use the same one; protocols only translate their requests and errors.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::removal::{self, Decision, Mark, TRASH};

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, RuleFormat, UserRules};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::{
    MutationPipeline, RecordPublication, StoreConfig, StoreError, StoreMode, StoreService,
};

/// Why the catalogue refused or failed a change.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    /// The request is wrong: an id that can't name a repository, settings that don't
    /// compile.
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    /// A creation of an id that an open repository has, exactly; any other refusal of an id
    /// taken is a [`Self::Conflict`].
    #[error("{0}")]
    Exists(String),
    /// The store or its files failed.
    #[error("{0}")]
    Store(String),
    /// Whether the change is stored is unknown until the store is opened again.
    #[error("{0}")]
    Unsettled(String),
    /// The repository can't serve (a failed change left it in no known state, or it
    /// didn't open at start).
    #[error("{0}")]
    Unavailable(String),
    /// Stopped for the process's memory before anything was published: past its limit, or
    /// its memory unread ([`StoreError::ProcessMemoryLimit`],
    /// [`StoreError::MemoryUnreadable`], whose words it keeps).
    #[error("{}", stop_of(.cause, .limit))]
    MemoryStopped {
        cause: nrese_exec::memory::MemoryStopCause,
        limit: u64,
    },
}

/// The store's error for a stop for the process's memory, of `cause` under `limit`.
fn stop_of(cause: &nrese_exec::memory::MemoryStopCause, limit: &u64) -> StoreError {
    let limit = *limit;
    match cause {
        nrese_exec::memory::MemoryStopCause::OverLimit => StoreError::ProcessMemoryLimit { limit },
        nrese_exec::memory::MemoryStopCause::Unread => StoreError::MemoryUnreadable { limit },
    }
}

impl CatalogError {
    /// The store's `error` as the catalogue's: a stop for the process's memory kept as one,
    /// any other error as its text.
    fn of_store(error: &StoreError) -> Self {
        use nrese_exec::memory::MemoryStopCause::{OverLimit, Unread};
        match error.process_memory_stop() {
            Some(&StoreError::ProcessMemoryLimit { limit }) => Self::MemoryStopped {
                cause: OverLimit,
                limit,
            },
            Some(&StoreError::MemoryUnreadable { limit }) => Self::MemoryStopped {
                cause: Unread,
                limit,
            },
            _ if error.is_unsettled() => Self::Unsettled(error.to_string()),
            _ => Self::Store(error.to_string()),
        }
    }

    /// Settings that couldn't be written to `file`.
    fn unwritten(file: &std::path::Path, error: &crate::metadata::WriteError) -> Self {
        let text = format!("{}: {error}", file.display());
        match error.renamed {
            true => Self::Unsettled(text),
            false => Self::Store(text),
        }
    }

    /// The store's stop this is ([`Self::MemoryStopped`]); `None` for any other error.
    pub fn stop(&self) -> Option<StoreError> {
        match self {
            Self::MemoryStopped { cause, limit } => Some(stop_of(cause, limit)),
            _ => None,
        }
    }
}

/// A repository's user rules: their text, kept with the settings so that a restart needs
/// no file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RepositoryRules {
    /// Shown in errors and diagnostics: the file name, or `configuration`.
    pub name: String,
    /// `n3` or `pie`.
    pub format: String,
    pub text: String,
}

impl RepositoryRules {
    /// The rules, compiled to check them, as a repository that has them opens them; with why
    /// they would be refused as new ones, where they would be ([`UserRules::stored`]).
    fn compile(&self) -> Result<(UserRules, Option<String>), String> {
        let format = match self.format.as_str() {
            "pie" => RuleFormat::Pie,
            "n3" => RuleFormat::N3,
            other => return Err(format!("rules format must be 'n3' or 'pie', not '{other}'")),
        };
        UserRules::stored(&self.name, &self.text, format)
            .map(|(rules, refusal)| (rules, refusal.map(|why| why.to_string())))
            .map_err(|error| error.to_string())
    }
}

/// What a repository is created with besides the server's settings. Unknown fields are
/// refused: a misspelt setting would otherwise be silently ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RepositorySettings {
    /// Shown in the repository list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The repository's reasoning, by mode name; the server's when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// The repository's user rules, if it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<RepositoryRules>,
    /// How long one query on this repository may run, in milliseconds; the server's
    /// query timeout when absent. Lets one server hold datasets with different budgets,
    /// e.g. a small one answering an application in seconds beside a large public one.
    /// Applies to repositories other than the default, which keeps the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(minimum = 1, maximum = 3600000))]
    pub query_timeout_ms: Option<u64>,
    /// When queries get OWL 2 QL answers through existentials (`auto`, `on`, `off`;
    /// docs/design/ql-rewriting.md §4); the server's `reasoner.ql_rewriting` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ql_rewriting: Option<String>,
    /// What searches rank and select among (`global`, `reader`;
    /// [`crate::StoreConfig::search_scope`]); the server's `store.search_scope` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_scope: Option<String>,
    /// Bytes a `reader` search scope's corpora may take
    /// ([`crate::StoreConfig::reader_corpus_bytes`]); the server's
    /// `store.reader_corpus_bytes` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reader_corpus_bytes: Option<u64>,
    /// What a classification answers on an input outside OWL 2 DL (`proven`, `dl-part`;
    /// [`crate::OutsideProfile`]); the server's `dl.outside_profile` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_profile: Option<String>,
}

/// The longest per-repository query timeout: one hour.
pub const MAX_QUERY_TIMEOUT_MS: u64 = 3_600_000;

impl RepositorySettings {
    /// The repository's own query timeout, if its settings give one.
    pub fn query_timeout(&self) -> Option<std::time::Duration> {
        self.query_timeout_ms.map(std::time::Duration::from_millis)
    }

    /// The QL rewriting's mode, if the settings choose one.
    pub fn ql_rewriting_mode(&self) -> Option<crate::QlRewritingMode> {
        self.ql_rewriting
            .as_deref()
            .and_then(crate::QlRewritingMode::from_name)
    }

    /// The search scope, if the settings choose one.
    pub fn search_scope_mode(&self) -> Option<crate::SearchScope> {
        self.search_scope
            .as_deref()
            .and_then(crate::SearchScope::from_name)
    }

    /// What a classification answers outside OWL 2 DL, if the settings choose it.
    pub fn outside_profile_mode(&self) -> Option<crate::OutsideProfile> {
        self.outside_profile
            .as_deref()
            .and_then(crate::OutsideProfile::from_name)
    }

    /// The bytes a `reader` search scope's corpora may take, if the settings give them.
    pub fn reader_corpus_bytes(&self) -> Option<usize> {
        self.reader_corpus_bytes
            .map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX))
    }

    /// The reasoning mode, if the settings choose one.
    pub fn reasoning_mode(&self) -> Option<ReasoningMode> {
        self.reasoning.as_deref().and_then(ReasoningMode::from_name)
    }

    /// The repository's reasoner configuration on a server that reasons as `server`; `None`:
    /// the server's as it is. Notation3 rules without a mode join the server's, in place of
    /// the server's own rules: a configuration has one set. They run alone where there is no
    /// reasoning to join, and a GraphDB ruleset, a whole program, always does. A name that is
    /// no mode is refused, never read as none. Its rules are read as new ones.
    pub fn reasoner_config(
        &self,
        server: &ReasonerConfig,
    ) -> Result<Option<ReasonerConfig>, String> {
        match self.stored_reasoner_config(server)? {
            (_, Some(refusal)) => Err(refusal),
            (config, None) => Ok(config),
        }
    }

    /// [`Self::reasoner_config`] of a repository that has these settings: rules an earlier
    /// version accepted are taken, with why they would be refused as new ones.
    fn stored_reasoner_config(
        &self,
        server: &ReasonerConfig,
    ) -> Result<(Option<ReasonerConfig>, Option<String>), String> {
        let mode = match (&self.reasoning, &self.rules, server.mode()) {
            (Some(name), ..) => ReasoningMode::from_name(name)
                .ok_or_else(|| format!("no reasoning mode '{name}'"))?,
            (None, None, _) => return Ok((None, None)),
            (None, Some(_), ReasoningMode::Disabled) => ReasoningMode::Custom,
            (None, Some(rules), _) if rules.format == "pie" => ReasoningMode::Custom,
            (None, Some(_), mode) => mode,
        };
        let compiled = self
            .rules
            .as_ref()
            .map(RepositoryRules::compile)
            .transpose()?;
        let (rules, refusal) = match compiled {
            Some((rules, refusal)) => (Some(Arc::new(rules)), refusal),
            None => (None, None),
        };
        ReasonerConfig::for_mode(mode)
            .with_rules(rules)
            .map(|config| (Some(config), refusal))
            .map_err(|error| error.to_string())
    }
}

/// What a repository runs with: its settings resolved against the server's (the store
/// template's modes, and the server's reasoning). The one resolution of
/// a repository's settings: its start, a change of them and what it reports use it, so a
/// setting saved is the setting in effect, also after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    /// The repository's own reasoning; `None`: the server's.
    pub reasoning: Option<ReasonerConfig>,
    pub ql_rewriting: crate::QlRewritingMode,
    pub search_scope: crate::SearchScope,
    pub reader_corpus_bytes: usize,
    pub outside_profile: crate::OutsideProfile,
}

impl Effective {
    /// `settings`, checked ([`check`], or [`check_stored`] for a repository that has them),
    /// resolved against `template`'s modes and the server's reasoning, `server`.
    fn of(
        settings: &RepositorySettings,
        template: &StoreConfig,
        server: &ReasonerConfig,
    ) -> Result<Self, CatalogError> {
        let (reasoning, _) = settings
            .stored_reasoner_config(server)
            .map_err(CatalogError::Invalid)?;
        Ok(Self {
            reasoning,
            ql_rewriting: settings
                .ql_rewriting_mode()
                .unwrap_or(template.ql_rewriting),
            search_scope: settings
                .search_scope_mode()
                .unwrap_or(template.search_scope),
            reader_corpus_bytes: settings
                .reader_corpus_bytes()
                .unwrap_or(template.reader_corpus_bytes),
            outside_profile: settings
                .outside_profile_mode()
                .unwrap_or(template.dl.outside_profile),
        })
    }

    /// The default repository's, from the settings stored for it in `template`'s data
    /// directory (none stored: the template's own). Also the server's start uses it, for the
    /// reasoning it brings the default store's inferences in line with. Settings that
    /// [`Catalog::open`] would refuse are refused here too, naming the file and its repair.
    pub fn of_default(
        template: &StoreConfig,
        server: &ReasonerConfig,
    ) -> Result<Self, CatalogError> {
        let settings = stored_default_settings(template)
            .map_err(CatalogError::Store)?
            .unwrap_or_default();
        check_stored(&settings, server)
            .and_then(|_| Self::of(&settings, template, server))
            .map_err(|error| {
                let file = default_settings_file(template).unwrap_or_default();
                CatalogError::Store(repair(&file, &error.to_string()))
            })
    }

    /// The reasoning in effect: the repository's own, else `server`'s.
    pub fn reasoner(&self, server: &ReasonerService) -> ReasonerService {
        match &self.reasoning {
            Some(config) => ReasonerService::new(config.clone()),
            None => server.clone(),
        }
    }

    /// Sets `store`'s modes to these: every one, whatever it had (a setting is never taken
    /// as applied because the saved value didn't change). The setters do nothing for a
    /// value they already have.
    pub fn apply(&self, store: &StoreService) {
        self.apply_recording(store, None);
    }

    fn apply_recording(&self, store: &StoreService, publication: Option<&RecordPublication>) {
        store.set_ql_rewriting_recording(self.ql_rewriting, publication);
        store.set_search_scope(self.search_scope);
        store.set_reader_corpus_bytes(self.reader_corpus_bytes);
        store.set_outside_profile(self.outside_profile);
    }
}

/// A repository's settings, in its directory.
pub(crate) const SETTINGS_FILE: &str = "repository.json";

/// The default repository's id.
pub const DEFAULT_REPOSITORY: &str = "nrese";

/// A repository's write path. Only a change of its reasoning replaces it, here and over the
/// same store ([`Catalog::change`]): from outside it is read, never written, so the store a
/// server state was built over (and checked, `AppState::with_replication`) stays its store.
///
/// Read from outside, it compiles, as a view that hands out no lock:
///
/// ```no_run
/// fn now(slot: &nrese_store::catalog::PipelineSlot) {
///     let _now: parking_lot::MappedRwLockReadGuard<'_, _> = slot.read();
/// }
/// ```
///
/// Written from outside, it doesn't: neither through the field nor through the lock a read
/// came from. On a stable toolchain a `compile_fail` passes on any error; their twin above,
/// one line apart from each, is what shows the rest compiles:
///
/// ```compile_fail
/// fn now(slot: &nrese_store::catalog::PipelineSlot) {
///     let _now = slot.0.write();
/// }
/// ```
///
/// ```compile_fail
/// fn now(slot: &nrese_store::catalog::PipelineSlot) {
///     let _now = parking_lot::RwLockReadGuard::rwlock(&slot.read());
/// }
/// ```
#[derive(Clone)]
pub struct PipelineSlot(Arc<RwLock<Arc<MutationPipeline>>>);

impl PipelineSlot {
    /// The write path now. A mapped guard: a plain one would hand out its lock
    /// (`RwLockReadGuard::rwlock`), and with it the write.
    pub fn read(&self) -> parking_lot::MappedRwLockReadGuard<'_, Arc<MutationPipeline>> {
        parking_lot::RwLockReadGuard::map(self.0.read(), |pipeline| pipeline)
    }
}

/// One repository: its write path (and store) and its settings.
#[derive(Clone)]
pub struct Repository {
    pub pipeline: PipelineSlot,
    pub settings: Arc<RwLock<RepositorySettings>>,
    /// Held through a change or removal of this repository.
    lifecycle: Arc<Mutex<()>>,
}

impl Repository {
    fn new(pipeline: MutationPipeline, settings: RepositorySettings) -> Self {
        Self {
            pipeline: PipelineSlot(Arc::new(RwLock::new(pipeline.prepare_from_start()))),
            settings: Arc::new(RwLock::new(settings)),
            lifecycle: Arc::default(),
        }
    }

    /// Its settings and its write path as one observation: both before a change or both
    /// after it, never one of each. Lock order, here and in `Self::publish`:
    /// the write path, then the settings.
    pub fn observe(&self) -> (RepositorySettings, Arc<MutationPipeline>) {
        let pipeline = self.pipeline.read();
        let settings = self.settings.read();
        (settings.clone(), Arc::clone(&pipeline))
    }

    /// Publishes `settings`, and `pipeline` if it changes too, at once ([`Self::observe`]).
    fn publish(&self, pipeline: Option<Arc<MutationPipeline>>, settings: RepositorySettings) {
        let mut slot = self.pipeline.0.write();
        let mut saved = self.settings.write();
        if let Some(pipeline) = pipeline {
            *slot = pipeline;
        }
        *saved = settings;
    }
}

/// The default repository's settings file in the data directory, if the server is on
/// disk and its settings were changed through the engine API.
pub fn default_settings_file(template: &StoreConfig) -> Option<PathBuf> {
    matches!(template.mode, StoreMode::OnDisk).then(|| template.data_dir.join(SETTINGS_FILE))
}

/// The default repository's stored settings (`None` if they were never changed).
pub fn stored_default_settings(
    template: &StoreConfig,
) -> Result<Option<RepositorySettings>, String> {
    let Some(file) = default_settings_file(template) else {
        return Ok(None);
    };
    match std::fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("{}: {error}", file.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", file.display())),
    }
}

/// Brings `store`'s inferences in line with `reasoner`: recomputed under its rules, or
/// cleared without reasoning.
fn settle(
    store: &StoreService,
    reasoner: &ReasonerService,
    publication: Option<&RecordPublication>,
) -> Result<(), StoreError> {
    match reasoner.config().materialised_program() {
        Some(program) => store
            .rematerialise_noted(&program, nrese_reasoner::eval::NEVER, publication)
            .map(drop),
        None => store.clear_inferred_recording(publication).map(drop),
    }
}

/// How a removal ended ([`Catalog::delete`]): the repository is gone either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    /// Its files are deleted.
    Reclaimed,
    /// Its files are still held (or couldn't be deleted): its tombstone (or its directory's
    /// trash name) keeps it removed, and their deletion is retried at each start.
    Pending,
}

/// The repositories: the default one and the others, with their stores, write paths and
/// settings.
pub struct Catalog {
    /// The default repository: the configured store.
    default: Repository,
    /// The default store's settings, for the others.
    template: StoreConfig,
    runtime: Arc<crate::Runtime>,
    reasoner: ReasonerService,
    /// Where on-disk repositories live; `None` for an in-memory server.
    root: Option<PathBuf>,
    others: RwLock<BTreeMap<String, Repository>>,
    /// Repositories on disk that didn't open or can't serve since, with why and how to repair
    /// them, and the title of their last accepted settings (`None` where their stored
    /// settings couldn't be read). In memory only.
    unavailable: RwLock<BTreeMap<String, (String, Option<String>)>>,
    /// Ids (ASCII lowercase) being created or removed.
    reserved: Mutex<BTreeSet<String>>,
    /// The lock on `root` ([`FOLDER_LOCK`]), held as long as the catalogue lives: taken by the
    /// open where the folder is there and the lock can be taken, else by the first creation.
    folder: Mutex<Option<nrese_engine::StoreLock>>,
    /// One-shot test hold placed after a rebuild chooses its program and before it takes
    /// the writer slot.
    #[cfg(feature = "fault-points")]
    rebuild_hold: Arc<Mutex<Option<RebuildHoldSite>>>,
}

/// The file in `repositories/` that one server at a time holds locked, as each store holds its
/// `LOCK`: two data directories whose `repositories/` is one folder (a link) aren't served
/// twice. A leftover file means nothing; no repository's name holds a `~`.
const FOLDER_LOCK: &str = "~lock";

/// Why the folder of repositories isn't locked ([`lock_folder`]).
struct Unlocked {
    /// Another server holds it; else the lock couldn't be taken (a full disk, a folder this
    /// server may read but not write).
    held: bool,
    why: String,
}

impl From<Unlocked> for CatalogError {
    fn from(unlocked: Unlocked) -> Self {
        CatalogError::Store(unlocked.why)
    }
}

/// Locks the folder of repositories `root` ([`FOLDER_LOCK`]), or says why not.
fn lock_folder(root: &std::path::Path) -> Result<nrese_engine::StoreLock, Unlocked> {
    #[cfg(test)]
    let fails = tests::folder_lock_fails();
    #[cfg(not(test))]
    let fails: Option<std::io::Error> = None;
    let taken = match fails {
        Some(error) => Err(error.into()),
        None => nrese_engine::StoreLock::acquire_file(root, FOLDER_LOCK),
    };
    taken.map_err(|error| match error {
        nrese_engine::EngineError::Locked(_) => Unlocked {
            held: true,
            why: format!(
                "{}: another server uses this folder of repositories (it holds {FOLDER_LOCK} there), so this one doesn't serve it. Repair: give each server's data directory a folder of repositories of its own, or stop the other server",
                root.display()
            ),
        },
        error => Unlocked {
            held: false,
            why: format!(
                "{}: its {FOLDER_LOCK} can't be taken ({error}), so this server creates nothing there and clears nothing there. Repair: let the server's user write that folder, or free space on its disk",
                root.display()
            ),
        },
    })
}

/// Where a creation of `id` makes its repository before it is renamed to `id`: a name in
/// [`TRASH`], which every start deletes (as earlier versions' starts do), and with a `~`, which
/// no repository's name holds, so no removal's trash is called so.
fn staging_dir(root: &std::path::Path, id: &str) -> PathBuf {
    root.join(format!("{TRASH}~{id}"))
}

/// Deletes `staged`, a creation's folder under its staging name; none there is as good.
fn cleared(staged: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(staged) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// An id reserved by a creation or removal, until it is dropped.
struct Reservation<'a> {
    reserved: &'a Mutex<BTreeSet<String>>,
    key: String,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.reserved.lock().remove(&self.key);
    }
}

/// Whether `id` can name a repository: letters, digits, `-`, `_` and `.`, at most 64, not
/// starting with `.` (the catalogue's own directories do) nor ending with one (Windows
/// drops it: `a.` is `a`), and no Windows device name (`CON`, `NUL`, `COM1`, ... with or
/// without an extension), on every system, so that a data directory moves between them.
fn valid(id: &str) -> bool {
    const DEVICES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let stem = id.split('.').next().unwrap_or(id).to_ascii_uppercase();
    let device = DEVICES.contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !device
}

/// The entries of the folder of repositories `root`; `None` where nothing is at its path (no
/// repositories). Any other error of the listing, whole or of one entry, ends the start (a link
/// there whose target is missing too): a repository whose entry can't be read would be neither
/// served nor listed unavailable.
fn listing(root: &std::path::Path) -> Result<Option<Vec<std::fs::DirEntry>>, CatalogError> {
    let unlisted = |error: std::io::Error| {
        CatalogError::Store(format!(
            "{}: {error}; its repositories can't be listed, so the server doesn't start. Repair: let the server's user read that folder, mount or restore what a link at its path leads to, or move what lies at its path out of the way, then start again",
            root.display()
        ))
    };
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return match removal::present(root) {
                Ok(false) => Ok(None),
                Ok(true) => Err(unlisted(error)),
                Err(error) => Err(unlisted(error)),
            };
        }
        Err(error) => return Err(unlisted(error)),
    };
    #[cfg(test)]
    let entries = entries.map(removal::tests::listed);
    entries
        .collect::<std::io::Result<_>>()
        .map(Some)
        .map_err(unlisted)
}

/// Why the entry `path` of `repositories/`, whose kind can't be told, isn't opened, and how to
/// repair it.
fn untold(path: &std::path::Path, error: &std::io::Error) -> String {
    format!(
        "{}: {error}; whether it is a repository's folder can't be told, so it isn't opened. Repair: mount or restore what a link at that path leads to, or move it out of the way, then start again",
        path.display()
    )
}

/// Why the entry `path` of `repositories/`, an empty folder, isn't opened, and how to repair it.
fn empty(path: &std::path::Path) -> String {
    format!(
        "{}: the folder is empty, so it isn't opened as a repository (a volume that belongs there may not be mounted). Repair: mount the volume that belongs there and start again, or delete the repository",
        path.display()
    )
}

/// Whether a directory of `repositories/` named `id` is a repository an earlier version
/// created: letters, digits, `-`, `_` and `.`, at most 64, not `.` or `..` (the rule
/// before 3 October 2026). It is opened as it is, though [`valid`] refuses new ones like it
/// (`.staging`, `con` on Linux): a store written by `main` keeps all its repositories.
fn existing(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && id != "."
        && id != ".."
}

impl Catalog {
    /// The repositories of a server whose default store is `store`, reasoning with
    /// `reasoner` (the server's, as configured) where a repository's settings name none: the
    /// default with its stored settings (those changed through the engine API) in effect
    /// ([`Effective`]: its own reasoning, and its store's modes), and on disk the others found
    /// under `repositories/` of its data directory (one that fails to open is logged and listed
    /// unavailable, with why: [`Self::unavailable`]). The default's own reasoning is the default's alone: the others keep the
    /// server's. A folder `repositories/` that is there but can't be listed, whole or one of
    /// its entries, is an error ([`CatalogError::Store`], naming the folder), a link there whose
    /// target is missing too; an entry with a repository's name of which it can't be told whether
    /// it is a folder (a link whose target is missing, a folder that can't be searched) is decided
    /// by its removal marks as any other, and where it would be opened, listed unavailable, with
    /// its path and why. A folder whose `~lock` another server holds is an error too.
    pub fn open(store: StoreService, reasoner: ReasonerService) -> Result<Self, CatalogError> {
        let template = store.config().clone();
        let runtime = Arc::clone(store.runtime());
        let default_settings = stored_default_settings(&template)
            .map_err(CatalogError::Store)?
            .unwrap_or_default();
        let effective = check_opened(DEFAULT_REPOSITORY, &default_settings, reasoner.config())
            .and_then(|()| Effective::of(&default_settings, &template, reasoner.config()))
            .map_err(|error| {
                let file = default_settings_file(&template).unwrap_or_default();
                CatalogError::Store(repair(&file, &error.to_string()))
            })?;
        effective.apply(&store);
        store.log_shacl_gate_state(DEFAULT_REPOSITORY);
        let pipeline =
            MutationPipeline::open(Arc::new(store), Arc::new(effective.reasoner(&reasoner)))
                .map_err(|error| CatalogError::of_store(&error))?;
        pipeline.store().log_quarantine(DEFAULT_REPOSITORY);
        let default = Repository::new(pipeline, default_settings);
        let root = matches!(template.mode, StoreMode::OnDisk)
            .then(|| template.data_dir.join("repositories"));
        let repositories = Self {
            default,
            template,
            runtime,
            reasoner,
            root,
            others: RwLock::default(),
            unavailable: RwLock::default(),
            reserved: Mutex::default(),
            folder: Mutex::default(),
            #[cfg(feature = "fault-points")]
            rebuild_hold: Arc::default(),
        };
        // Locked before it is listed: no other server makes or removes anything here between
        // the listing and what this start decides by it. Only a lock another server holds stops
        // the start; one that can't be taken (a full disk, a folder this server may read but not
        // write) leaves the start as it was, clearing nothing, for without it this start doesn't
        // know whether another makes something here. A creation tries it again.
        let held = match &repositories.root {
            Some(root) if removal::present(root).unwrap_or(false) => match lock_folder(root) {
                Ok(lock) => {
                    *repositories.folder.lock() = Some(lock);
                    true
                }
                Err(unlocked @ Unlocked { held: true, .. }) => return Err(unlocked.into()),
                Err(Unlocked { why, .. }) => {
                    tracing::warn!(error = %why, "folder of repositories not locked: no old trash deleted and no removal mark beside no directory cleared at this start");
                    false
                }
            },
            // Nothing there, or what is there can't be told: the listing says which.
            _ => false,
        };
        if let Some(root) = &repositories.root
            && let Some(entries) = listing(root)?
        {
            // Once, before anything is cleared or swept: what earlier runs did here is durable.
            let synced = held
                && crate::metadata::sync(root)
                .inspect_err(|error| tracing::warn!(dir = %root.display(), %error, "folder not synced: no old trash deleted and no removal mark beside no directory cleared at this start"))
                .is_ok();
            let name = |entry: &std::fs::DirEntry| entry.file_name().to_str().map(str::to_owned);
            // Removals that didn't finish (files still held when they ran): finished now.
            for entry in entries
                .iter()
                .filter(|e| synced && name(e).is_some_and(|n| n.starts_with(TRASH)))
            {
                if let Err(error) = std::fs::remove_dir_all(entry.path()) {
                    tracing::warn!(dir = %entry.path().display(), %error, "removed repository's files not deleted");
                }
            }
            // One decision per id, its directory's or its mark's (one directory on Windows and
            // macOS for ids differing in case).
            let mut decided = BTreeSet::new();
            let key = |id: &str| match cfg!(any(windows, target_os = "macos")) {
                true => id.to_ascii_lowercase(),
                false => id.to_owned(),
            };
            let unavailable = |id: String, why: String| {
                tracing::error!(repository = %id, error = %why, "repository unavailable");
                repositories.unavailable.write().insert(id, (why, None));
            };
            let marks: Vec<String> = entries
                .iter()
                .filter_map(|e| removal::marked(&name(e)?).map(str::to_owned))
                .collect();
            for entry in entries {
                let Some(id) = name(&entry) else {
                    continue;
                };
                if !existing(&id) {
                    continue;
                }
                // Skipped only where known to be no folder; where that can't be told (a link
                // whose target is missing, a folder that can't be searched), its marks decide,
                // and one to be opened is listed unavailable.
                let folder = std::fs::metadata(entry.path());
                if folder.as_ref().is_ok_and(|kind| !kind.is_dir()) || !decided.insert(key(&id)) {
                    continue;
                }
                match removal::decide(root, &id, synced) {
                    Decision::Open => {}
                    Decision::Gone => continue,
                    Decision::Unavailable(why) => {
                        unavailable(id, why);
                        continue;
                    }
                }
                if let Err(error) = folder {
                    unavailable(id, untold(&entry.path(), &error));
                    continue;
                }
                // A folder that holds nothing (a volume not mounted there, a creation cut off
                // before its settings) is no repository: opened, writes would land in it.
                match std::fs::read_dir(entry.path()).map(|mut inside| inside.next().is_none()) {
                    Ok(false) => {}
                    Ok(true) => {
                        unavailable(id, empty(&entry.path()));
                        continue;
                    }
                    Err(error) => {
                        let why = format!(
                            "{}: {error}; the folder can't be read, so it isn't opened",
                            entry.path().display()
                        );
                        unavailable(id, why);
                        continue;
                    }
                }
                // A server's own store is left as it is.
                if let Err(error @ crate::StoreError::OtherRole { .. }) =
                    crate::store_role::says(&entry.path(), crate::StoreRole::Repository)
                {
                    tracing::warn!(%error, "left as it is");
                    continue;
                }
                if !valid(&id) {
                    tracing::warn!(repository = %id, "a repository id that can't be created any more (it starts or ends with '.' or is a device name): opened as it is; copy it into a repository with another id to move the data directory between systems");
                }
                let file = entry.path().join(SETTINGS_FILE);
                let settings = match std::fs::read(&file) {
                    // Settings written by hand meet the same checks as those sent to the API.
                    Ok(bytes) => serde_json::from_slice(&bytes)
                        .map_err(|error| error.to_string())
                        .and_then(|settings| {
                            check_opened(&id, &settings, repositories.reasoner.config())
                                .map(|()| settings)
                                .map_err(|error| error.to_string())
                        })
                        .map_err(|error| repair(&file, &error)),
                    // Created before settings were kept: the server's.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Ok(RepositorySettings::default())
                    }
                    Err(error) => Err(repair(&file, &error.to_string())),
                };
                // Known where its settings were read, though its store may not open.
                let title = settings.as_ref().ok().and_then(|s| s.title.clone());
                let started = |settings| {
                    let started = repositories.start(&id, settings);
                    started.map_err(|error| match error {
                        // It says itself what to do.
                        CatalogError::Unavailable(why) => why,
                        error => repair_files(&entry.path(), &error.to_string()),
                    })
                };
                match settings.and_then(started) {
                    Ok(repository) => {
                        repositories.others.write().insert(id, repository);
                    }
                    Err(error) => {
                        tracing::error!(repository = %id, %error, "repository not opened");
                        repositories.unavailable.write().insert(id, (error, title));
                    }
                }
            }
            // Marks of no listed directory: cleared, or held where the probe finds one.
            for id in marks.into_iter().filter(|id| decided.insert(key(id))) {
                if let Decision::Unavailable(why) = removal::decide(root, &id, synced) {
                    unavailable(id, why);
                }
            }
        }
        Ok(repositories)
    }

    /// The default repository.
    pub fn default_repository(&self) -> &Repository {
        &self.default
    }

    /// The server's data directory: the default repository's, the others' under
    /// `repositories/` in it.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.template.data_dir
    }

    /// Opens (or creates) repository `id`'s store and brings its inferences in line with
    /// its reasoning, as the server does for the default store at start.
    fn start(&self, id: &str, settings: RepositorySettings) -> Result<Repository, CatalogError> {
        let dir = (self.root.as_ref())
            .map_or_else(|| self.template.data_dir.clone(), |root| root.join(id));
        let (store, reasoner) = self.store_in(dir, &settings)?;
        // Its SERVICE calls go where the default repository's may: the server's client.
        let services = self.default.pipeline.read().store().services();
        if let Some(services) = services {
            store.set_service_client(services.0);
        }
        let pipeline = MutationPipeline::open(Arc::new(store), Arc::new(reasoner))
            .map_err(|error| CatalogError::of_store(&error))?;
        pipeline.store().log_shacl_gate_state(id);
        pipeline.store().log_quarantine(id);
        Ok(Repository::new(pipeline, settings))
    }

    /// Makes repository `id` whole in `staged`, under a name no start opens: its settings, its
    /// store, and its inferences brought in line with its reasoning (as a pipeline's open does
    /// first, so that the open under its own name finds them current and a stop for the
    /// process's memory comes here). Everything is synced as it is written; the store is closed
    /// before this returns, so that nothing holds a path in `staged`. No pipeline is opened: it
    /// starts a thread of its own.
    fn stage(
        &self,
        staged: &std::path::Path,
        settings: &RepositorySettings,
    ) -> Result<(), CatalogError> {
        debug_assert!(
            rayon::current_thread_index().is_none(),
            "a store closed on a pool thread may leave its maintenance holding it"
        );
        nrese_engine::place::create_dir(staged)
            .map_err(|error| CatalogError::Store(format!("{}: {error}", staged.display())))?;
        write_settings(&staged.join(SETTINGS_FILE), settings)?;
        let (store, reasoner) = self.store_in(staged.to_path_buf(), settings)?;
        store
            .settle_inferences(reasoner.config())
            .map_err(|error| CatalogError::of_store(&error))?;
        drop(store);
        Ok(())
    }

    /// The store of a repository with `settings` in `dir`, opened, and the reasoner it runs.
    fn store_in(
        &self,
        dir: PathBuf,
        settings: &RepositorySettings,
    ) -> Result<(StoreService, ReasonerService), CatalogError> {
        let effective = Effective::of(settings, &self.template, self.reasoner.config())
            .map_err(|error| CatalogError::Store(error.to_string()))?;
        let reasoner = effective.reasoner(&self.reasoner);
        let config = StoreConfig {
            data_dir: dir,
            ontology_path: None,
            ql_rewriting: effective.ql_rewriting,
            search_scope: effective.search_scope,
            reader_corpus_bytes: effective.reader_corpus_bytes,
            rules_name_untagged: reasoner.config().names_untagged()
                || self.reasoner.config().names_untagged(),
            dl: crate::DlConfig {
                outside_profile: effective.outside_profile,
                ..self.template.dl.clone()
            },
            ..self.template.clone()
        };
        let store =
            StoreService::with_runtime(config, Arc::clone(&self.runtime)).map_err(|error| {
                match error {
                    StoreError::UnknownRole(_) => CatalogError::Unavailable(error.to_string()),
                    error => CatalogError::Store(error.to_string()),
                }
            })?;
        Ok((store, reasoner))
    }

    /// Where repository `id`'s settings are kept (`None` in memory).
    fn settings_file(&self, id: &str) -> Option<PathBuf> {
        match id {
            DEFAULT_REPOSITORY => default_settings_file(&self.template),
            id => self
                .root
                .as_ref()
                .map(|root| root.join(id).join(SETTINGS_FILE)),
        }
    }

    /// Makes repository `id`, whose store is `store`, unavailable until a restart: its
    /// inferences match neither its old reasoning nor its new one. Other repositories go
    /// on; requests to it are answered 503 with why (operators: which file, how to repair).
    fn make_unavailable(&self, id: &str, store: &StoreService, error: &str) {
        let why = format!(
            "repository '{id}' ({}): a change of its reasoning failed and its inferences couldn't be restored: {error}. Repair: restart the server; it reads the settings kept in {} and recomputes the inferences",
            store.config().data_dir.display(),
            self.settings_file(id)
                .map_or_else(|| "memory".to_owned(), |file| file.display().to_string())
        );
        store.make_unavailable(why.clone());
        if id != DEFAULT_REPOSITORY {
            self.move_unavailable(id, why);
        }
    }

    /// Moves repository `id` (not the default) from those that serve to those that can't,
    /// with why and the title of its last published settings.
    fn move_unavailable(&self, id: &str, why: String) {
        let title = self
            .others
            .write()
            .remove(id)
            .and_then(|repository| repository.settings.read().title.clone());
        self.unavailable.write().insert(id.to_owned(), (why, title));
    }

    /// Why repository `id` (not the default) can't serve, if it can't: it didn't open at
    /// start, or its store became unavailable since ([`StoreService::unavailable`]); with
    /// how to repair it.
    pub fn unavailable(&self, id: &str) -> Option<String> {
        if let Some((why, _)) = self.unavailable.read().get(id) {
            return Some(why.clone());
        }
        let others = self.others.read();
        let store = Arc::clone(others.get(id)?.pipeline.read().store());
        store.unavailable().map(str::to_owned)
    }

    /// The repositories besides the default that can't serve, sorted, each with why and the
    /// title of its last accepted settings (`None` where none is set, or where its stored
    /// settings couldn't be read).
    pub fn unavailable_list(&self) -> Vec<(String, String, Option<String>)> {
        let mut list = self.unavailable.read().clone();
        for (id, repository) in self.others.read().iter() {
            if let Some(why) = repository.pipeline.read().store().unavailable() {
                let title = repository.settings.read().title.clone();
                list.insert(id.clone(), (why.to_owned(), title));
            }
        }
        list.into_iter()
            .map(|(id, (why, title))| (id, why, title))
            .collect()
    }

    /// Maintenance workers that ended, including the default repository's worker.
    pub fn maintenance_errors(&self) -> Vec<(String, nrese_engine::EngineError)> {
        let stores = {
            let others = self.others.read();
            std::iter::once((DEFAULT_REPOSITORY, &self.default))
                .chain(
                    others
                        .iter()
                        .map(|(id, repository)| (id.as_str(), repository)),
                )
                .map(|(id, repository)| {
                    (
                        id.to_owned(),
                        Arc::clone(repository.pipeline.read().store()),
                    )
                })
                .collect::<Vec<_>>()
        };
        // The first read of an end can log, outside both the catalog and pipeline locks.
        stores
            .into_iter()
            .filter_map(|(id, store)| store.maintenance_error().map(|error| (id, error)))
            .collect()
    }

    /// Reserves `id` for a creation or removal: refused while another holds it.
    fn reserve(&self, id: &str) -> Result<Reservation<'_>, CatalogError> {
        let key = id.to_ascii_lowercase();
        if !self.reserved.lock().insert(key.clone()) {
            return Err(CatalogError::Conflict(format!(
                "repository '{id}' is being created or removed"
            )));
        }
        Ok(Reservation {
            reserved: &self.reserved,
            key,
        })
    }

    /// Repository `id`, the default one included.
    /// One that can't serve ([`Self::unavailable`]) is not served: `None`, but the default.
    pub fn get(&self, id: &str) -> Option<Repository> {
        match id {
            DEFAULT_REPOSITORY => Some(self.default.clone()),
            id => self
                .others
                .read()
                .get(id)
                .filter(|repository| repository.pipeline.read().store().unavailable().is_none())
                .cloned(),
        }
    }

    /// Repository `id`'s settings: those it was created with, or for the default
    /// repository those changed through the engine API (empty: the server's).
    pub fn settings(&self, id: &str) -> Option<RepositorySettings> {
        self.get(id).map(|r| r.settings.read().clone())
    }

    /// Repository `id`'s title as its settings hold it (`None`: none set, or no such
    /// repository), read alone.
    pub fn title(&self, id: &str) -> Option<String> {
        self.get(id).and_then(|r| r.settings.read().title.clone())
    }

    /// Changes repository `id`'s settings: its title, and its reasoning, which takes effect
    /// at once. Kept in its directory on disk, and in effect again after a restart
    /// ([`Effective`]); the default repository's are its own: the configured reasoning stays
    /// that of the repositories that name none.
    ///
    /// A new reasoning is prepared with the old write path retired (its writes are refused,
    /// retryable, until the new one is published): compiled, the inferences recomputed,
    /// the settings written, then a write path over the store with it published. A failure
    /// publishes the old reasoning again, its inferences recomputed if they had changed.
    ///
    /// On a read replica every change is refused ([`CatalogError::Conflict`]), one of the
    /// title alone too: its repositories are its primary's.
    pub fn change(&self, id: &str, settings: RepositorySettings) -> Result<(), CatalogError> {
        self.patch(id, |_| Ok(settings))
    }

    /// [`Self::change`] to the settings `edit` makes of the current ones, read under the
    /// repository's lifecycle lock: a change made meanwhile is kept (C-1001), never undone
    /// by a copy read before it. `edit` must not call the catalog (that lock is held). On a
    /// read replica refused as [`Self::change`] is, `edit` not called.
    pub fn patch(
        &self,
        id: &str,
        edit: impl FnOnce(&RepositorySettings) -> Result<RepositorySettings, CatalogError>,
    ) -> Result<(), CatalogError> {
        self.apply_patch(id, edit, None).map(drop)
    }

    /// Like [`Self::patch`]; on a read replica refused as [`Self::change`] is.
    pub fn patch_recording(
        &self,
        id: &str,
        edit: impl FnOnce(&RepositorySettings) -> Result<RepositorySettings, CatalogError>,
        publication: RecordPublication,
    ) -> Result<(RepositorySettings, &'static str), CatalogError> {
        self.apply_patch(id, edit, Some(publication))
    }

    /// A read replica's repositories are its primary's: a change of the catalogue is refused
    /// ([`CatalogError::Conflict`]) before anything of it is written.
    fn refuse_on_replica(&self) -> Result<(), CatalogError> {
        match self.template.replica {
            true => Err(CatalogError::Conflict(
                nrese_engine::EngineError::ReplicaWrite.to_string(),
            )),
            false => Ok(()),
        }
    }

    fn apply_patch(
        &self,
        id: &str,
        edit: impl FnOnce(&RepositorySettings) -> Result<RepositorySettings, CatalogError>,
        publication: Option<RecordPublication>,
    ) -> Result<(RepositorySettings, &'static str), CatalogError> {
        self.refuse_on_replica()?;
        let missing = || CatalogError::NotFound(format!("no repository '{id}'"));
        let repository = self.get(id).ok_or_else(missing)?;
        let _lifecycle = repository.lifecycle.lock();
        // Removed while this waited.
        if id != DEFAULT_REPOSITORY
            && !self
                .others
                .read()
                .get(id)
                .is_some_and(|r| Arc::ptr_eq(&r.lifecycle, &repository.lifecycle))
        {
            return Err(missing());
        }
        let before = repository.settings.read().clone();
        let settings = edit(&before)?;
        let server = self.reasoner.config();
        match settings.rules == before.rules {
            true => drop(check_stored(&settings, server)?),
            false => check(&settings, server)?,
        }
        if settings.title != before.title {
            check_title(&settings)?;
        }
        let effective = Effective::of(&settings, &self.template, self.reasoner.config())?;
        // A settings file in place but not made durable: neither the old state nor the new
        // one is known to survive, so the repository serves nothing until a restart, which
        // reads the file again.
        let persist = || {
            match self.settings_file(id) {
            Some(file) => written(&file, &settings).map_err(|error| {
                let failed = CatalogError::unwritten(&file, &error);
                if error.renamed {
                    let store = Arc::clone(repository.pipeline.read().store());
                    store.make_unavailable(format!(
                        "repository '{id}': its settings were written to {} but not made durable ({}). Repair: restart the server; it reads the file again and brings the inferences in line",
                        file.display(),
                        error.error
                    ));
                    if id != DEFAULT_REPOSITORY {
                        let why = store.unavailable().unwrap_or_default().to_owned();
                        self.move_unavailable(id, why);
                    }
                }
                (failed, error.renamed)
            }),
            None => Ok(()),
        }
        };
        let pipeline = if (&before.reasoning, &before.rules)
            != (&settings.reasoning, &settings.rules)
        {
            let reasoner = effective.reasoner(&self.reasoner);
            let previous = Arc::clone(&*repository.pipeline.read());
            let store = Arc::clone(previous.store());
            // First: the old write path would otherwise recompute its own inferences over
            // the new ones.
            previous.retire();
            let restore = || {
                *repository.pipeline.0.write() =
                    MutationPipeline::new(Arc::clone(&store), Arc::clone(previous.reasoner()))
                        .prepare_from_start();
            };
            // Back to the old reasoning after the new inferences were published: they are
            // recomputed under it before its write path is published again. If that fails
            // too, the repository serves nothing more until a restart (never old rules over
            // new inferences): its write path stays retired.
            let local;
            let recording = if let Some(recording) = &publication {
                recording
            } else {
                local = RecordPublication::default();
                &local
            };
            let roll_back = |error: String| match settle(&store, previous.reasoner(), None) {
                Ok(()) => {
                    recording.rolled_back();
                    restore();
                    CatalogError::Store(format!(
                        "{error}; the previous reasoning is in place again"
                    ))
                }
                Err(back) => {
                    self.make_unavailable(id, &store, &back.to_string());
                    let told = format!(
                        "{error}; the old inferences couldn't be restored ({back}): the repository is unavailable until the server restarts"
                    );
                    match back.is_unsettled() {
                        true => CatalogError::Unsettled(told),
                        false => CatalogError::Store(told),
                    }
                }
            };
            match settle(&store, &reasoner, Some(recording)) {
                Ok(()) => {}
                Err(StoreError::Installed { cause, .. }) => {
                    return Err(roll_back(cause.to_string()));
                }
                // One commit that didn't happen: the inferences are the old ones. A stop for
                // the process's memory is told as one: nothing was published. If the store
                // holds a quarantine hold, revalidate under the previous reasoner before
                // restoring its write path so a revalidation cancelled by retirement is redone.
                Err(error) => {
                    if crate::service::Certificate::assessment(
                        &store.engine().snapshot(),
                        store.config().replica,
                    )
                    .held
                        && let Err(back) = settle(&store, previous.reasoner(), None)
                    {
                        tracing::error!(
                            repository = %id,
                            error = %back,
                            "revalidation after a failed rules change failed; the store stays in quarantine"
                        );
                    }
                    restore();
                    return Err(CatalogError::of_store(&error));
                }
            };
            match persist() {
                Ok(()) => {}
                Err((error, true)) => return Err(error),
                Err((error, false)) => return Err(roll_back(error.to_string())),
            }
            effective.apply_recording(
                &store,
                publication.as_ref().filter(|_| !recording.installed()),
            );
            Some(MutationPipeline::new(store, Arc::new(reasoner)).prepare_from_start())
        } else {
            persist().map_err(|(error, _)| error)?;
            effective.apply_recording(repository.pipeline.read().store(), publication.as_ref());
            None
        };
        #[cfg(test)]
        tests::publishing();
        repository.publish(pipeline, settings);
        let (settings, pipeline) = repository.observe();
        Ok((settings, pipeline.reasoner().mode_name()))
    }

    /// Repository `id`'s settings and its write path, as published together
    /// ([`Repository::observe`]); `None` as [`Self::get`].
    pub fn observe(&self, id: &str) -> Option<(RepositorySettings, Arc<MutationPipeline>)> {
        self.get(id).map(|repository| repository.observe())
    }

    fn missing_or_unavailable(&self, id: &str) -> CatalogError {
        match self.unavailable(id) {
            Some(why) => CatalogError::Unavailable(why),
            None => CatalogError::NotFound(format!("no repository '{id}'")),
        }
    }

    /// Recomputes repository `id`'s inferences under its currently registered rules, never
    /// publishing a closure computed under rules retired meanwhile.
    ///
    /// Holds the repository's lifecycle lock only to observe the current write path and
    /// check whether the repository was removed or became unavailable, drops it before
    /// rebuilding so a removal never waits for a rebuild, and stops the rebuild if that
    /// write path is retired. When retirement cancels the rebuild, another round observes
    /// after the lifecycle operation that retired it finishes; a removed or unavailable
    /// repository is terminal.
    ///
    /// Returns `Ok(None)` when reasoning is off. Refused on a read replica as the catalogue's
    /// other writes are.
    pub fn rebuild_registered(
        &self,
        id: &str,
        publication: Option<RecordPublication>,
    ) -> Result<Option<crate::MaterialisationReport>, CatalogError> {
        self.refuse_on_replica()?;
        let repository = self
            .get(id)
            .ok_or_else(|| self.missing_or_unavailable(id))?;
        loop {
            let (store, pipeline, program) = {
                let _lifecycle = repository.lifecycle.lock();
                let pipeline = Arc::clone(&*repository.pipeline.read());
                let store = Arc::clone(pipeline.store());
                if let Some(gone) = self.gone(id, &repository, &store) {
                    return Err(gone);
                }
                if let Some(why) = store.unavailable() {
                    return Err(CatalogError::Unavailable(why.to_owned()));
                }
                if pipeline.is_retired() {
                    return Err(CatalogError::Unavailable(format!(
                        "repository '{id}' is unavailable"
                    )));
                }
                let Some(program) = pipeline.reasoner().config().materialised_program() else {
                    return Ok(None);
                };
                (store, pipeline, program)
            };
            #[cfg(feature = "fault-points")]
            self.wait_rebuild_hold();
            match store.rematerialise_noted(
                &program,
                &|| pipeline.is_retired(),
                publication.as_ref(),
            ) {
                // A removal doesn't wait for the writer slot: one that came after the
                // rebuild's last stop check leaves its publication on the removed store, which
                // the catalog no longer serves. The rebuild is told as the removal it met.
                Ok(report) => match self.gone(id, &repository, &store) {
                    Some(gone) => return Err(gone),
                    None => return Ok(Some(report)),
                },
                Err(StoreError::MaterialisationCancelled) if pipeline.is_retired() => continue,
                Err(error) => return Err(CatalogError::of_store(&error)),
            }
        }
    }

    /// Whether repository `id`, observed as `repository`, is no longer the catalog's: removed
    /// (not found) or moved to the unavailable ones. Never for the default repository.
    fn gone(
        &self,
        id: &str,
        repository: &Repository,
        store: &StoreService,
    ) -> Option<CatalogError> {
        if id == DEFAULT_REPOSITORY
            || self
                .others
                .read()
                .get(id)
                .is_some_and(|r| Arc::ptr_eq(&r.lifecycle, &repository.lifecycle))
        {
            return None;
        }
        Some(match store.unavailable() {
            Some(why) if self.unavailable.read().contains_key(id) => {
                CatalogError::Unavailable(why.to_owned())
            }
            _ => CatalogError::NotFound(format!("no repository '{id}'")),
        })
    }

    /// The server's reasoning, for repositories whose settings name none.
    pub fn server_reasoner(&self) -> &ReasonerService {
        &self.reasoner
    }

    /// Arms a one-shot hold after a rebuild chooses its program and before it takes the
    /// writer slot.
    #[cfg(feature = "fault-points")]
    pub fn hold_before_rebuild(&self) -> RebuildHold {
        let (reached, wait) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let (ended_tx, ended) = std::sync::mpsc::sync_channel(1);
        let site = RebuildHoldSite {
            reached,
            released,
            ended: ended_tx,
        };
        assert!(
            self.rebuild_hold.lock().replace(site).is_none(),
            "rebuild hold already armed"
        );
        RebuildHold {
            slot: Arc::clone(&self.rebuild_hold),
            reached: wait,
            release: Some(release),
            ended,
        }
    }

    /// Waits on the armed rebuild hold, if any.
    #[cfg(feature = "fault-points")]
    fn wait_rebuild_hold(&self) {
        let held = self.rebuild_hold.lock().take();
        if let Some(held) = held {
            held.wait();
        }
    }
}

#[cfg(feature = "fault-points")]
const REBUILD_HOLD_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(feature = "fault-points")]
#[derive(Debug)]
struct RebuildHoldSite {
    reached: std::sync::mpsc::SyncSender<()>,
    released: std::sync::mpsc::Receiver<()>,
    ended: std::sync::mpsc::SyncSender<bool>,
}

#[cfg(feature = "fault-points")]
impl RebuildHoldSite {
    fn wait(self) {
        let _ = self.reached.try_send(());
        let by_release = self.released.recv_timeout(REBUILD_HOLD_LIMIT)
            != Err(std::sync::mpsc::RecvTimeoutError::Timeout);
        let _ = self.ended.try_send(by_release);
    }
}

/// A one-shot hold after a rebuild chooses its program and before it takes the writer slot:
/// waits until released or dropped (at most 60 seconds).
#[cfg(feature = "fault-points")]
pub struct RebuildHold {
    slot: Arc<Mutex<Option<RebuildHoldSite>>>,
    reached: std::sync::mpsc::Receiver<()>,
    release: Option<std::sync::mpsc::SyncSender<()>>,
    ended: std::sync::mpsc::Receiver<bool>,
}

#[cfg(feature = "fault-points")]
impl RebuildHold {
    /// Waits until the rebuild has chosen its program and reached the hold.
    pub fn wait(&self, deadline: std::time::Duration) {
        self.reached
            .recv_timeout(deadline)
            .expect("the rebuild did not reach the hold");
    }

    /// Releases the held rebuild and waits until it has resumed; `false` if it went on by
    /// itself at the hold limit first or did not resume in time.
    pub fn release(mut self, deadline: std::time::Duration) -> bool {
        self.release.take();
        self.ended.recv_timeout(deadline) == Ok(true)
    }
}

#[cfg(feature = "fault-points")]
impl Drop for RebuildHold {
    fn drop(&mut self) {
        *self.slot.lock() = None;
    }
}

/// Refuses settings that name an unknown reasoning mode, or a mode and rules that don't go
/// together (on a server that reasons as `server`), or rules that don't compile.
pub fn check(settings: &RepositorySettings, server: &ReasonerConfig) -> Result<(), CatalogError> {
    match check_stored(settings, server)? {
        Some(refusal) => Err(CatalogError::Invalid(refusal)),
        None => Ok(()),
    }
}

/// [`check_stored`] as repository `id` opens, with a warning of rules that stay.
fn check_opened(
    id: &str,
    settings: &RepositorySettings,
    server: &ReasonerConfig,
) -> Result<(), CatalogError> {
    if let Some(refusal) = check_stored(settings, server)? {
        tracing::warn!(repository = %id, "stored rules keep their meaning, but would be refused as new ones: {refusal}");
    }
    Ok(())
}

/// [`check`] of a repository that has the rules: those an earlier version accepted stay, and
/// why they would be refused as new ones is returned.
fn check_stored(
    settings: &RepositorySettings,
    server: &ReasonerConfig,
) -> Result<Option<String>, CatalogError> {
    if let Some(name) = &settings.ql_rewriting
        && settings.ql_rewriting_mode().is_none()
    {
        return Err(CatalogError::Invalid(format!(
            "ql_rewriting must be 'auto', 'on' or 'off', not '{name}'"
        )));
    }
    if let Some(name) = &settings.search_scope
        && settings.search_scope_mode().is_none()
    {
        return Err(CatalogError::Invalid(format!(
            "search_scope must be 'global' or 'reader', not '{name}'"
        )));
    }
    if let Some(name) = &settings.outside_profile
        && settings.outside_profile_mode().is_none()
    {
        return Err(CatalogError::Invalid(format!(
            "outside_profile must be 'proven' or 'dl-part', not '{name}'"
        )));
    }
    if let Some(ms) = settings.query_timeout_ms
        && !(1..=MAX_QUERY_TIMEOUT_MS).contains(&ms)
    {
        return Err(CatalogError::Invalid(format!(
            "query_timeout_ms must be between 1 and {MAX_QUERY_TIMEOUT_MS}, not {ms}"
        )));
    }
    let (_, refusal) = settings
        .stored_reasoner_config(server)
        .map_err(CatalogError::Invalid)?;
    Ok(refusal)
}

/// Refuses a title being set that XML 1.0 can't carry. Not part of [`check`], which stored
/// settings must pass too: a repository that has such a title still opens.
pub fn check_title(settings: &RepositorySettings) -> Result<(), CatalogError> {
    let title = settings.title.as_deref().unwrap_or_default();
    crate::namespaces::carried_by_xml("title", title).map_err(CatalogError::Invalid)
}

/// Writes `settings` to `file`, whole or not at all (`crate::metadata`; an error may
/// still have put the new file in place, undurably: it says so).
pub fn write_settings(
    file: &std::path::Path,
    settings: &RepositorySettings,
) -> Result<(), CatalogError> {
    written(file, settings).map_err(|error| CatalogError::unwritten(file, &error))
}

fn written(
    file: &std::path::Path,
    settings: &RepositorySettings,
) -> Result<(), crate::metadata::WriteError> {
    let json =
        serde_json::to_vec_pretty(settings).map_err(|error| crate::metadata::WriteError {
            error: std::io::Error::other(error),
            renamed: false,
        })?;
    crate::metadata::write(file, &json)
}

/// Why the stored settings in `file` are refused, and how to repair them.
fn repair(file: &std::path::Path, error: &str) -> String {
    format!(
        "{}: {error}. Repair or remove the file (the repository then takes the server's \
         settings) and start again, or remove the repository",
        file.display()
    )
}

/// Why the store in `dir` didn't open (or its inferences weren't brought in line), and how
/// to repair it.
fn repair_files(dir: &std::path::Path, error: &str) -> String {
    format!(
        "{}: the repository's store didn't open: {error}. Repair: free or restore its files \
         there (a backup's image, the log) and start again, or remove the repository",
        dir.display()
    )
}

impl Catalog {
    /// The ids of the repositories besides the default, sorted, with their titles.
    pub fn list(&self) -> Vec<(String, Option<String>)> {
        self.others
            .read()
            .iter()
            .filter(|(_, repository)| repository.pipeline.read().store().unavailable().is_none())
            .map(|(id, repository)| (id.clone(), repository.settings.read().title.clone()))
            .collect()
    }

    /// The statements of a repository's configuration `payload` in `format`, kept for the
    /// passes that read it: charged to an envelope within the catalog's query memory, as a
    /// request's are, before they are copied (fresh blank nodes).
    pub fn parse_configuration(
        &self,
        format: crate::GraphResultFormat,
        payload: &[u8],
    ) -> crate::StoreResult<crate::ChargedQuads> {
        let memory = nrese_exec::Envelope::new(None, self.runtime.query_memory());
        crate::parse_payload(format, None, payload, &memory)
    }

    /// Creates repository `id`, empty, with `settings`: its id reserved, `repositories/` synced
    /// (so that no earlier removal's tombstone can come back over it), and on disk made whole
    /// under a name no start opens ([`Self::stage`]), then given its name by one rename, which
    /// `repositories/` is synced after; then its store is opened. So after any stop or failure
    /// a start finds either no such repository or the whole one, with `settings`. A failure
    /// before the rename leaves nothing visible and is answered as it is. From the rename on,
    /// nothing is deleted or renamed back: a failed sync is [`CatalogError::Unsettled`], a failed
    /// open a [`CatalogError::Store`] that says it is created, and either way it is listed as
    /// unavailable until a start opens it ([`Self::delete`] removes it). An id an open
    /// repository has is refused as [`CatalogError::Exists`]; one taken otherwise (another case
    /// of it, a repository of it that can't serve, its creation or removal under way, a
    /// directory of its name, an empty one too, an earlier try's leftover that can't be
    /// deleted) as [`CatalogError::Conflict`]. On a read replica refused
    /// ([`CatalogError::Conflict`]) before anything is made: its repositories are its
    /// primary's.
    pub fn create(&self, id: &str, settings: RepositorySettings) -> Result<(), CatalogError> {
        self.refuse_on_replica()?;
        if !valid(id) {
            return Err(CatalogError::Invalid(format!(
                "'{id}' can't name a repository (letters, digits, '-', '_', '.', not starting or ending with '.', no device name such as 'CON')"
            )));
        }
        check(&settings, self.reasoner.config())?;
        check_title(&settings)?;
        let _reservation = self.reserve(id)?;
        // Ids differing only in case are one directory on Windows and macOS.
        let taken = |other: &str| other.eq_ignore_ascii_case(id);
        let existing = std::iter::once(DEFAULT_REPOSITORY.to_owned())
            .chain(self.others.read().keys().cloned())
            .chain(self.unavailable.read().keys().cloned())
            .find(|other| taken(other));
        if let Some(other) = existing {
            return Err(self.taken_refusal(id, &other));
        }
        if let Some(root) = &self.root {
            let dir = root.join(id);
            // The directory is gone, its store not yet: the last request that holds it ends it.
            if !dir.exists() && nrese_engine::StoreLock::held_here(&dir) {
                return Err(CatalogError::Conflict(format!(
                    "repository '{id}' is still being removed (a request holds its store); try again later"
                )));
            }
            // An earlier removal of the id may have unlinked its tombstone without making that
            // durable, in this run or one before it (a restart doesn't make it durable): a crash
            // could bring it back, and the next start would reclaim the new repository. A sync
            // of the directory makes every such unlink durable, else nothing is created.
            // (A new directory holds no tombstone: its first sync is as good.)
            let synced = nrese_engine::place::create_dir_all(root)
                .and_then(|()| crate::metadata::sync(root));
            if let Err(error) = synced {
                return Err(CatalogError::Store(format!(
                    "{}: {error}; no repository is created until the directory can be synced (a removal's tombstone may not be durably gone)",
                    root.display()
                )));
            }
            // A folder made now, which the start didn't find: locked before anything is made in it.
            let mut folder = self.folder.lock();
            if folder.is_none() {
                *folder = Some(lock_folder(root)?);
            }
            drop(folder);
            // A removal whose files weren't deleted: done now, or the id stays taken. An earlier
            // version's mark beside no directory is cleared; what can't be read refuses.
            let conflict =
                |why: &str| Err(CatalogError::Conflict(format!("repository '{id}' {why}")));
            match removal::mark(root, id) {
                Ok(Mark::None) => {}
                Ok(Mark::Decided) if removal::reclaim(root, id) == Removal::Pending => {
                    return conflict(
                        "is still being removed (its files are held); try again later",
                    );
                }
                Ok(Mark::Decided) => {}
                Ok(Mark::Foreign) => {
                    return conflict(&format!(
                        "can't be created: {} is there and is no removal mark this version makes; stop the server, move it out of the folder, and start the server",
                        removal::mark_path(root, id).display()
                    ));
                }
                Ok(Mark::Held) => {
                    let mark = removal::held_path(root, id);
                    let held = match removal::present(&dir) {
                        Ok(false) => crate::metadata::remove(&mark).err(),
                        Ok(true) => Some(std::io::Error::other("its directory is beside it")),
                        Err(error) => Some(error),
                    };
                    if let Some(error) = held {
                        return conflict(&format!(
                            "is held by {}, an earlier version's removal mark ({error}); stop the server, move it out of the folder, and start the server",
                            mark.display()
                        ));
                    }
                }
                Err(error) => {
                    return conflict(&format!(
                        "can't be created: its removal mark can't be read ({error})"
                    ));
                }
            }
            // What an earlier try left under the staging name goes first; where it stays,
            // nothing has changed.
            let staged = staging_dir(root, id);
            if let Err(error) = cleared(&staged) {
                return conflict(&format!(
                    "can't be created: {} is left of an earlier try and can't be deleted ({error}); try again later",
                    staged.display()
                ));
            }
            // A directory that exists already, an empty one too, is no repository of the
            // catalogue. Asked here and not left to the rename: on Linux a rename replaces an
            // empty directory without a word (Windows refuses it).
            match removal::present(&dir) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(CatalogError::Conflict(format!(
                        "{} exists already and is no repository of the catalogue",
                        dir.display()
                    )));
                }
                Err(error) => {
                    return Err(CatalogError::Store(format!("{}: {error}", dir.display())));
                }
            }
            // Nothing is visible before the rename: a failure is answered as it is, and what it
            // leaves under the staging name goes now, or with the next try or start.
            let renamed = (self.stage(&staged, &settings)).and_then(|()| {
                #[cfg(test)]
                tests::at_creation(tests::Step::Rename)?;
                nrese_engine::place::rename(&staged, &dir).map_err(|error| {
                    CatalogError::Store(format!(
                        "{} couldn't be renamed to {}: {error}",
                        staged.display(),
                        dir.display()
                    ))
                })
            });
            if let Err(error) = renamed {
                let _ = cleared(&staged);
                // Nothing is visible: what may not be durable is no repository either.
                return Err(match error {
                    CatalogError::Unsettled(why) => CatalogError::Store(why),
                    error => error,
                });
            }
            // From here the repository is there: nothing is deleted or renamed back. Listed as
            // unavailable where it can't be served, in memory: a start opens it if it can.
            let title = settings.title.clone();
            let unavailable = |why: String| {
                tracing::error!(repository = %id, error = %why, "repository unavailable");
                self.unavailable
                    .write()
                    .insert(id.to_owned(), (why, title.clone()));
            };
            #[cfg(test)]
            let synced =
                tests::at_creation(tests::Step::Renamed).map_err(|error| error.to_string());
            #[cfg(not(test))]
            let synced = Ok(());
            let synced =
                synced.and_then(|()| crate::metadata::sync(root).map_err(|e| e.to_string()));
            if let Err(error) = synced {
                let why = format!(
                    "it isn't known whether repository '{id}' was created: {} couldn't be synced after its rename ({error}). The next start opens it if it is there",
                    root.display()
                );
                unavailable(why.clone());
                return Err(CatalogError::Unsettled(why));
            }
            #[cfg(test)]
            let opened =
                tests::at_creation(tests::Step::Synced).and_then(|()| self.start(id, settings));
            #[cfg(not(test))]
            let opened = self.start(id, settings);
            let repository = opened.map_err(|error| {
                let why = format!(
                    "repository '{id}' is created, but it can't be opened now: {error}. The next start opens it if it can; DELETE removes it"
                );
                unavailable(why.clone());
                CatalogError::Store(why)
            })?;
            self.others.write().insert(id.to_owned(), repository);
            return Ok(());
        }
        let repository = self.start(id, settings)?;
        self.others.write().insert(id.to_owned(), repository);
        Ok(())
    }

    /// The refusal of a creation of `id`, whose name repository `other` takes (`id` itself,
    /// or `id` in another case): [`CatalogError::Exists`] where `other` is `id` and open,
    /// else [`CatalogError::Conflict`], a state of the server. Open only as seen: the
    /// repository found among those that serve, its store serving. An id found nowhere (a
    /// failed change moving it to those that can't serve) is no evidence that it serves.
    fn taken_refusal(&self, id: &str, other: &str) -> CatalogError {
        let message = format!("repository '{other}' exists already");
        let open = match id {
            DEFAULT_REPOSITORY => self.default.pipeline.read().store().unavailable().is_none(),
            id => self.others.read().get(id).is_some_and(|repository| {
                repository.pipeline.read().store().unavailable().is_none()
            }),
        };
        match other == id && open {
            true => CatalogError::Exists(message),
            false => CatalogError::Conflict(message),
        }
    }

    /// Removes repository `id` and its data (one that didn't open too); the default
    /// repository stays. Its mark is made first (a failure before it is in place leaves the
    /// repository serving; one after it, or where that can't be read, takes it out of service
    /// and is no success); then it leaves the catalogue, its write path is retired, its own
    /// handle on the store is dropped, and its files are deleted, at once or, while requests in
    /// flight hold them, at a later start ([`Removal::Pending`]). On a read replica refused
    /// ([`CatalogError::Conflict`]) before anything is written or removed.
    pub fn delete(&self, id: &str) -> Result<Removal, CatalogError> {
        self.refuse_on_replica()?;
        if id == DEFAULT_REPOSITORY {
            return Err(CatalogError::Invalid(
                "the default repository can't be removed".to_owned(),
            ));
        }
        let _reservation = self.reserve(id)?;
        let repository = self.others.read().get(id).cloned();
        if repository.is_none() && !self.unavailable.read().contains_key(id) {
            return Err(CatalogError::NotFound(format!("no repository '{id}'")));
        }
        // Through its own handle: the repository's is dropped before the move.
        let lifecycle = repository.as_ref().map(|r| Arc::clone(&r.lifecycle));
        let _lifecycle = lifecycle.as_ref().map(|lifecycle| lifecycle.lock());
        // The mark is or may be in place, not known to survive a crash: no success, out of service.
        let written = self.root.as_ref().map(|root| removal::write_mark(root, id));
        if let Some(Err(error)) = &written
            && !error.renamed
        {
            return Err(CatalogError::Store(format!("removing '{id}': {error}")));
        }
        self.others.write().remove(id);
        let listed = self.unavailable.write().remove(id);
        // The store goes with the last request that holds it, and takes no more writes.
        if let Some(repository) = repository {
            repository.pipeline.read().retire_removed();
        }
        if let Some(Err(crate::metadata::WriteError { error, .. })) = written {
            let why = format!(
                "being removed, but its removal mark isn't known to be there and durable ({error}): a crash can lose the removal; DELETE it again once the folder can be read and synced"
            );
            self.unavailable
                .write()
                .insert(id.to_owned(), (why.clone(), listed.and_then(|(_, t)| t)));
            return Err(CatalogError::Store(why));
        }
        let Some(root) = &self.root else {
            return Ok(Removal::Reclaimed);
        };
        let answer = removal::reclaim(root, id);
        // One listed before whose directory still can't be moved stays listed, with why.
        if answer == Removal::Pending
            && let Some((_, title)) = listed
            && removal::present(&root.join(id)).unwrap_or(true)
        {
            let why = removal::unmovable(root, id);
            self.unavailable.write().insert(id.to_owned(), (why, title));
        }
        Ok(answer)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{existing, valid};
    use crate::removal::TRASH;

    type Hook = Box<dyn FnOnce()>;

    /// A test's step at a moment of a creation ([`at_creation`]): its error is that moment's.
    type CreationStep = Box<dyn FnOnce() -> Result<(), super::CatalogError>>;

    /// The moments of a creation on disk at which a test's step runs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Step {
        /// The repository is whole under its staging name; its error is the rename's.
        Rename,
        /// Just after the rename; its error is the sync's after it.
        Renamed,
        /// Just after that sync; its error is the open's under its own name.
        Synced,
    }

    thread_local! {
        /// What a test runs on the changing thread just before a change publishes its
        /// settings ([`super::Catalog::patch`]).
        static PUBLISHING: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
        /// The step a test runs at the next creation's moment of this kind, on this thread.
        static AT_CREATION: std::cell::RefCell<Option<(Step, CreationStep)>> =
            const { std::cell::RefCell::new(None) };
        /// Whether every lock of a folder of repositories on this thread fails, as on a full
        /// disk ([`super::lock_folder`]).
        static FOLDER_LOCK_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Lets every lock of a folder of repositories on this thread fail, or no longer.
    pub(crate) fn folder_lock_failing(fails: bool) {
        FOLDER_LOCK_FAILS.set(fails);
    }

    /// The error of a lock of a folder of repositories, where [`folder_lock_failing`] set one.
    pub(super) fn folder_lock_fails() -> Option<std::io::Error> {
        FOLDER_LOCK_FAILS
            .get()
            .then(|| std::io::Error::other("no space left on the disk (a test's)"))
    }

    /// Runs `run` once, on this thread, at the next creation's moment `step`.
    pub(crate) fn arm(step: Step, run: impl FnOnce() -> Result<(), super::CatalogError> + 'static) {
        AT_CREATION.set(Some((step, Box::new(run))));
    }

    /// The step [`arm`] set for `step`, run.
    pub(super) fn at_creation(step: Step) -> Result<(), super::CatalogError> {
        let armed = AT_CREATION.with_borrow_mut(|armed| match armed {
            Some((at, _)) if *at == step => armed.take(),
            _ => None,
        });
        armed.map_or(Ok(()), |(_, run)| run())
    }

    /// The hook [`PUBLISHING`] holds, if a test set one.
    pub(super) fn publishing() {
        if let Some(hook) = PUBLISHING.with(|hook| hook.borrow_mut().take()) {
            hook();
        }
    }

    /// Spec (`docs/ops/http-api.md`, GraphDB's repository calls: 409 only where an open
    /// repository has exactly the id): a creation refused for an id is `Exists` only where the
    /// repository of that id is seen serving; a repository that can't serve is a `Conflict`,
    /// also in the moment a failed change moves it from those that serve to those that don't
    /// (its store flagged, its id in neither list), and once it is moved.
    #[test]
    fn an_id_of_a_repository_that_cant_serve_is_a_conflict_not_existing() {
        use super::{CatalogError, RepositorySettings};
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let catalog = super::Catalog::open(
            store,
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
        )
        .unwrap();
        for id in ["made-by-rest", "made-by-rest-rules"] {
            catalog.create(id, RepositorySettings::default()).unwrap();
        }
        let exists = |id| matches!(catalog.taken_refusal(id, id), CatalogError::Exists(_));
        // A guard: a repository that serves exists.
        assert!(exists("made-by-rest-rules"));
        // A failed change flags its store, then moves it: between the two, in neither list.
        let failed = catalog.get("made-by-rest").unwrap();
        failed
            .pipeline
            .read()
            .store()
            .make_unavailable("a change failed".to_owned());
        assert!(catalog.others.write().remove("made-by-rest").is_some());
        assert!(!exists("made-by-rest"), "in the move");
        catalog.unavailable.write().insert(
            "made-by-rest".to_owned(),
            ("a change failed".to_owned(), None),
        );
        assert!(!exists("made-by-rest"), "moved");
    }

    /// A change of reasoning publishes its settings and its write path together:
    /// a reader, just before the change publishes its settings, sees the old
    /// reasoning beside the old settings, never the new write path beside the old settings.
    /// Red without the fix, which published the write path first.
    #[test]
    fn a_change_publishes_its_settings_and_its_reasoning_together() {
        use super::{DEFAULT_REPOSITORY, RepositorySettings};
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let catalog = super::Catalog::open(
            store,
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
        )
        .unwrap();
        let repository = catalog.get(DEFAULT_REPOSITORY).unwrap();
        let mode = || repository.pipeline.read().reasoner().mode_name();
        let before = (mode(), repository.settings.read().reasoning.clone());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (observer, record) = (repository.clone(), std::sync::Arc::clone(&seen));
        PUBLISHING.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let mode = observer.pipeline.read().reasoner().mode_name();
                let saved = observer.settings.read().reasoning.clone();
                *record.lock().unwrap() = Some((mode, saved));
            }))
        });
        let rdfs = RepositorySettings {
            reasoning: Some("rdfs".to_owned()),
            ..RepositorySettings::default()
        };
        catalog.change(DEFAULT_REPOSITORY, rdfs).unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            Some(before),
            "a reader just before the settings publish"
        );
        assert_eq!(
            (mode(), repository.settings.read().reasoning.clone()),
            ("rdfs", Some("rdfs".to_owned())),
            "after the change"
        );
    }

    /// Spec: a change of a repository's reasoning to `owl2-dl` publishes the new inferences
    /// under that mode: a reader between their publication and the settings' reads them so.
    #[test]
    fn a_change_to_owl2_dl_publishes_the_new_closure_under_it() {
        use super::{DEFAULT_REPOSITORY, RepositorySettings};
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let config =
            nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl);
        let reasoner = nrese_reasoner::ReasonerService::new(config);
        let catalog = super::Catalog::open(store, reasoner).unwrap();
        let repository = catalog.get(DEFAULT_REPOSITORY).unwrap();
        let store = std::sync::Arc::clone(repository.pipeline.read().store());
        assert!(!store.publication_report().dl_mode, "setup");
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let record = std::rc::Rc::clone(&seen);
        crate::service::hooks::AFTER_PUBLICATION.set(Some(Box::new(move || {
            record.set(Some(store.publication_report().dl_mode));
        })));
        let dl = RepositorySettings {
            reasoning: Some("owl2-dl".to_owned()),
            ..RepositorySettings::default()
        };
        catalog.change(DEFAULT_REPOSITORY, dl).unwrap();
        assert_eq!(seen.get(), Some(true));
    }

    fn on_disk(dir: &std::path::Path) -> super::Catalog {
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
        super::Catalog::open(
            store,
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
        )
        .unwrap()
    }

    /// A removal whose tombstone can't be removed (held or protected; a failed sync of the
    /// directory too) keeps the id taken: a repository created under it would be reclaimed
    /// by the next start, its acknowledged writes with it.
    /// After a start has removed the tombstone the id is free, and what is written to the new
    /// repository stays across restarts.
    #[test]
    fn an_id_whose_tombstone_stays_is_not_reused_until_a_start() {
        use super::{CatalogError, RepositorySettings};
        let dir = tempfile::tempdir().unwrap();
        let catalog = on_disk(dir.path());
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        // The fault stays on through the creation: on Windows the removal's rename fails first
        // (the store is still open), and the creation's own reclaim then reaches the tombstone.
        crate::metadata::tests::FAIL_REMOVE.set(true);
        let removal = catalog.delete("probe");
        let recreated = catalog.create("probe", RepositorySettings::default());
        crate::metadata::tests::FAIL_REMOVE.set(false);
        assert_eq!(removal.unwrap(), super::Removal::Pending);
        assert!(
            matches!(recreated, Err(CatalogError::Conflict(_))),
            "{recreated:?}"
        );
        drop(catalog);
        let catalog = on_disk(dir.path());
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        let pipeline = std::sync::Arc::clone(&*catalog.get("probe").unwrap().pipeline.read());
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(
                    "INSERT DATA { <urn:a> <urn:p> <urn:b> }",
                )),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .expect("acknowledged");
        drop(pipeline);
        drop(catalog);
        let catalog = on_disk(dir.path());
        let store = std::sync::Arc::clone(
            catalog
                .get("probe")
                .expect("the new repository is kept")
                .pipeline
                .read()
                .store(),
        );
        let answer = store
            .execute_query_str("ASK { <urn:a> <urn:p> <urn:b> }")
            .unwrap();
        assert!(String::from_utf8(answer.payload).unwrap().contains("true"));
    }

    /// A removal whose mark can't be made durable (the folder can't be synced) is no success:
    /// an error, never 204, though the mark is in place. Restarts while the folder still can't
    /// be synced clear nothing, and a creation of the id is refused (a crash could bring an
    /// unlinked mark back, and the next start would reclaim the new repository). Once the
    /// folder syncs, the id is reused, and what is written to it stays across restarts.
    #[test]
    fn an_id_is_reused_only_after_its_tombstones_removal_is_durable() {
        use super::{CatalogError, RepositorySettings};
        let dir = tempfile::tempdir().unwrap();
        let catalog = on_disk(dir.path());
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        // A start, the repositories' directory unsyncable, the default store's not: as in the
        // server, that store's inferences are in line before the catalogue opens.
        let start = || {
            crate::metadata::tests::FAIL_DIR_SYNC.set(false);
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap();
            let rules = nrese_reasoner::ReasonerConfig::default();
            store.settle_inferences(&rules).unwrap();
            crate::metadata::tests::FAIL_DIR_SYNC.set(true);
            super::Catalog::open(store, nrese_reasoner::ReasonerService::new(rules)).unwrap()
        };
        crate::metadata::tests::FAIL_DIR_SYNC.set(true);
        let removal = catalog.delete("probe");
        drop(catalog);
        // Two starts with the folder unsyncable: nothing in memory remembers the removal.
        drop(start());
        let catalog = start();
        let recreated = catalog.create("probe", RepositorySettings::default());
        crate::metadata::tests::FAIL_DIR_SYNC.set(false);
        assert!(
            matches!(&removal, Err(CatalogError::Store(why)) if why.contains("isn't known to be there and durable")),
            "{removal:?}"
        );
        let root = dir.path().join("repositories");
        assert!(
            root.join("~deleted-probe").exists(),
            "a mark cleared unsynced"
        );
        // Refused by the barrier itself (not by a later write the fault also fails), before
        // anything is made.
        assert!(
            matches!(&recreated, Err(CatalogError::Store(why)) if why.contains("until the directory can be synced")),
            "{recreated:?}"
        );
        assert!(!root.join("probe").exists(), "nothing made");
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        let pipeline = std::sync::Arc::clone(&*catalog.get("probe").unwrap().pipeline.read());
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(
                    "INSERT DATA { <urn:a> <urn:p> <urn:b> }",
                )),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .expect("acknowledged");
        drop(pipeline);
        drop(catalog);
        let catalog = on_disk(dir.path());
        let store = std::sync::Arc::clone(
            catalog
                .get("probe")
                .expect("the new repository is kept")
                .pipeline
                .read()
                .store(),
        );
        let answer = store
            .execute_query_str("ASK { <urn:a> <urn:p> <urn:b> }")
            .unwrap();
        assert!(String::from_utf8(answer.payload).unwrap().contains("true"));
    }

    /// A removal whose mark is unlinked after the move was made durable, but whose unlink can't
    /// be (only that sync fails): the mark is gone from sight, and a crash could bring it back.
    /// Restarts while the folder can't be synced refuse a creation of the id before anything is
    /// made, though they see no mark; once the folder syncs, the id is reused.
    #[test]
    fn an_unlinked_mark_not_yet_durable_keeps_the_id() {
        use super::{CatalogError, RepositorySettings};
        let dir = tempfile::tempdir().unwrap();
        let catalog = on_disk(dir.path());
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        crate::metadata::tests::FAIL_SYNC_AFTER_REMOVE.set(true);
        let removal = catalog.delete("probe");
        crate::metadata::tests::FAIL_SYNC_AFTER_REMOVE.set(false);
        let root = dir.path().join("repositories");
        assert!(
            !root.join("~deleted-probe").exists() && !root.join("probe").exists(),
            "the premise: moved, and the mark unlinked"
        );
        assert_eq!(removal.unwrap(), super::Removal::Pending);
        drop(catalog);
        // A start, the repositories' directory unsyncable, the default store's not: as in the
        // server, that store's inferences are in line before the catalogue opens.
        let start = || {
            crate::metadata::tests::FAIL_DIR_SYNC.set(false);
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap();
            let rules = nrese_reasoner::ReasonerConfig::default();
            store.settle_inferences(&rules).unwrap();
            crate::metadata::tests::FAIL_DIR_SYNC.set(true);
            super::Catalog::open(store, nrese_reasoner::ReasonerService::new(rules)).unwrap()
        };
        // Two starts with the folder unsyncable: neither sees a mark.
        drop(start());
        let catalog = start();
        let recreated = catalog.create("probe", RepositorySettings::default());
        crate::metadata::tests::FAIL_DIR_SYNC.set(false);
        assert!(
            matches!(&recreated, Err(CatalogError::Store(why)) if why.contains("until the directory can be synced")),
            "{recreated:?}"
        );
        assert!(!root.join("probe").exists(), "made before the barrier");
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
    }

    /// A repository whose store became unavailable after it opened (here: namespaces written
    /// but not made durable) is unavailable wherever the catalogue is asked: not served,
    /// not listed as serving, listed unavailable with why.
    #[test]
    fn a_repository_whose_store_became_unavailable_is_not_served() {
        use super::RepositorySettings;
        let dir = tempfile::tempdir().unwrap();
        let catalog = on_disk(dir.path());
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        let store = std::sync::Arc::clone(catalog.get("probe").unwrap().pipeline.read().store());
        crate::metadata::tests::FAIL_DIR_SYNC.set(true);
        let written = store.namespaces().set("ex", "http://example.com/");
        crate::metadata::tests::FAIL_DIR_SYNC.set(false);
        assert!(written.is_err());
        assert!(catalog.get("probe").is_none(), "served");
        assert!(catalog.list().is_empty(), "listed as serving");
        let why = catalog.unavailable("probe").expect("unavailable");
        assert!(why.contains("restart"), "{why}");
        assert_eq!(catalog.unavailable_list().len(), 1);
    }

    /// A change whose settings file is in place but not made durable (the directory sync
    /// after the rename failed) leaves the repository unavailable until a restart: the
    /// error doesn't mean "as before", nor "as after".
    #[test]
    fn settings_written_but_not_durable_make_the_repository_unavailable() {
        use super::{Catalog, RepositorySettings};
        let dir = tempfile::tempdir().unwrap();
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap();
        let catalog = Catalog::open(
            store,
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
        )
        .unwrap();
        catalog
            .create("probe", RepositorySettings::default())
            .unwrap();
        let titled = RepositorySettings {
            title: Some("renamed".to_owned()),
            ..RepositorySettings::default()
        };
        crate::metadata::tests::FAIL_DIR_SYNC.set(true);
        let result = catalog.change("probe", titled);
        crate::metadata::tests::FAIL_DIR_SYNC.set(false);
        assert!(result.is_err());
        assert!(catalog.get("probe").is_none(), "served as if unchanged");
        let why = catalog.unavailable("probe").expect("unavailable");
        assert!(
            why.contains("repository.json") && why.contains("restart"),
            "{why}"
        );
    }

    /// A title change whose settings file is in place but not made durable lists the
    /// repository as unavailable with the title it had (the change wasn't accepted); the
    /// next start applies the written file, so the listing then gives the written title.
    #[test]
    fn an_undurable_title_change_lists_the_accepted_title_until_a_start_applies_the_written_one() {
        use super::RepositorySettings;
        let dir = tempfile::tempdir().unwrap();
        let titled = |title: &str| RepositorySettings {
            title: Some(title.to_owned()),
            ..RepositorySettings::default()
        };
        let catalog = on_disk(dir.path());
        catalog.create("probe", titled("Accepted")).unwrap();
        crate::metadata::tests::FAIL_DIR_SYNC.set(true);
        let result = catalog.change("probe", titled("Written"));
        crate::metadata::tests::FAIL_DIR_SYNC.set(false);
        assert!(result.is_err());
        let listed: Vec<(String, Option<String>)> = catalog
            .unavailable_list()
            .into_iter()
            .map(|(id, _, title)| (id, title))
            .collect();
        assert_eq!(listed, [("probe".to_owned(), Some("Accepted".to_owned()))]);
        drop(catalog);
        let catalog = on_disk(dir.path());
        assert_eq!(
            catalog.list(),
            [("probe".to_owned(), Some("Written".to_owned()))]
        );
        assert!(catalog.unavailable_list().is_empty());
    }

    /// `a sameAs b . a a Dog . Dog subClassOf Animal`.
    const SAME_DOG: &str = "INSERT DATA { <http://example.com/a> <http://www.w3.org/2002/07/owl#sameAs> \
                            <http://example.com/b> . <http://example.com/a> a <http://example.com/Dog> . \
                            <http://example.com/Dog> <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
                            <http://example.com/Animal> }";
    const ANIMALS: &str = "SELECT ?x WHERE { ?x a <http://example.com/Animal> } ORDER BY ?x";

    /// A store in `dir` under `reasoner.equality = "compact"`.
    fn compact_store(dir: &std::path::Path) -> crate::StoreService {
        crate::StoreService::new(crate::StoreConfig {
            equality_by_representatives: true,
            equality_compact: true,
            ..crate::StoreConfig::on_disk(dir)
        })
        .unwrap()
    }

    fn commit(pipeline: &crate::MutationPipeline, update: &str) {
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(update)),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .expect("acknowledged");
    }

    fn animals(store: &crate::StoreService) -> String {
        String::from_utf8(store.execute_query_str(ANIMALS).unwrap().payload).unwrap()
    }

    /// A change of reasoning that fails before the new inferences are published leaves the
    /// repository with its old reasoning, answering as that reasoning does: from RDFS to
    /// RDFS-Plus over an `owl:sameAs`, a compact store's RDFS answers, not RDFS-Plus's. The
    /// publication fails where the log's new segment is made durable (a fault point).
    #[test]
    fn a_failed_change_of_reasoning_answers_as_the_old_reasoning() {
        use super::{Catalog, DEFAULT_REPOSITORY, RepositorySettings};
        let dir = tempfile::tempdir().unwrap();
        let catalog = Catalog::open(
            compact_store(dir.path()),
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
        )
        .unwrap();
        let reasoning = |mode: &str| RepositorySettings {
            reasoning: Some(mode.to_owned()),
            ..RepositorySettings::default()
        };
        catalog
            .change(DEFAULT_REPOSITORY, reasoning("rdfs"))
            .unwrap();
        let repository = catalog.get(DEFAULT_REPOSITORY).unwrap();
        let pipeline = std::sync::Arc::clone(&*repository.pipeline.read());
        // A record in the log's segment: the publication starts a new one.
        commit(&pipeline, SAME_DOG);
        let store = std::sync::Arc::clone(pipeline.store());
        drop(pipeline);
        let rdfs = animals(&store);
        nrese_engine::fault_points::fail_dir_sync_of(Some((
            &dir.path().join("wal"),
            std::io::ErrorKind::Other,
        )));
        let changed = catalog.change(DEFAULT_REPOSITORY, reasoning("rdfs-plus"));
        nrese_engine::fault_points::fail_dir_sync_of(None);
        let mode = repository.pipeline.read().reasoner().mode_name();
        let got = animals(&store);
        println!(
            "CASE a catalog repository: the change {} | reasoning {mode} | certificate {:?} | RDFS {rdfs} | now {got}",
            changed
                .as_ref()
                .map_or_else(|e| format!("refused ({e})"), |()| "made".to_owned()),
            store.reasoning_state().map(|state| state.ruleset),
        );
        assert!(changed.is_err(), "the change wasn't refused");
        assert_eq!(mode, "rdfs", "the old reasoning isn't the repository's");
        assert_eq!(got, rdfs, "the old reasoning's answers");
        let restored = std::sync::Arc::clone(&*repository.pipeline.read());
        let before = restored.write_program_metrics();
        let refused = restored.execute_update_str(SAME_DOG);
        let after = restored.write_program_metrics();
        println!(
            "poisoned WAL, write program before and after the refusal: {before:?} -> {after:?}"
        );
        assert_eq!([before, after], [(1, 0, 0); 2]);
        assert!(
            matches!(
                &refused,
                Err(crate::MutationError::Store {
                    source: crate::StoreError::Engine(nrese_engine::EngineError::WalPoisoned),
                    ..
                })
            ),
            "{refused:?}"
        );
        drop((restored, repository, store, catalog));

        let catalog = Catalog::open(
            compact_store(dir.path()),
            nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
        )
        .unwrap();
        let repository = catalog.get(DEFAULT_REPOSITORY).unwrap();
        let reopened = repository.pipeline.read();
        assert_eq!(
            animals(reopened.store()),
            rdfs,
            "the reopened store uses the old rules"
        );
        commit(&reopened, SAME_DOG);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let (phase, builds, commit_groundings) = reopened.write_program_metrics();
            assert_ne!(phase, 3, "the reopened writer's preparation failed");
            assert!(builds <= 1, "the reopened writer retried preparation");
            assert_eq!(commit_groundings, 0);
            if (phase, builds) == (2, 1) {
                break;
            }
            assert!(std::time::Instant::now() < until, "restored write program");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            animals(reopened.store()),
            rdfs,
            "the reopened writer uses the old rules"
        );
    }

    /// The same failure in a store whose reasoning is configured, not changed (the server's
    /// one repository: its start and its rematerialise route recompute under the configured
    /// rules): it keeps its old inferences under the configured rules, uncertified, and
    /// answers only what those rules entail. A compact store reasoned under RDFS, then
    /// rematerialised under RDFS-Plus.
    #[test]
    fn a_failed_rematerialisation_answers_only_what_the_configured_rules_entail() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(compact_store(&dir.path().join("store")));
        let pipeline = |mode| {
            crate::MutationPipeline::new(
                std::sync::Arc::clone(&store),
                std::sync::Arc::new(nrese_reasoner::ReasonerService::new(
                    nrese_reasoner::ReasonerConfig::for_mode(mode),
                )),
            )
        };
        commit(&pipeline(nrese_reasoner::ReasoningMode::Rdfs), SAME_DOG);
        let configured = pipeline(nrese_reasoner::ReasoningMode::RdfsPlus);
        let program = configured
            .reasoner()
            .config()
            .materialised_program()
            .unwrap();
        // What the configured rules entail, from a store of its own.
        let want = {
            let dir = tempfile::tempdir().unwrap();
            let own = std::sync::Arc::new(compact_store(dir.path()));
            commit(
                &crate::MutationPipeline::new(
                    std::sync::Arc::clone(&own),
                    std::sync::Arc::clone(configured.reasoner()),
                ),
                SAME_DOG,
            );
            animals(&own)
        };
        nrese_engine::fault_points::fail_dir_sync_of(Some((
            &dir.path().join("store").join("wal"),
            std::io::ErrorKind::Other,
        )));
        let rematerialised = store.rematerialise(&program);
        nrese_engine::fault_points::fail_dir_sync_of(None);
        let got = animals(&store);
        let rows = |json: &str| {
            json.match_indices("\"value\":\"")
                .map(|(at, _)| {
                    json[at + 9..]
                        .split('"')
                        .next()
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        let extra: Vec<String> = rows(&got)
            .into_iter()
            .filter(|row| !rows(&want).contains(row))
            .collect();
        println!(
            "CASE a single repository: the rematerialisation {} | certificate {:?} | RDFS-Plus {want} | now {got}",
            rematerialised
                .as_ref()
                .map_or_else(|e| format!("refused ({e})"), |_| "made".to_owned()),
            store.reasoning_state().map(|state| state.ruleset),
        );
        assert!(
            rematerialised.is_err(),
            "the rematerialisation wasn't refused"
        );
        assert_eq!(
            store.reasoning_state().map(|s| s.ruleset),
            Some("rdfs".to_owned())
        );
        assert!(!store.reasoning_is_current(&program));
        assert!(
            extra.is_empty(),
            "answers the configured rules don't entail: {extra:?}"
        );
    }

    #[test]
    fn repository_ids() {
        assert!(valid("bench"));
        assert!(valid("my-repo_2.v1"));
        assert!(!valid(""));
        assert!(!valid(".."));
        assert!(!valid("a/b"));
        assert!(!valid(&"x".repeat(65)));
        // Hidden, trailing dots, device names (any case, with an extension).
        assert!(!valid(".trash-a-0"));
        assert!(!valid("repo."));
        for device in ["CON", "nul", "Aux.db", "com1", "LPT9.x"] {
            assert!(!valid(device), "{device}");
        }
        assert!(valid("console") && valid("com10") && valid("nullable"));
    }

    /// Repositories created before the rule above are opened (the main-store fixture
    /// has `.staging` and `.trash-kept`), and no repository's directory looks like trash.
    #[test]
    fn earlier_repository_ids_are_kept() {
        for id in [".staging", ".trash-kept", "repo.", "con", "my-repo_2.v1"] {
            assert!(existing(id), "{id}");
        }
        for id in ["", ".", "..", "a/b", "~x"] {
            assert!(!existing(id), "{id}");
        }
        assert!(!existing(&format!("{TRASH}a-0")));
    }
}
