//! The engine façade (E3/E4): MVCC snapshots, a single writer slot, durability, and
//! background maintenance.
//!
//! Concurrency model:
//! - `Versions::current` holds the latest committed `Version`. A [`Snapshot`] clones that
//!   `Arc` under a read lock held for nanoseconds and afterwards touches no shared state except
//!   the append-only dictionary. Readers are never blocked by an open transaction.
//! - A version holds two index stacks (ADR-0003, roadmap E6): *asserted* statements and
//!   *inferred* ones. They are disjoint, committed together under one revision, and read
//!   through a [`ReadModel`]. The engine stores inferences; deriving them is the reasoner's job.
//! - One [`Transaction`] at a time holds the writer slot. A commit builds its run without any
//!   lock, appends the WAL record (durable mode) and swaps `current` under a short write lock.
//!   The WAL mutex is held across append and publish, so a checkpoint that snapshots under the
//!   WAL mutex sees exactly the logged revisions.
//! - Compaction merges one window at a time (the merge claim, `Versions::claim`) without
//!   any slot, and publishes under the compaction slot where the window's runs are still
//!   there. Commits only append runs; holders of the compaction slot replace them (a
//!   merge's publication, a conversion to the quad layout, a mapped checkpoint, a load's
//!   install), and keep it only for serial work. Small windows are merged inside the
//!   commit; larger ones, and checkpoints, go to the background worker.
//! - Slots and Rayon (SYN-22): the holders of the writer and checkpoint slots run parallel
//!   work on their caller's pool, so a Rayon pool thread never waits for either slot: it
//!   takes one only if free, and is refused otherwise ([`EngineError::SlotBusy`]; the
//!   infallible writer forms panic, naming their `try_` form). No holder of the compaction
//!   slot runs parallel work, so anyone may wait for it. Order: writer, checkpoint,
//!   compaction, WAL, the current version; all before any dictionary lock.

mod bulk;
pub mod characteristic;
#[cfg(test)]
mod compaction_memory_tests;
mod corpora;
mod equality;
#[cfg(test)]
mod lock_tests;
#[cfg(test)]
mod maintenance_tests;
mod outcome;
#[cfg(test)]
mod own_state_tests;
mod pending_traits;
mod private;
mod replication;
#[cfg(test)]
mod shared_state_tests;
mod snapshot;
#[cfg(test)]
mod speculative_tests;
pub(crate) mod spill;
mod statistics;
mod transaction;
mod watched;
#[cfg(test)]
mod watched_tests;
mod writer;

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nrese_exec::terminal::{Terminal, terminal};
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};

use crate::durability::codec::CommitRecord;
use crate::durability::{DurabilityConfig, Durable, checkpoint};
use crate::error::{EngineError, EngineResult};
use crate::index::compaction::{Build, merge_runs_within};
use crate::index::run::Run;
use crate::index::{CompactionPolicy, IndexVersion, Layout};
use crate::quad::{EncodedQuad, EncodedTriple};
use crate::term::{Dictionary, DictionaryStats, TermId};

pub use bulk::{BulkLoad, BulkMode, Prepared, Rematerialisation};
pub use corpora::{CorpusTuning, DEFAULT_READER_CORPUS_BYTES, TextCorpusStats};
pub use equality::Classes as EqualityClasses;
pub use outcome::{Outcome, OutcomeCell};
pub(crate) use outcome::{Told, say};
pub use pending_traits::{PendingView, PendingWrite};
pub use private::PrivateTransaction;
pub use replication::{Applied, LogBatch, LogCounts, LogExpectation};
pub use snapshot::{
    Admission, Count, CountedSnapshot, GroupCounts, HeavyGroups, InferredMask, InferredSubset,
    OwnState, ProbeCursor, ScanColumns, SearchRefused, Seek, SharedState, Snapshot,
    SnapshotIdentity, TextScope,
};
pub use transaction::{CommitSummary, Transaction};
pub use watched::WatchedRef;
pub(crate) use watched::{Version, Watch};
pub use writer::{CommitNote, Finished, NoteError, RecordWriter, WriterHeld};

/// `slot` (the writer or checkpoint slot, `name`d), taken if free; otherwise waited for off
/// the Rayon pool, and refused on a pool thread ([`EngineError::SlotBusy`]). Its holder runs
/// parallel work on its caller's pool with the slot held: a pool thread waiting for the slot
/// may be what that work needs, or may have that work under it on its own stack.
fn admit<'s>(slot: &'s Mutex<()>, name: &'static str) -> EngineResult<MutexGuard<'s, ()>> {
    if let Some(held) = slot.try_lock() {
        return Ok(held);
    }
    match rayon::current_thread_index() {
        Some(_) => Err(EngineError::SlotBusy(name)),
        None => Ok(slot.lock()),
    }
}

/// The infallible writer forms' answer to a Rayon pool thread that finds the writer slot
/// held, where waiting could hang the process.
#[cold]
fn on_the_pool(instead: &str) -> ! {
    panic!(
        "a Rayon pool thread asked for the engine's writer slot while it is held; waiting \
         could hang (the holder's parallel work may need this thread): use Engine::{instead}"
    )
}

/// The infallible writer forms' answer to a refusal: a read replica's
/// ([`EngineError::ReplicaWrite`], the caller's error), a poisoned log's, or the pool's
/// ([`on_the_pool`]).
#[cold]
fn refused(error: EngineError, instead: &str) -> ! {
    match error {
        EngineError::ReplicaWrite | EngineError::WalPoisoned => {
            panic!("{error}: use Engine::{instead}")
        }
        _ => on_the_pool(instead),
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub compaction: CompactionPolicy,
    /// Run large compactions and automatic checkpoints on a background thread. When
    /// `false`, every commit compacts fully inline and checkpoints happen only through
    /// [`Engine::checkpoint`] (deterministic; meant for tests and tools).
    pub background_maintenance: bool,
    /// Used by [`Engine::open`] only.
    pub durability: DurabilityConfig,
    /// The process's memory root, which the scratch of every checkpoint the engine writes
    /// (its own, images, bulk loads') is charged within before it is allocated: one more
    /// can't spend what queries or another store's checkpoint hold. `None`: no limit.
    pub admission: Option<Arc<nrese_exec::SharedBudget>>,
    /// The deepest a triple term this engine stores may nest: at most
    /// [`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`], the default; a store's setting may only lower it.
    pub max_triple_term_depth: usize,
    /// A read replica's engine: its content comes only from its primary's log
    /// ([`Engine::apply_log`]). Local content is refused ([`EngineError::ReplicaWrite`]): a
    /// writer, a commit, a bulk load, a rematerialisation and new system vocabulary.
    pub replica: bool,
    /// `budgets.compaction_memory`: what a merge of runs may hold beside the run it builds,
    /// by a conservative planning bound computed before the merge, the open's replay included.
    /// `None`: unbounded, as before it existed. It never refuses or delays a merge: below its
    /// floor a merge builds one order at a time, counted in
    /// [`EngineStats::compactions_below_floor`].
    pub compaction_memory: Option<u64>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            compaction: CompactionPolicy::default(),
            background_maintenance: true,
            durability: DurabilityConfig::default(),
            admission: None,
            max_triple_term_depth: nrese_rdf::MAX_TRIPLE_TERM_DEPTH,
            replica: false,
            compaction_memory: None,
        }
    }
}

/// An image [`Engine::write_image`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub path: std::path::PathBuf,
    pub revision: u64,
    pub quads: u64,
    pub inferred: u64,
    /// The written version's reading ([`Engine::equality`]): `Some` where its rows are
    /// stored over representatives. For the store to read; the image doesn't hold it.
    pub equality: Option<TermId>,
}

