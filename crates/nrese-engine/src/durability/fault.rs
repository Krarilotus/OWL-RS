//! Test-only fault points: each makes one durable step fail, on this thread only, so that
//! tests running in parallel don't see each other's faults.

use std::cell::{Cell, RefCell};
use std::thread::LocalKey;

/// A reader of a snapshot ([`IMAGE_READER`]).
pub(crate) type Reader = Box<dyn FnMut(&crate::Snapshot)>;
type Tail = Box<dyn FnOnce() -> crate::EngineResult<()>>;
type Told = Box<dyn FnOnce(u64)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckpointCut {
    Fenced,
    PartialPrefix,
    PrefixFlushed,
    BeforePrefixMap,
    BeforeAppend,
    BeforeFileSync,
    BeforeRename,
    BeforeNote,
}

type CheckpointHook = Box<dyn FnMut(CheckpointCut) -> crate::EngineResult<()>>;

thread_local! {
    pub(crate) static CHECKPOINT_CUT: RefCell<Option<CheckpointHook>> = const { RefCell::new(None) };
    /// Runs after a commit publishes and releases the WAL and compaction slots.
    pub(crate) static COMMIT_TAIL: RefCell<Option<Tail>> = const { RefCell::new(None) };
    /// See [`after_outcome`].
    pub(crate) static AFTER_OUTCOME: RefCell<Option<Told>> = const { RefCell::new(None) };
    /// [`Wal::rotate`](super::wal::Wal::rotate) fails before it changes anything.
    pub(crate) static FAIL_ROTATE: Cell<bool> = const { Cell::new(false) };
    /// A checkpoint's directory sync fails after its rename.
    pub(crate) static FAIL_DIR_SYNC: Cell<bool> = const { Cell::new(false) };
    /// A new WAL segment's directory sync fails after its rename.
    pub(crate) static FAIL_SEGMENT_PLACED: Cell<bool> = const { Cell::new(false) };
    /// Mapping a checkpoint just written fails.
    pub(crate) static FAIL_MAP: Cell<bool> = const { Cell::new(false) };
    /// A version's install panics at its entry, before the current version changes, with
    /// [`VERSION_INSTALL_PANIC`] (taken once).
    pub(crate) static PANIC_AT_VERSION_INSTALL: Cell<bool> = const { Cell::new(false) };
    /// A commit's publish closure panics as it builds the version, its record already in the
    /// log, with [`COMMIT_PUBLISH_PANIC`] (taken once).
    pub(crate) static PANIC_IN_COMMIT_PUBLISH: Cell<bool> = const { Cell::new(false) };
    /// Syncing `wal-cut/` after a copy is placed (or found) fails.
    pub(crate) static FAIL_CUT_DIR_SYNC: Cell<bool> = const { Cell::new(false) };
    /// The wall clock, microseconds since 1970, as commits on this thread read it.
    pub(crate) static CLOCK: Cell<Option<u64>> = const { Cell::new(None) };
    /// What `CLOCK` reads once a checkpoint's parts are written, before its commit time:
    /// the time a long checkpoint write took.
    pub(crate) static CLOCK_AT_TRAILER: Cell<Option<u64>> = const { Cell::new(None) };
    /// What `CLOCK` reads once a transaction's record is about to be written to the log,
    /// its preparation (runs, a layout conversion, a rotation) done: the time that took.
    pub(crate) static CLOCK_AT_APPEND: Cell<Option<u64>> = const { Cell::new(None) };
    /// The files this thread synced through `durability::place`, in order.
    pub(crate) static SYNCED: std::cell::RefCell<Vec<std::path::PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// A commit record's write to the log fails, after its note ([`crate::Transaction::note_commit`]).
    pub(crate) static FAIL_RECORD_WRITE: Cell<bool> = const { Cell::new(false) };
    /// A file sync through `durability::place` fails.
    pub(crate) static FAIL_FILE_SYNC: Cell<bool> = const { Cell::new(false) };
    /// The sync of this directory through `durability::place` fails, with this kind of error.
    pub(crate) static FAIL_DIR_SYNC_OF: std::cell::RefCell<
        Option<(std::path::PathBuf, std::io::ErrorKind)>,
    > = const { std::cell::RefCell::new(None) };
    /// Called with each directory `durability::place` syncs, before the sync: what a test
    /// sees at that moment.
    pub(crate) static ON_DIR_SYNC: std::cell::RefCell<Option<DirSyncHook>> =
        const { std::cell::RefCell::new(None) };
    /// Reads a durable bulk load's checkpoint image before the checkpoint is written, as a
    /// reader of it would.
    pub(crate) static IMAGE_READER: RefCell<Option<Reader>> = const { RefCell::new(None) };
    /// How many name resolutions `durability::place` began on this thread (a path's walk, or a
    /// file's links read).
    pub(crate) static RESOLUTIONS: Cell<usize> = const { Cell::new(0) };
    /// A name resolution through `durability::place` fails before it reads anything.
    pub(crate) static FAIL_RESOLUTION: Cell<bool> = const { Cell::new(false) };
}

/// Panics where a test asked for it, before a version is put in.
pub(crate) fn version_install() {
    if PANIC_AT_VERSION_INSTALL.replace(false) {
        panic!("{VERSION_INSTALL_PANIC}");
    }
}

/// Runs what a test set for the moment a step's cell says "installed", its locks still held.
pub(crate) fn after_outcome(revision: u64) {
    if let Some(hook) = AFTER_OUTCOME.take() {
        hook(revision);
    }
}

pub(crate) fn checkpoint_cut(cut: CheckpointCut) -> crate::EngineResult<()> {
    CHECKPOINT_CUT.with_borrow_mut(|hook| match hook {
        Some(hook) => hook(cut),
        None => Ok(()),
    })
}

/// Counts a name resolution, and fails it where [`FAIL_RESOLUTION`] is set.
pub(crate) fn resolution() -> std::io::Result<()> {
    RESOLUTIONS.set(RESOLUTIONS.get() + 1);
    match FAIL_RESOLUTION.get() {
        true => Err(std::io::Error::other("injected: a name's resolution")),
        false => Ok(()),
    }
}

/// What [`PANIC_AT_VERSION_INSTALL`]'s panic says.
pub(crate) const VERSION_INSTALL_PANIC: &str = "a test's panic as a version is installed";

/// What [`PANIC_IN_COMMIT_PUBLISH`]'s panic says.
pub(crate) const COMMIT_PUBLISH_PANIC: &str = "a test's panic as a commit's version is built";

/// What [`ON_DIR_SYNC`] calls.
pub(crate) type DirSyncHook = Box<dyn FnMut(&std::path::Path)>;

/// Whether `a` and `b` name the same directory: the same spelling, or the same canonical path
/// (a sync reaching it through a link or a junction, DUR-4, spells it as the link's target).
pub(crate) fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(a), Ok(b)) if a == b
        )
}

/// An error if `point` is set on this thread.
pub(crate) fn check(point: &'static LocalKey<Cell<bool>>, what: &str) -> std::io::Result<()> {
    match point.get() {
        true => Err(std::io::Error::other(format!("{what} failed (a test's)"))),
        false => Ok(()),
    }
}