/// Point-in-time engine statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStats {
    pub revision: u64,
    /// Asserted quads.
    pub quads: u64,
    /// Inferred quads (all in the default graph; disjoint from the asserted ones).
    pub inferred: u64,
    /// Runs of both stacks.
    pub runs: usize,
    /// Index memory of both stacks on the heap: the latest version's own runs, and every
    /// quad-layout form of a default-graph run alive (shared by pending versions over a base
    /// that hasn't the quad layout yet, published or not), each once (DUR-6). Array payload,
    /// not run boxes; older versions held by snapshots aren't counted.
    pub index_bytes: u64,
    /// Index data of both stacks used in place from a mapped checkpoint.
    pub index_mapped_bytes: u64,
    pub dictionary: DictionaryStats,
    /// Bytes logged since the last checkpoint (0 in memory): what a restart replays.
    pub wal_bytes_since_checkpoint: u64,
    /// Merges of runs published since the engine started.
    pub compactions: u64,
    /// Checkpoints written since the engine started (bulk loads write one each).
    pub checkpoints: u64,
    /// `budgets.compaction_memory` ([`EngineConfig::compaction_memory`]).
    pub compaction_memory: Option<u64>,
    /// Merges since the engine started (in a commit, in the background or by
    /// [`Engine::compact`]) that found [`Self::compaction_memory`] below their floor: what
    /// one order needs by a conservative planning bound. Each built one order at a time.
    /// The open's replay doesn't count here: it writes a warning line instead.
    pub compactions_below_floor: u64,
    /// The floor of the latest of those merges, in bytes; `u64::MAX` where it was too large
    /// to state, 0 while there is none.
    pub compaction_floor_bytes: u64,
}

/// Which statements a read sees. GraphDB calls them explicit and implicit statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReadModel {
    /// Asserted and inferred statements (the default).
    #[default]
    Materialised,
    /// Asserted (explicit) statements only.
    Asserted,
    /// Inferred (implicit) statements only.
    Inferred,
}

impl ReadModel {
    pub(crate) fn includes(self, stack: Stack) -> bool {
        matches!(
            (self, stack),
            (Self::Materialised, _)
                | (Self::Asserted, Stack::Asserted)
                | (Self::Inferred, Stack::Inferred)
        )
    }
}

/// The two index stacks of a version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stack {
    Asserted,
    Inferred,
}

impl Stack {
    pub(crate) const ALL: [Self; 2] = [Self::Asserted, Self::Inferred];

    /// The read model that sees exactly this stack.
    pub(crate) const fn model(self) -> ReadModel {
        match self {
            Self::Asserted => ReadModel::Asserted,
            Self::Inferred => ReadModel::Inferred,
        }
    }
}

impl CommitRecord {
    /// The runs this record adds to the asserted stack, of `asserted` layout, and to the
    /// inferred stack. Shared by commit and WAL replay, so both build identical versions.
    pub(crate) fn runs(&self, asserted: Layout) -> [Run; 2] {
        let in_default_graph = |triples: &[EncodedTriple]| -> Vec<EncodedQuad> {
            triples.iter().map(|t| t.in_default_graph()).collect()
        };
        [
            Run::from_commit(asserted, &self.inserts, &self.deletes),
            Run::from_commit(
                Layout::DefaultGraph,
                &in_default_graph(&self.inferred_inserts),
                &in_default_graph(&self.inferred_deletes),
            ),
        ]
    }

    /// The statements the asserted and the inferred stack hold after this record, where they
    /// held `held` before; `None` where it deletes more than there is.
    pub(crate) fn counts_after(&self, [asserted, inferred]: [u64; 2]) -> Option<[u64; 2]> {
        Some([
            asserted
                .checked_add(self.inserts.len() as u64)?
                .checked_sub(self.deletes.len() as u64)?,
            inferred
                .checked_add(self.inferred_inserts.len() as u64)?
                .checked_sub(self.inferred_deletes.len() as u64)?,
        ])
    }

    /// Whether the record puts a quad in a named graph: then a default-graph asserted stack
    /// turns into a quad stack ([`IndexVersion::with_quads_layout`]).
    pub(crate) fn names_a_graph(&self) -> bool {
        Layout::holding(&self.inserts) == Layout::Quads
            || Layout::holding(&self.deletes) == Layout::Quads
    }
}

/// The stacks and metadata passed to the version constructor.
#[derive(Debug)]
pub(crate) struct VersionData {
    pub(crate) asserted: IndexVersion,
    pub(crate) inferred: IndexVersion,
    pub(crate) revision: u64,
    /// A time no commit in it was made after, microseconds since 1970: the latest of its
    /// commits' ([`commit_time`](crate::durability::commit_time),
    /// [`later`](crate::durability::later)); 0 for revision 0. `None` where that isn't known:
    /// recovered from a format 11 checkpoint or an untimed log record, and kept until a bulk
    /// replacement holds nothing from before. Checkpoints keep it (format 12).
    pub(crate) committed_micros: Option<u64>,
    /// Dictionary entries visible to this version; newer terms are hidden from lookups.
    pub(crate) dictionary_len: u64,
    /// Its `owl:sameAs` classes, once a read needs them ([`equality`]).
    pub(crate) equality: Arc<equality::EqualityCell>,
    /// How its inferred stack is read: `Some(sameAs)` where it holds the closure over one
    /// representative per `owl:sameAs` class (each other identity stored as `identity sameAs
    /// representative`), so that the default graph is read expanded to every identity; `None`
    /// reads the stacks as stored. Part of what is installed: a stack and its reading are
    /// published together, and only the holder of the writer slot changes it (a commit,
    /// [`Transaction::install`], a rematerialisation's `finish_held`). No default:
    /// each construction chooses; a layout-only change keeps its source's.
    pub(crate) reading: Option<TermId>,
    /// What its statements are: kept where only their layout changes (compaction, a
    /// checkpoint mapped), new for any other version ([`Content`]).
    pub(crate) content: Content,
    /// What its asserted statements are ([`AssertedIdentity`]): new wherever the asserted
    /// stack is built or changed (a commit with asserted changes, a bulk publication,
    /// recovery and open, a transaction's pending state), kept wherever only the inferred
    /// stack, the layout or the view changes. Each construction chooses.
    pub(crate) asserted_content: AssertedIdentity,
    /// What canonical reads of it read, once asked for ([`equality::CanonicalCache`]).
    pub(crate) canonical: equality::CanonicalCache,
    /// What readers of its unpublished snapshots keep ([`OwnState`]): empty at every
    /// construction, never copied.
    pub(crate) own: snapshot::OwnSlots,
    /// What the writer slot's holder vouched for this version ([`Certificate`]): copied only
    /// where the statements stay the same; `None` everywhere else. Not persisted.
    pub(crate) certificate: Option<Certificate>,
}

/// An object the engine never looks into, compares only by pointer, and copies only where
/// the statements stay the same: what a store vouches for a version (its reasoning's
/// certificate). Installed by the writer slot's holder ([`Transaction::install`],
/// [`Transaction::vouch`], a rematerialisation's `finish_held`).
pub type Certificate = Arc<dyn std::any::Any + Send + Sync>;

/// The identity of a snapshot's asserted statements ([`Snapshot::asserted_identity`]
/// (crate::Snapshot::asserted_identity)): two snapshots with the same one hold the same
/// asserted statements, by the same ids. It is shared across the views of one asserted
/// stack (restricted, inferred-masked, equality and canonical views): a cache keyed by it
/// must not depend on the view's scope or equality mode. A transaction's pending state has
/// one of its own. Unique within the process, never persisted: an open or a recovery gives
/// a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AssertedIdentity(u64);

impl AssertedIdentity {
    pub(crate) fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The identity as a number.
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// The identity of a version's statements: two versions with the same one show the same
/// statements, whatever their runs. Every commit, transaction's pending state and masked
/// view gets a new one, so a result computed on one is never taken for another's, even
/// at the same revision ([`Snapshot::identity`](crate::Snapshot::identity)). Unique within
/// the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Content(u64);

impl Content {
    pub(crate) fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The identity as a number.
    pub fn raw(self) -> u64 {
        self.0
    }
}

impl Version {
    /// The empty revision 0.
    pub(crate) fn empty() -> Self {
        let data = VersionData {
            asserted: IndexVersion::empty(Layout::DefaultGraph),
            inferred: IndexVersion::empty(Layout::DefaultGraph),
            revision: 0,
            // No commit yet: every one is after it.
            committed_micros: Some(0),
            dictionary_len: 0,
            equality: Default::default(),
            reading: None,
            content: Content::fresh(),
            asserted_content: AssertedIdentity::fresh(),
            canonical: Default::default(),
            own: Default::default(),
            certificate: None,
        };
        Self::new(Watch::unwatched(), data)
    }

    pub(crate) fn stack(&self, stack: Stack) -> &IndexVersion {
        match stack {
            Stack::Asserted => &self.asserted,
            Stack::Inferred => &self.inferred,
        }
    }

    pub(crate) fn stack_mut(&mut self, stack: Stack) -> &mut IndexVersion {
        match stack {
            Stack::Asserted => &mut self.asserted,
            Stack::Inferred => &mut self.inferred,
        }
    }

    /// Data for another version of the same statements. Its read-side caches start empty.
    fn copy_data(&self) -> VersionData {
        self.data_with_stacks(self.asserted.clone(), self.inferred.clone())
    }

    fn data_with_stacks(&self, asserted: IndexVersion, inferred: IndexVersion) -> VersionData {
        VersionData {
            asserted,
            inferred,
            revision: self.revision,
            committed_micros: self.committed_micros,
            dictionary_len: self.dictionary_len,
            equality: Arc::clone(&self.equality),
            reading: self.reading,
            content: self.content,
            asserted_content: self.asserted_content,
            canonical: Default::default(),
            own: Default::default(),
            certificate: self.certificate.clone(),
        }
    }

    fn with_stack(&self, stack: Stack, index: IndexVersion) -> Self {
        // Compaction replaces only the layout of the same statements.
        let mut next = Self::new(Watch::Keep(self), self.copy_data());
        *next.stack_mut(stack) = index;
        next
    }

    fn runs(&self) -> impl Iterator<Item = &Arc<Run>> {
        Stack::ALL
            .into_iter()
            .flat_map(|stack| self.stack(stack).runs())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactionOutcome {
    /// The policy is satisfied.
    Stable,
    /// Work remains that is too large to do inline, or another compaction is running.
    Deferred,
}

/// Observes a published version after its version and WAL locks have been released.
/// The writer slot may still be held: a listener cannot take it or wait for a writer.
pub trait PublicationListener: Send + Sync {
    /// The revision and equality reading visible when the notification is sent.
    fn published(self: Arc<Self>, revision: u64, reading: Option<TermId>);
}

struct Versions {
    current: RwLock<Arc<Version>>,
    listeners: OnceLock<Mutex<Vec<Weak<dyn PublicationListener>>>>,
    /// Held to replace runs, and only for serial work: anyone may wait for it.
    compaction_slot: Mutex<()>,
    /// A merge runs ([`Self::claim`]); `merged` is notified when it ends.
    merging: Mutex<bool>,
    merged: Condvar,
    policy: CompactionPolicy,
    /// `budgets.compaction_memory`.
    compaction_memory: Option<u64>,
    /// Merges published.
    compactions: AtomicU64,
    /// Merges below the floor and the latest one's floor ([`EngineStats`]), under one lock:
    /// a reading never pairs a count with an earlier merge's floor.
    below_floor: Mutex<(u64, u64)>,
}

impl Versions {
    fn notify(&self) {
        let Some(listeners) = self.listeners.get() else {
            return;
        };
        let live = {
            let mut listeners = listeners.lock();
            let live: Vec<_> = listeners.iter().filter_map(Weak::upgrade).collect();
            listeners.retain(|listener| listener.strong_count() > 0);
            live
        };
        let current = self.load();
        for listener in live {
            listener.published(current.revision, current.reading);
        }
    }

    fn load(&self) -> Arc<Version> {
        self.current.read().clone()
    }

    /// Replaces the current version with a prebuilt one. The caller must hold the writer slot,
    /// so that no statement changed since `version` was built from the latest content (a merge
    /// or a mapped checkpoint published meanwhile changed runs only, and is replaced), and the
    /// compaction slot, so that none is published while it is replaced. A value, never an
    /// `Arc`: no snapshot can have held it, so its own slots ([`OwnState`]) are empty.
    fn install(&self, version: Version) {
        #[cfg(test)]
        crate::durability::fault::version_install();
        let version = Arc::new(version);
        *self.current.write() = version;
    }

    /// Replaces the current version with `next(current)` atomically.
    fn publish(&self, next: impl FnOnce(&Version) -> Version) -> Arc<Version> {
        #[cfg(test)]
        crate::durability::fault::version_install();
        let mut current = self.current.write();
        let version = Arc::new(next(&current));
        *current = Arc::clone(&version);
        version
    }

    /// Merges windows until the policy is satisfied. With `inline_only`, stops before the
    /// first window above the inline limit and never waits for a running compaction.
    ///
    /// The merge runs without the compaction slot, on the caller's pool, and is published
    /// under it where the window's runs are all still there (a conversion to the quad layout,
    /// a mapped checkpoint or a load's install may have replaced them meanwhile: planned
    /// afresh). One merge at a time ([`Self::claim`]).
    fn compact(&self, inline_only: bool) -> CompactionOutcome {
        let Some(_merging) = self.claim(inline_only) else {
            return CompactionOutcome::Deferred;
        };
        loop {
            let version = self.load();
            let plans: Vec<_> = Stack::ALL
                .into_iter()
                .filter_map(|stack| Some((stack, self.policy.plan(version.stack(stack).runs())?)))
                .collect();
            if plans.is_empty() {
                return CompactionOutcome::Stable;
            }
            let Some((stack, plan)) = plans
                .into_iter()
                .find(|(_, plan)| !inline_only || self.policy.is_inline(plan))
            else {
                return CompactionOutcome::Deferred;
            };
            let runs = version.stack(stack).runs();
            let (merged, build) =
                merge_runs_within(&runs[plan.window.clone()], self.compaction_memory);
            if let Build::BelowFloor { floor } = build {
                let mut below_floor = self.below_floor.lock();
                *below_floor = (below_floor.0 + 1, floor.unwrap_or(u64::MAX));
            }
            let slot = self.compaction_slot.lock();
            self.publish(|current| {
                let index = current.stack(stack);
                // A commit that turned the stack into the quad layout replaced its runs
                // meanwhile: the merge is of runs that are gone.
                let unchanged = index.retains(version.stack(stack), plan.window.clone());
                match unchanged {
                    true => {
                        self.compactions.fetch_add(1, Ordering::Relaxed);
                        current.with_stack(stack, index.with_compacted(plan.window, merged))
                    }
                    false => current.with_stack(stack, index.clone()),
                }
            });
            drop(slot);
            self.notify();
        }
    }

    /// The right to merge, until the claim is dropped. Where a merge runs, an inline
    /// compaction defers to it, and so does any on a Rayon pool thread: that thread may hold
    /// a part of the running merge under its wait. Others wait for it to end.
    fn claim(&self, inline_only: bool) -> Option<Merging<'_>> {
        let mut merging = self.merging.lock();
        if *merging {
            if inline_only || rayon::current_thread_index().is_some() {
                return None;
            }
            while *merging {
                self.merged.wait(&mut merging);
            }
        }
        *merging = true;
        Some(Merging(self))
    }

    /// Waits until no merge runs. Off the Rayon pool only (the background worker's thread):
    /// a pool thread may hold a part of the running merge under its wait.
    fn wait_for_merge(&self) {
        let mut merging = self.merging.lock();
        while *merging {
            self.merged.wait(&mut merging);
        }
    }

    /// The asserted stack of the latest version converted to the quad layout (a record's
    /// first quad in a named graph), with the compaction slot, so that nothing replaces the
    /// stack's runs until the caller publishes. Converted without the slot, on the caller's
    /// pool, and kept only where the stack's runs are still the ones converted (a merge or a
    /// mapped checkpoint may have replaced them meanwhile: converted afresh).
    fn converted_asserted(
        &self,
        forms: &crate::index::Forms,
    ) -> (MutexGuard<'_, ()>, IndexVersion) {
        loop {
            let base = self.load();
            // The runs' shared forms: a pending version's, if one holds it still (DUR-6).
            let converted = base.asserted.with_quads_layout(forms);
            let slot = self.compaction_slot.lock();
            let now = self.load();
            let (was, is) = (base.asserted.runs(), now.asserted.runs());
            if was.len() == is.len() && was.iter().zip(is).all(|(a, b)| Arc::ptr_eq(a, b)) {
                return (slot, converted);
            }
        }
    }
}

/// A merge running ([`Versions::claim`]); dropping it, on any path, ends the claim.
struct Merging<'v>(&'v Versions);

impl Drop for Merging<'_> {
    fn drop(&mut self) {
        *self.0.merging.lock() = false;
        self.0.merged.notify_all();
    }
}

/// State shared between engine handles and the background worker. The worker holds an
/// `Arc<Shared>`, never the engine itself, so dropping the last [`Engine`] stops it.
struct Shared {
    dictionary: Arc<Dictionary>,
    statistics: Arc<statistics::Statistics>,
    versions: Versions,
    watched_graph: OnceLock<watched::WatchedGraph>,
    durable: Option<Durable>,
    wants_compaction: AtomicBool,
    wants_checkpoint: AtomicBool,
    /// The background worker is running requested maintenance ([`Engine::settle`]).
    maintaining: AtomicBool,
    /// Checkpoints written.
    checkpoints: AtomicU64,
    /// What the canonical views versions keep are charged to
    /// ([`Engine::set_canonical_view_budget`]).
    views: RwLock<Arc<nrese_exec::Budget>>,
    /// The checkpoints' scratch is charged within it ([`EngineConfig::admission`]).
    admission: Option<Arc<nrese_exec::SharedBudget>>,
    /// The store's commit clock, microseconds since 1970: the latest time a commit of it was
    /// stamped or logged with, so no commit is stamped before it
    /// ([`crate::durability::commit_time`]). Apart from a version's time, which is unknown
    /// while it holds commits of unknown time: the clock stays known through them.
    /// Recovered from the checkpoint and the log; changed by writers only.
    clock: AtomicU64,
    /// The quad-layout forms of default-graph runs alive, shared by the pending versions (and
    /// a commit) that read a base in the quad layout: their bytes, counted in the index memory
    /// ([`Engine::stats`]) while any holder keeps one (DUR-6).
    forms: crate::index::Forms,
}

impl Drop for Shared {
    /// The statistics' directory stops being theirs before the store's `LOCK` is released
    /// (`durable` drops after this body): a rebuild or snapshot that outlives the store
    /// writes and reads it no more, and a save under way ends first
    /// ([`statistics::Statistics::close_dir`]).
    fn drop(&mut self) {
        self.statistics.close_dir();
    }
}

impl Shared {
    /// Whether a write that changes nothing in memory may be acknowledged: not on a poisoned
    /// log, whose store may hold a revision memory doesn't (a bulk publication's checkpoint in
    /// place, its version not installed), so that "nothing changed" isn't known until a
    /// reopen. The writes that return without the log ask it: a transaction or bulk load that
    /// changes nothing, a rematerialisation whose stored rows don't change, a replica's replay
    /// (asked once, at its entry).
    fn acknowledge_unchanged(&self) -> EngineResult<()> {
        match &self.durable {
            Some(durable) if durable.wal.lock().is_poisoned() => Err(EngineError::WalPoisoned),
            _ => Ok(()),
        }
    }

    /// A stamp for a new commit: never before the store's clock, which takes it.
    fn stamp(&self) -> u64 {
        let stamp = crate::durability::commit_time(Some(self.clock.load(Ordering::Relaxed)));
        self.clock.fetch_max(stamp, Ordering::Relaxed);
        stamp
    }

    /// The installed version, published: the one constructor of a snapshot that grants a
    /// [`snapshot::SharedState`].
    ///
    /// Its reading is the version's, taken with it in one load: the stack and how it is read
    /// come from one install. The snapshot keeps its own (`Snapshot::with_equality`, `stored`
    /// set one for that reader alone); at every published snapshot the two agree, and a reader
    /// obeys the snapshot's.
    fn snapshot(&self) -> Snapshot {
        Snapshot::published(
            self.versions.load(),
            Arc::clone(&self.dictionary),
            Arc::clone(&self.statistics),
            Arc::clone(&self.views.read()),
        )
    }

    /// Installs the current version with `reading` and `certificate`, its statements and
    /// revision unchanged: nothing is logged, checkpointed or stamped. The caller holds the
    /// writer slot ([`Transaction::install`], `Rematerialisation::finish_held`). Writing
    /// nothing is right: neither is stored, every open derives them again from the store's
    /// marker. Published where either differs: the reading by value, the certificate by
    /// pointer.
    fn install(&self, reading: Option<TermId>, certificate: Option<Certificate>, told: &Told) {
        let current = self.versions.load();
        let at = |c: &Option<Certificate>| c.as_ref().map(|c| Arc::as_ptr(c).cast::<()>());
        if current.reading != reading || at(&current.certificate) != at(&certificate) {
            say(told, Outcome::Unknown);
            self.versions.publish(|current| {
                let data = VersionData {
                    reading,
                    certificate,
                    ..current.copy_data()
                };
                Version::new(Watch::Keep(current), data)
            });
            let revision = current.revision;
            say(told, Outcome::Installed { revision });
            self.versions.notify();
        } else {
            let revision = current.revision;
            say(told, Outcome::Unchanged { revision });
        }
    }

    /// Writes a checkpoint of the latest revision and releases the WAL it covers. Writers
    /// continue during the (long) file write. Returns the checkpointed revision. With
    /// `map_checkpoints`, the data is then served from the file ([`Self::serve_mapped`]).
    /// On a Rayon pool thread while another checkpoint runs: [`EngineError::SlotBusy`].
    fn checkpoint(&self) -> EngineResult<u64> {
        let Some(durable) = &self.durable else {
            return Ok(self.versions.load().revision);
        };
        let (snapshot, path) = {
            let _slot = admit(&durable.checkpoint_slot, "checkpoint")?;
            let (snapshot, clock) = {
                let mut wal = durable.wal.lock();
                // Commits publish under the log's lock: the clock is that of the snapshot.
                let snapshot = self.snapshot();
                let clock = self.clock.load(Ordering::Relaxed);
                if checkpoint::exists(durable.root(), snapshot.revision()) {
                    // Nothing was committed since (and the file may be in use, mapped);
                    // searches since may have extended the derived indexes.
                    drop(wal);
                    self.dictionary.save_derived();
                    return Ok(snapshot.revision());
                }
                // The names a reopen left pending, before anything is written (the deferred
                // sync of 8 Nov): a failure leaves the log as it was.
                wal.settle_names()?;
                wal.rotate(snapshot.revision() + 1)?;
                (snapshot, clock)
            };
            let path =
                checkpoint::write(durable.root(), &snapshot, clock, self.admission.as_ref())?;
            self.checkpoints.fetch_add(1, Ordering::Relaxed);
            durable.wal.lock().release_through(snapshot.revision())?;
            (snapshot, path)
        };
        let revision = snapshot.revision();
        if durable.config.map_checkpoints {
            // After the checkpoint slot: the compaction slot comes first (bulk loads).
            self.serve_mapped(&path, snapshot);
        } else {
            drop(snapshot);
        }
        checkpoint::remove_older_than(durable.root(), revision)?;
        self.dictionary.save_derived();
        Ok(revision)
    }

    /// Serves what `written`, just checkpointed to `path`, holds from the mapped file: the
    /// runs of the current version that it covers are replaced by the file's (where the
    /// version still starts with them), and the dictionary entries by the file's. Their
    /// copies in memory are freed once no snapshot holds them. A failure leaves everything
    /// in memory (the checkpoint is written either way).
    fn serve_mapped(&self, path: &Path, written: Snapshot) {
        let (base, [asserted, inferred]) = match checkpoint::map_written(path) {
            Ok(mapped) => mapped,
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "checkpoint not mapped; data stays in memory");
                return;
            }
        };
        // The runs the checkpoint was written from, where the current stack still starts with
        // them in the layout the file holds. An empty capture covers no runs, so it cannot
        // replace data committed while the checkpoint is written.
        let covered = |stack: Stack, current: &Version, mapped: &IndexVersion| {
            let runs = written.version().stack(stack).runs();
            let now = current.stack(stack);
            (!runs.is_empty()
                && mapped.layout() == now.layout()
                && now.runs().len() >= runs.len()
                && runs.iter().zip(now.runs()).all(|(a, b)| Arc::ptr_eq(a, b)))
            .then_some(runs.len())
        };
        {
            let _compaction = self.versions.compaction_slot.lock();
            self.versions.publish(|current| {
                let index =
                    |stack: Stack, mapped: &IndexVersion| match covered(stack, current, mapped) {
                        Some(runs) => current.stack(stack).with_base(runs, mapped),
                        None => current.stack(stack).clone(),
                    };
                let data = current.data_with_stacks(
                    index(Stack::Asserted, &asserted),
                    index(Stack::Inferred, &inferred),
                );
                Version::new(Watch::Keep(current), data)
            });
        }
        self.versions.notify();
        drop(written);
        if let Err(error) = self.dictionary.rebase(base) {
            tracing::warn!(%error, "checkpoint dictionary not mapped; it stays in memory");
        }
    }

    /// Runs whatever maintenance was requested: a task of the background worker. Returns what
    /// is to be done again because it couldn't be done now (on a pool thread nothing waits
    /// for a running merge or checkpoint); the requests stay set for it.
    fn maintain(&self, step: &Mutex<&'static str>) -> Again {
        let mut again = Again::default();
        if self.wants_compaction.swap(false, Ordering::AcqRel) {
            *step.lock() = "compaction";
            #[cfg(any(test, feature = "fault-points"))]
            if let Some(durable) = &self.durable {
                crate::fault_points::panic_in_maintenance(durable.root(), "compaction");
            }
            if self.versions.compact(false) == CompactionOutcome::Deferred {
                self.wants_compaction.store(true, Ordering::Release);
                again.merge = true;
            }
        }
        if self.wants_checkpoint.swap(false, Ordering::AcqRel) {
            *step.lock() = "checkpoint";
            #[cfg(any(test, feature = "fault-points"))]
            if let Some(durable) = &self.durable {
                crate::fault_points::panic_in_maintenance(durable.root(), "checkpoint");
            }
            match self.checkpoint() {
                Ok(_) => {}
                // Another checkpoint is being written; it may be of an older revision than
                // the one this request is for: again once it is written.
                Err(crate::EngineError::SlotBusy(_)) => {
                    self.wants_checkpoint.store(true, Ordering::Release);
                    again.checkpoint = true;
                }
                Err(error) => tracing::error!(%error, "background checkpoint failed"),
            }
        }
        again
    }

    /// Waits until no checkpoint is being written. Off the Rayon pool only (the background
    /// worker's thread).
    fn wait_for_checkpoint(&self) {
        if let Some(durable) = &self.durable {
            drop(durable.checkpoint_slot.lock());
        }
    }
}

/// Maintenance a task couldn't do yet ([`Shared::maintain`]).
#[derive(Debug, Default, Clone, Copy)]
struct Again {
    /// A compaction deferred to a merge running.
    merge: bool,
    /// A checkpoint refused while another was being written.
    checkpoint: bool,
}

/// Where the background worker's current task is (`Worker`).
enum Task {
    /// No task.
    None,
    /// Spawned on the pool, not started yet.
    Queued,
    Running,
    /// Done: what is to be done again, or the panic the task ended in.
    Ended(std::thread::Result<Again>),
    /// Never started: a drop on a pool thread took it back, to leave it undone.
    Abandoned,
    /// Never started: a drop off the pool took it back, for the worker's thread to run.
    Reclaimed,
}

/// Which thread is dropping the engine, once one is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shutdown {
    /// A Rayon pool thread: no further task is run, and none queued is started.
    OnPool,
    /// A thread of no pool: what was requested is still done, on the worker's own thread.
    OffPool,
}

/// What the background worker and its drop share.
struct Lifecycle {
    /// The current task, and the drop under way, if any.
    state: Mutex<(Task, Option<Shutdown>)>,
    changed: Condvar,
    /// The operation named by the terminal fallback. Released before that operation runs.
    step: Mutex<&'static str>,
}

/// Background maintenance. Wakeups are coalesced. While the engine lives, each task (a
/// compaction, a checkpoint) runs as one job of the global Rayon pool, the pool its parallel
/// parts use, and the worker's own thread waits for it. The worker exits when the engine is
/// dropped (the sender closes), after the task in progress, and the drop waits for it
/// without running any pool job and without needing a free one (see `Drop`).
struct Worker {
    wake: Option<mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
    life: Arc<Lifecycle>,
    terminal: Terminal<&'static str>,
    reported_end: AtomicBool,
}

impl Worker {
    fn spawn(shared: Arc<Shared>) -> std::io::Result<Self> {
        let (wake, wakeups) = mpsc::sync_channel::<()>(1);
        let life = Arc::new(Lifecycle {
            state: Mutex::new((Task::None, None)),
            changed: Condvar::new(),
            step: Mutex::new("worker"),
        });
        let fallback = Arc::clone(&life);
        let (terminal, guard) = terminal(move || *fallback.step.lock());
        let thread = {
            let life = Arc::clone(&life);
            std::thread::Builder::new()
                .name("nrese-maintenance".to_owned())
                .spawn(move || {
                    let _guard = guard;
                    while wakeups.recv().is_ok() {
                        loop {
                            let again = Self::task(&shared, &life);
                            // Again once what held it up has ended (this thread may wait).
                            if again.merge {
                                shared.versions.wait_for_merge();
                            }
                            if again.checkpoint {
                                shared.wait_for_checkpoint();
                            }
                            if !(again.merge || again.checkpoint) {
                                break;
                            }
                        }
                    }
                })?
        };
        Ok(Self {
            wake: Some(wake),
            thread: Some(thread),
            life,
            terminal,
            reported_end: AtomicBool::new(false),
        })
    }

    fn end_error(&self, step: &'static str) -> EngineError {
        // Logging can call a subscriber. Do it in a reader, outside the guard's unwind.
        if !self.reported_end.swap(true, Ordering::Relaxed) {
            tracing::error!(step, "maintenance ended");
        }
        EngineError::MaintenanceEnded(step)
    }

    /// Runs one task and waits for it: on the pool while the engine lives, on this thread
    /// once a drop off the pool is under way, and not at all once one on a pool thread is.
    fn task(shared: &Arc<Shared>, life: &Arc<Lifecycle>) -> Again {
        let here = {
            let mut state = life.state.lock();
            match state.1 {
                Some(Shutdown::OnPool) => return Again::default(),
                Some(Shutdown::OffPool) => true,
                None => {
                    state.0 = Task::Queued;
                    false
                }
            }
        };
        // Before the requests are taken, so that one is always visible ([`Engine::settle`]).
        shared.maintaining.store(true, Ordering::SeqCst);
        if here {
            let again = shared.maintain(&life.step);
            shared.maintaining.store(false, Ordering::SeqCst);
            return again;
        }
        {
            // Weak: a job taken back by a drop stays queued until the pool runs it, and must
            // not keep the store (its directory lock, its files) beyond the drop.
            let (shared, life) = (Arc::downgrade(shared), Arc::clone(life));
            rayon::spawn(move || {
                {
                    let mut state = life.state.lock();
                    if !matches!(state.0, Task::Queued) {
                        return;
                    }
                    state.0 = Task::Running;
                }
                // Caught here: a panic in a Rayon job would abort the process. It is resumed
                // on the worker's thread, which ends with it.
                let ended = match shared.upgrade() {
                    Some(shared) => {
                        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            shared.maintain(&life.step)
                        }));
                        // Let go of the store before the drop waiting for this task can return.
                        drop(shared);
                        ended
                    }
                    None => Ok(Again::default()),
                };
                life.state.lock().0 = Task::Ended(ended);
                life.changed.notify_all();
            });
        }
        let task = {
            let mut state = life.state.lock();
            while matches!(state.0, Task::Queued | Task::Running) {
                life.changed.wait(&mut state);
            }
            std::mem::replace(&mut state.0, Task::None)
        };
        let again = match task {
            Task::Ended(Ok(again)) => again,
            Task::Ended(Err(panic)) => std::panic::resume_unwind(panic),
            // The pool may have no thread free to start it (base ran it on this thread).
            Task::Reclaimed => shared.maintain(&life.step),
            _ => Again::default(),
        };
        shared.maintaining.store(false, Ordering::SeqCst);
        again
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            // Full channel = a wakeup is already pending, which is all we need.
            let _ = wake.try_send(());
        }
    }
}

impl Drop for Worker {
    /// Ends maintenance and waits for it (IB0024): when the drop returns, maintenance has
    /// ended and released the store. The wait runs no pool job, and needs no pool thread to
    /// be free: a task that has started runs on a pool thread other than this one and ends
    /// without it, and one queued but not started is taken back.
    /// - On a Rayon pool thread (which may be the only one that could start it), it and any
    ///   further task are left undone. That loses nothing: the next open recovers from the
    ///   checkpoint and the log.
    /// - Off the pool, it and what is still requested run on the worker's own thread, as the
    ///   worker did before it ran tasks on the pool.
    fn drop(&mut self) {
        let shutdown = match rayon::current_thread_index() {
            Some(_) => Shutdown::OnPool,
            None => Shutdown::OffPool,
        };
        {
            let mut state = self.life.state.lock();
            state.1 = Some(shutdown);
            if matches!(state.0, Task::Queued) {
                state.0 = match shutdown {
                    Shutdown::OnPool => Task::Abandoned,
                    Shutdown::OffPool => Task::Reclaimed,
                };
                self.life.changed.notify_all();
            }
        }
        self.wake.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Inner {
    shared: Arc<Shared>,
    writer: Mutex<()>,
    worker: Option<Worker>,
    /// [`EngineConfig::replica`], set at the build and never changed. Atomic only for its
    /// layout: a type without a niche goes after the writer slot, so no field before it
    /// moves.
    replica: AtomicBool,
}

impl Inner {
    /// Refuses local content on a read replica's engine ([`EngineConfig::replica`]): asked
    /// where a transaction, commit, bulk load or rematerialisation starts and where system
    /// vocabulary is asked for ([`EngineConfig::replica`] says what each leaves untouched).
    fn refuse_local_content(&self) -> EngineResult<()> {
        match self.replica.load(Ordering::Relaxed) {
            true => Err(EngineError::ReplicaWrite),
            false => Ok(()),
        }
    }

    /// Post-commit maintenance: bounded inline compaction, background requests for the rest.
    fn after_commit(&self, wal_bytes_since_checkpoint: u64) {
        let shared = &self.shared;
        let Some(worker) = &self.worker else {
            shared.versions.compact(false);
            return;
        };
        let mut wake = false;
        if shared.versions.compact(true) == CompactionOutcome::Deferred {
            shared.wants_compaction.store(true, Ordering::Release);
            wake = true;
        }
        if let Some(durable) = &shared.durable
            && wal_bytes_since_checkpoint >= durable.config.checkpoint_after_wal_bytes
        {
            shared.wants_checkpoint.store(true, Ordering::Release);
            wake = true;
        }
        if wake {
            worker.wake();
        }
    }
}

/// A quad store. Cheap to clone; clones share the same dataset.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("stats", &self.stats())
            .finish()
    }
}

/// A snapshot of a version recovered and not yet an engine's, for what its open asks of it.
pub(crate) fn recovered_snapshot(version: &Arc<Version>, dictionary: &Arc<Dictionary>) -> Snapshot {
    Snapshot::new(
        Arc::clone(version),
        Arc::clone(dictionary),
        Arc::new(statistics::Statistics::for_engine()),
        None,
        Arc::new(nrese_exec::Budget::unlimited()),
    )
}

impl Engine {
    /// An in-memory engine.
    pub fn new(config: EngineConfig) -> EngineResult<Self> {
        Self::build(config, Arc::default(), None, Version::empty(), 0)
    }

    /// Opens (or creates) a durable engine in `dir`, recovering its last committed revision.
    /// The directory is locked for the lifetime of the engine.
    pub fn open(dir: impl AsRef<Path>, config: EngineConfig) -> EngineResult<Self> {
        Self::open_under(dir.as_ref(), None, config)
    }

    /// [`Self::open`] under `lock`, which the caller took on `dir` and under which it checked
    /// the directory ([`crate::check_unfinished_restore`] among its checks). `judge` is asked with
    /// what was recovered before anything else is written there; not with a cut
    /// (`DurabilityConfig::recover_until` and its time), which is made before.
    pub fn open_locked(
        dir: impl AsRef<Path>,
        lock: crate::StoreLock,
        config: EngineConfig,
        judge: Option<crate::Judge<'_>>,
    ) -> EngineResult<Self> {
        let until = &config.durability;
        if judge.is_some() && (until.recover_until, until.recover_until_micros) != (None, None) {
            let why = "an open that asks before it writes doesn't cut the log back";
            return Err(EngineError::Configuration(why.to_owned()));
        }
        Self::open_under(dir.as_ref(), Some((lock, judge)), config)
    }

    fn open_under(
        dir: &Path,
        lock: Option<(crate::StoreLock, Option<crate::Judge<'_>>)>,
        mut config: EngineConfig,
    ) -> EngineResult<Self> {
        if config.replica {
            config.durability.format = crate::StoreFormat::Earlier;
        }
        let dictionary = Arc::new(Dictionary::default());
        let recovered = Durable::open(
            dir,
            &dictionary,
            &config.compaction,
            config.compaction_memory,
            config.durability,
            lock,
            false,
        )?;
        let version = recovered.version;
        dictionary.set_derived_dir(dir.join("derived"));
        let derived = dir.join("derived");
        tracing::info!(
            dir = %dir.display(),
            revision = version.revision,
            quads = version.asserted.len(),
            inferred = version.inferred.len(),
            "engine recovered"
        );
        let engine = Self::build(
            config,
            dictionary,
            Some(recovered.durable),
            version,
            recovered.clock,
        )?;
        engine.inner.shared.statistics.set_dir(derived);
        Ok(engine)
    }

    /// Whether the store holds language strings without a language that keep it from being raised
    /// ([`crate::StoreFormat::Raised`]): once they are plain strings, the next open raises it.
    pub fn needs_conversion(&self) -> bool {
        let durable = self.inner.shared.durable.as_ref();
        durable.is_some_and(|durable| durable.needs_conversion)
    }

    /// `version.dictionary_len` is replaced by the dictionary's actual length; `clock` is
    /// the store's commit clock ([`Shared::clock`]).
    fn build(
        config: EngineConfig,
        dictionary: Arc<Dictionary>,
        durable: Option<Durable>,
        mut version: Version,
        clock: u64,
    ) -> EngineResult<Self> {
        version.dictionary_len = dictionary.len();
        dictionary.set_triple_depth_limit(config.max_triple_term_depth);
        let shared = Arc::new(Shared {
            dictionary,
            statistics: Arc::new(statistics::Statistics::for_engine()),
            watched_graph: OnceLock::new(),
            versions: Versions {
                current: RwLock::new(Arc::new(version)),
                listeners: OnceLock::new(),
                compaction_slot: Mutex::new(()),
                merging: Mutex::new(false),
                merged: Condvar::new(),
                policy: config.compaction,
                compaction_memory: config.compaction_memory,
                compactions: AtomicU64::new(0),
                below_floor: Mutex::new((0, 0)),
            },
            durable,
            wants_compaction: AtomicBool::new(false),
            wants_checkpoint: AtomicBool::new(false),
            maintaining: AtomicBool::new(false),
            checkpoints: AtomicU64::new(0),
            views: RwLock::new(Arc::new(nrese_exec::Budget::unlimited())),
            admission: config.admission,
            clock: AtomicU64::new(clock),
            forms: Default::default(),
        });
        let worker = config
            .background_maintenance
            .then(|| Worker::spawn(Arc::clone(&shared)))
            .transpose()?;
        Ok(Self {
            inner: Arc::new(Inner {
                shared,
                writer: Mutex::new(()),
                worker,
                replica: AtomicBool::new(config.replica),
            }),
        })
    }

    /// Subscribes while the caller keeps the listener alive.
    pub fn listen_publications(&self, listener: &Arc<dyn PublicationListener>) {
        self.inner
            .shared
            .versions
            .listeners
            .get_or_init(Mutex::default)
            .lock()
            .push(Arc::downgrade(listener));
    }

    /// Notifies listeners after a store records the reasoning state of the published version.
    pub fn notify_publication(&self) {
        self.inner.shared.versions.notify();
    }

    /// The latest committed state. Never blocks on writers.
    pub fn snapshot(&self) -> Snapshot {
        self.inner.shared.snapshot()
    }

    /// Builds the planner's statistics of the latest state now (the default graph's
    /// characteristic sets in the default read model) and saves them beside the
    /// checkpoint: after a load, so that no query after a start waits for them or shares
    /// the machine with their build.
    pub fn prepare_statistics(&self) {
        let snapshot = self.snapshot();
        // The engine's own acquisition is published (`Shared::snapshot`).
        debug_assert!(
            snapshot.shared_state().is_some(),
            "the engine's snapshot is published"
        );
        let Some(state) = snapshot.shared_state() else {
            return;
        };
        self.inner
            .shared
            .statistics
            .prepare_sets(&state, ReadModel::default());
    }

    /// What the planner's statistics kept are charged to from now on: their owner's budget
    /// (a store's own envelope within its catalog's; unset, an unlimited one of their own).
    pub fn charge_statistics_to(&self, budget: Arc<nrese_exec::budget::Budget>) {
        self.inner.shared.statistics.set_budget(budget);
    }

    /// What the canonical views of versions are charged to while their versions keep them
    /// (canonical equality answers; `Snapshot::with_canonical_equality`): unlimited unless
    /// given one. A view the budget refuses is made on its reader's own budget, for that
    /// reader alone ([`Snapshot::with_canonical_equality_within`]). Snapshots taken from now
    /// on use it.
    pub fn set_canonical_view_budget(&self, budget: Arc<nrese_exec::Budget>) {
        *self.inner.shared.views.write() = budget;
    }

    /// How reader-scoped searches build their corpora from now on ([`CorpusTuning`]; at
    /// first its defaults). Makes the engine's store of corpora if no reader-scoped search
    /// did yet.
    pub fn set_corpus_tuning(&self, tuning: CorpusTuning) {
        if let Some(store) = self.inner.shared.statistics.corpora.get_or_init() {
            store.set_tuning(tuning);
        }
    }

    /// What the corpora of reader-scoped searches the engine keeps are charged to from now
    /// on ([`Snapshot::text_search_in`]; at first [`DEFAULT_READER_CORPUS_BYTES`] of their
    /// own): a store that uses
    /// reader-scoped search gives them its share. The kept corpora and their lineage are let
    /// go (searches holding one keep it, charged to the old budget, until they let go).
    /// Makes the engine's store of corpora if no reader-scoped search did yet.
    pub fn set_text_corpus_budget(&self, budget: Arc<nrese_exec::Budget>) {
        if let Some(store) = self.inner.shared.statistics.corpora.get_or_init() {
            store.set_budget(budget);
        }
    }

    /// What runs the vector graph builds searches start from now on in the background
    /// (spaces of [`SYNC_BUILD`](crate::term::vectors::SYNC_BUILD) vectors or more): the
    /// owner's executor, which may also hold or refuse them. Unset, each build gets a
    /// thread of its own.
    pub fn run_vector_builds_with(&self, builder: crate::term::vectors::VectorBuilder) {
        self.inner.shared.dictionary.set_vector_builder(builder);
    }

    /// `owl:sameAs` if the installed version's reads expand equality classes (its reading,
    /// [`Transaction::install`]).
    pub fn equality(&self) -> Option<TermId> {
        self.inner.shared.versions.load().reading
    }

    /// Refuses if the WAL is poisoned and the store must reopen before it can write.
    pub fn check_writable(&self) -> EngineResult<()> {
        self.inner.shared.acknowledge_unchanged()
    }

    /// The writer slot, for a holder that may write: refused on a poisoned log, to a writer
    /// that waited for the slot too. What it does before its commit (a file removed, a term
    /// interned) would stand though the log refuses the commit.
    fn admit_writer(&self) -> EngineResult<MutexGuard<'_, ()>> {
        let slot = admit(&self.inner.writer, "writer")?;
        self.check_writable()?;
        Ok(slot)
    }

    /// Starts a transaction, waiting for the writer slot. Dropping it without
    /// [`commit`](Transaction::commit) aborts it. Invariant: not on a read replica's engine,
    /// where it panics ([`Self::try_transaction`] refuses).
    ///
    /// Contract (here, for [`Self::bulk_load`] and for [`Self::rematerialisation`]): a Rayon
    /// pool thread never waits for the writer slot, whose holder runs parallel work on its
    /// caller's pool. On a pool thread that finds it held, this panics, naming
    /// [`Self::try_transaction`], which returns [`EngineError::SlotBusy`] instead. So it does
    /// on a poisoned log ([`EngineError::WalPoisoned`]).
    pub fn transaction(&self) -> Transaction<'_> {
        self.try_transaction()
            .unwrap_or_else(|error| refused(error, "try_transaction"))
    }

    /// [`Self::transaction`], or [`EngineError::SlotBusy`] on a Rayon pool thread while the
    /// writer slot is held, or [`EngineError::WalPoisoned`] once the log takes no more writes.
    /// Refused on a read replica's engine ([`EngineError::ReplicaWrite`]): a term a writer
    /// adds stays, and would take the place of its primary's next one.
    pub fn try_transaction(&self) -> EngineResult<Transaction<'_>> {
        self.inner.refuse_local_content()?;
        let slot = self.admit_writer()?;
        Ok(Transaction::new(&self.inner, Some(slot)))
    }

    /// [`Self::transaction_for_record`] where the marker file that keeps the record changes
    /// too: refused as [`Self::try_transaction`] is, but not for being a read replica's.
    pub fn transaction_for_marker(&self) -> EngineResult<RecordWriter<'_>> {
        let slot = self.admit_writer()?;
        Ok(RecordWriter(Transaction::new(&self.inner, Some(slot))))
    }

    /// The writer slot for a change of the served version's record alone
    /// ([`Transaction::install`]): the rules registered, a query setting. It reaches no file, so
    /// a poisoned log doesn't refuse it, and a store that takes no more writes is still read
    /// under its settings. Every caller is named in the
    /// workspace `clippy.toml`; on a Rayon pool thread, the contract of [`Self::transaction`].
    pub fn transaction_for_record(&self) -> RecordWriter<'_> {
        let slot =
            admit(&self.inner.writer, "writer").unwrap_or_else(|_| on_the_pool("try_transaction"));
        RecordWriter(Transaction::new(&self.inner, Some(slot)))
    }

    /// Opens a writer only if its slot is free and the log takes writes, including outside the
    /// Rayon pool. Never on a read replica's engine.
    pub fn transaction_if_idle(&self) -> Option<Transaction<'_>> {
        self.inner.refuse_local_content().ok()?;
        let slot = self.inner.writer.try_lock()?;
        self.check_writable().ok()?;
        Some(Transaction::new(&self.inner, Some(slot)))
    }

    /// A private transaction over the latest snapshot ([`Self::speculative_over`]): for
    /// reading what pending changes would make (a client transaction's reads, a validation
    /// preview, an entailment test) while writers go on. Its terms are its own, charged to
    /// `budget`, and never enter the dictionary; it has no commit. Never refused: the latest
    /// snapshot is this engine's and published.
    pub fn speculative(&self, budget: Arc<nrese_exec::Budget>) -> PrivateTransaction<'_> {
        PrivateTransaction::over_latest(&self.inner, budget)
    }

    /// The old speculative transaction: the shared kind without the writer slot, whose terms
    /// enter the dictionary. Temporary: until V1b, for the RL refutation's rule constants
    /// (`nrese-store/src/entailment.rs`), the one caller the workspace `clippy.toml` allows;
    /// removed with V1b (the reasoner's maintenance over either transaction kind).
    /// [`Transaction::commit`] fails on it. Invariant: not on a read replica's engine, where it
    /// panics.
    #[doc(hidden)]
    pub fn speculative_shared(&self) -> Transaction<'_> {
        if let Err(error) = self.inner.refuse_local_content() {
            refused(error, "speculative");
        }
        Transaction::new(&self.inner, None)
    }

    /// The ids of `terms`, each added to the dictionary if it has none, without the writer
    /// slot: the one way to append to the dictionary outside a writer. Only for system
    /// vocabulary, names never statements: DL and OWL
    /// vocabulary, fresh entailment names and the DL bounds' generated names, which derive only
    /// from fixed names, the configuration and the published ontology, never from a request.
    /// Those names must keep their ids for every later reader (state other operations reach
    /// holds them), which a private transaction's can't. Every caller is named in the workspace
    /// `clippy.toml` (dictionary lifecycle V1); a request's terms go through
    /// [`Self::speculative_over`]'s private vocabulary instead.
    ///
    /// Refused on a read replica's engine ([`EngineError::ReplicaWrite`]), nothing interned:
    /// its dictionary takes only its primary's entries.
    pub fn intern_system_vocabulary<'t>(
        &self,
        terms: impl IntoIterator<Item = nrese_rdf::TermRef<'t>>,
    ) -> EngineResult<Vec<TermId>> {
        self.inner.refuse_local_content()?;
        let dictionary = &self.inner.shared.dictionary;
        Ok(terms
            .into_iter()
            .map(|term| dictionary.intern(term))
            .collect())
    }

    /// A private transaction over `snapshot`: speculative changes that read its statements,
    /// with terms of their own past its dictionary length, charged to `budget`, which never
    /// enter the dictionary. It never commits and doesn't take the writer slot. Refused
    /// ([`EngineError::Configuration`]) for a private snapshot or another engine's.
    pub fn speculative_over(
        &self,
        snapshot: &Snapshot,
        budget: Arc<nrese_exec::Budget>,
    ) -> EngineResult<PrivateTransaction<'_>> {
        PrivateTransaction::over(&self.inner, snapshot, budget)
    }

    /// Starts a bulk load, waiting for the writer slot. See [`BulkLoad`]; on a Rayon pool
    /// thread, the contract of [`Self::transaction`]. Invariant: not on a read replica's
    /// engine, where it panics ([`Self::try_bulk_load`] refuses).
    pub fn bulk_load(&self, mode: BulkMode) -> BulkLoad<'_> {
        self.try_bulk_load(mode)
            .unwrap_or_else(|error| refused(error, "try_bulk_load"))
    }

    /// [`Self::bulk_load`], or [`EngineError::SlotBusy`] on a Rayon pool thread while the
    /// writer slot is held. Refused on a read replica's engine
    /// ([`EngineError::ReplicaWrite`]) before anything is read, interned or spilled.
    pub fn try_bulk_load(&self, mode: BulkMode) -> EngineResult<BulkLoad<'_>> {
        self.inner.refuse_local_content()?;
        let slot = self.admit_writer()?;
        Ok(BulkLoad::new(&self.inner, slot, mode))
    }

    /// Starts replacing the inferred stack, waiting for the writer slot. See
    /// [`Rematerialisation`]; on a Rayon pool thread, the contract of [`Self::transaction`].
    /// Invariant: not on a read replica's engine, where it panics
    /// ([`Self::try_rematerialisation`] refuses).
    pub fn rematerialisation(&self) -> Rematerialisation<'_> {
        self.try_rematerialisation()
            .unwrap_or_else(|error| refused(error, "try_rematerialisation"))
    }

    /// [`Self::rematerialisation`], or [`EngineError::SlotBusy`] on a Rayon pool thread while
    /// the writer slot is held. Refused on a read replica's engine
    /// ([`EngineError::ReplicaWrite`]) before anything is interned, computed or written.
    pub fn try_rematerialisation(&self) -> EngineResult<Rematerialisation<'_>> {
        self.inner.refuse_local_content()?;
        let slot = self.admit_writer()?;
        Ok(Rematerialisation::new(&self.inner, slot))
    }

    /// Waits until background maintenance has nothing requested or running: a compaction
    /// or checkpoint holds memory and files while it runs. For measurements and tests;
    /// commits may request more at any time. If the worker ended, returns that error.
    pub fn settle(&self) -> EngineResult<()> {
        let Some(worker) = &self.inner.worker else {
            return Ok(());
        };
        let shared = &self.inner.shared;
        while shared.wants_compaction.load(Ordering::SeqCst)
            || shared.wants_checkpoint.load(Ordering::SeqCst)
            || shared.maintaining.load(Ordering::SeqCst)
        {
            if let Some(step) = worker
                .terminal
                .wait_until(Instant::now() + Duration::from_millis(1))
            {
                return Err(worker.end_error(step));
            }
        }
        self.maintenance_error().map_or(Ok(()), Err)
    }

    /// The background worker's recorded error, once it has ended.
    pub fn maintenance_error(&self) -> Option<EngineError> {
        let worker = self.inner.worker.as_ref()?;
        worker.terminal.get().map(|step| worker.end_error(step))
    }

    /// Compacts until the policy is satisfied, waiting for any background merge. On a Rayon
    /// pool thread it doesn't wait: where a merge runs, it leaves the work to that merge,
    /// which goes on until the policy is satisfied.
    pub fn compact(&self) {
        self.inner.shared.versions.compact(false);
    }

    /// Writes a checkpoint of the latest revision and deletes the WAL segments it covers.
    /// Writers are not blocked while the checkpoint is written. No-op for in-memory engines.
    /// Returns the checkpointed revision; [`EngineError::SlotBusy`] on a Rayon pool thread
    /// while another checkpoint is written.
    pub fn checkpoint(&self) -> EngineResult<u64> {
        self.inner.shared.checkpoint()
    }

    /// Writes an image of the latest snapshot into `dir`: a checkpoint file (the dictionary
    /// and both stacks) like the store's own, named by its revision, while writers go on. A
    /// data directory holding it opens at that revision.
    pub fn write_image(&self, dir: &std::path::Path) -> EngineResult<ImageInfo> {
        let shared = &self.inner.shared;
        let snapshot = shared.snapshot();
        // Read after the snapshot: no commit in it is later (one after it may be, which only
        // keeps the clock higher, as it must stay).
        let clock = shared.clock.load(Ordering::Relaxed);
        let path =
            crate::durability::checkpoint::write(dir, &snapshot, clock, shared.admission.as_ref())?;
        let version = snapshot.version();
        Ok(ImageInfo {
            path,
            revision: snapshot.revision(),
            quads: version.asserted.len(),
            inferred: version.inferred.len(),
            equality: version.reading,
        })
    }

    pub fn is_durable(&self) -> bool {
        self.inner.shared.durable.is_some()
    }

    pub fn stats(&self) -> EngineStats {
        let version = self.inner.shared.versions.load();
        let (compactions_below_floor, compaction_floor_bytes) =
            *self.inner.shared.versions.below_floor.lock();
        EngineStats {
            revision: version.revision,
            quads: version.asserted.len(),
            inferred: version.inferred.len(),
            runs: version.runs().count(),
            // The latest version's own runs, and every shared quad-layout form alive, published
            // or not, once (DUR-6).
            index_bytes: version
                .runs()
                .filter(|run| !run.is_form())
                .map(|run| run.memory_bytes())
                .sum::<u64>()
                + self.inner.shared.forms.bytes(),
            index_mapped_bytes: version.runs().map(|run| run.mapped_bytes()).sum(),
            dictionary: self.inner.shared.dictionary.stats(),
            wal_bytes_since_checkpoint: self
                .inner
                .shared
                .durable
                .as_ref()
                .map_or(0, |durable| durable.wal.lock().bytes_since_checkpoint()),
            compactions: self
                .inner
                .shared
                .versions
                .compactions
                .load(Ordering::Relaxed),
            checkpoints: self.inner.shared.checkpoints.load(Ordering::Relaxed),
            compaction_memory: self.inner.shared.versions.compaction_memory,
            compactions_below_floor,
            compaction_floor_bytes,
        }
    }
}
