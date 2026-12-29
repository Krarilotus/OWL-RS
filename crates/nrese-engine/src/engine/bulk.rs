//! Bulk loads (E5): initial loads and restores that bypass the per-commit path.
//!
//! A [`BulkLoad`] holds the writer slot for its whole lifetime. Callers add batches of
//! quads, from any number of threads, each at its place in the input
//! ([`BulkLoad::add_at`]). Terms the dictionary holds are found under its shared lock;
//! new ones go to tables of their own, a lock per shard, and the quads take provisional
//! ids ([`crate::term::pending`]). [`BulkLoad::finish`] numbers the new terms in the order
//! they first occur in the input (dense ids, the same at any thread count, their text left
//! where it was interned), renumbers the quads, sorts once in parallel, builds the base
//! run directly (no transaction hash sets, no per-quad existence checks against an empty
//! base) and publishes one revision. Dropping a load before preparation discards its
//! pending terms. Program constants interned explicitly stay in the dictionary.
//!
//! Memory: in a durable store with `map_checkpoints`, a load into an empty store or one
//! replacing its data is bounded by `bulk_load_memory`: past it, quads are sorted in chunks
//! spilled to disk and merged into each permutation as it goes into the checkpoint
//! ([`super::spill`]).
//!
//! Durability: a bulk load is not written to the WAL, whose records are capped at 4 GiB.
//! Instead, a checkpoint of the new revision is written *before* the revision is published,
//! so nothing is ever visible that a crash could lose. Its cost is O(dataset), which is why
//! small changes should use transactions.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use nrese_exec::memory::HugePagesPhase;
use nrese_rdf::Quad;
use parking_lot::{Mutex, MutexGuard};
use rayon::prelude::*;

use super::spill::{Spill, Spiller};
use super::{
    CommitSummary, Inner, Outcome, OutcomeCell, ReadModel, Snapshot, Stack, Told, Version,
    VersionData, Watch, say,
};
use crate::durability::wal::PendingInstall;
use crate::durability::{Durable, checkpoint, later};
use crate::error::{EngineError, EngineResult};
use crate::index::keys::PackedKeys;
use crate::index::run::{PermutationBuilder, Run};
use crate::index::{IndexVersion, Layout};
use crate::quad::{EncodedQuad, EncodedTriple, Permutation, QuadPattern};
use crate::term::dictionary::BatchScratch;
use crate::term::pending::Pending;

/// Batches copied between releases of their memory ([`crate::memory`]): about 256 MiB at
/// the stores' batch size.
const RELEASE_EVERY: usize = 256;

/// What a bulk load does with the existing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkMode {
    /// Adds the loaded quads to the asserted data. Quads already asserted are skipped; loaded
    /// quads that were inferred become explicit.
    Append,
    /// Replaces the asserted data with the loaded quads and clears the inferred stack, whose
    /// contents were derived from the replaced data.
    Replace,
}

/// A bulk load in progress. Dropping it without [`finish`](Self::finish) aborts it; terms
/// it interned stay unreferenced in the dictionary, as with an aborted transaction.
pub struct BulkLoad<'e> {
    engine: &'e Inner,
    told: Told,
    mode: BulkMode,
    batches: Mutex<Batches>,
    /// Quads per spilled chunk, if the load spills past its memory budget.
    chunk: Option<usize>,
    /// Started with the first spilled chunk; held while one is handed over.
    spiller: Mutex<Option<Spiller>>,
    /// Spilling failed (setting it up, or the thread): the load fails at `finish`.
    spill_failed: Mutex<Option<std::io::Error>>,
    /// The new terms, numbered at `finish`.
    pending: Pending,
    /// Batches [`add`](Self::add) has numbered.
    added: std::sync::atomic::AtomicU32,
    /// What interning a batch works in, kept for the next ones: one per thread adding.
    scratch: Mutex<Vec<BatchScratch>>,
    /// A bulk phase for the load's life (`budgets.huge_pages = "bulk"`), however it ends.
    _huge_pages: HugePagesPhase,
    /// The writer slot. Last, because fields drop in order: a load dropped unfinished joins
    /// its spilling thread and removes the spill directory (`spiller`) before the next load
    /// can start and create its own there (B-303).
    _slot: MutexGuard<'e, ()>,
}

/// Interned quads not yet spilled.
#[derive(Default)]
struct Batches {
    batches: Vec<Vec<EncodedQuad>>,
    quads: usize,
}

impl<'e> BulkLoad<'e> {
    pub(super) fn new(engine: &'e Inner, slot: MutexGuard<'e, ()>, mode: BulkMode) -> Self {
        // The writer slot is held from here on: whether the load can be streamed into the
        // checkpoint (and so spilled) stays as decided now.
        let chunk = engine
            .shared
            .durable
            .as_ref()
            .filter(|_| streamable(engine, mode))
            .and_then(|durable| durable.config.bulk_load_memory)
            // In flight at once: a chunk filling, one being spilled and its sorted copy.
            .map(|budget| (budget as usize / 3 / size_of::<EncodedQuad>()).max(1));
        Self {
            engine,
            told: None,
            mode,
            batches: Mutex::default(),
            chunk,
            spiller: Mutex::new(None),
            spill_failed: Mutex::new(None),
            pending: Pending::default(),
            added: std::sync::atomic::AtomicU32::new(0),
            scratch: Mutex::default(),
            _huge_pages: HugePagesPhase::begin(),
            _slot: slot,
        }
    }

    /// Proof that this load holds the writer slot.
    pub fn writer(&self) -> super::WriterHeld<'_> {
        super::WriterHeld::new()
    }

    /// Interns a program constant under the writer slot, before the load's prefix is
    /// written. Use this when compiling rules for a rebuild over the prepared load. Invariant:
    /// `term` nests within the engine's triple-term limit ([`crate::Dictionary::intern`]).
    pub fn intern(&self, term: nrese_rdf::TermRef<'_>) -> crate::TermId {
        self.engine.shared.dictionary.intern(term)
    }

    /// Whether this load takes a quad whose object is `term` ([`Self::add_at`]'s invariant),
    /// or the refusal of a term nested too deep ([`crate::Dictionary::check_term`]).
    pub fn check_term(&self, term: nrese_rdf::TermRef<'_>) -> Result<(), nrese_rdf::TermTooDeep> {
        self.engine.shared.dictionary.check_term(term)
    }

    /// Adds a batch of quads as the next of this load's own numbering (chunk 0): in the
    /// order the calls come, which is the input's where one thread adds. Invariant: as
    /// [`Self::add_at`]'s, checked before the batch takes its number.
    pub fn add(&self, quads: &[Quad]) {
        self.assert_within_bound(quads);
        let batch = self
            .added
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.add_checked_at(0, batch, quads);
    }

    /// Adds batch `batch` of chunk `chunk` of the input, chunks and their batches numbered
    /// in input order (chunk 0 is [`add`](Self::add)'s): new terms take their ids at
    /// `finish` in the order they first occur so, whatever the threads' order. Callable
    /// from several threads at once. Past the memory budget, it waits while the last
    /// chunk is spilled.
    ///
    /// Invariant: every quad's object is one [`Self::check_term`] takes, and holds no literal of
    /// `rdf:langString` or `rdf:dirLangString` without a language tag; another is the caller's
    /// error, a panic before anything of the batch is interned.
    pub fn add_at(&self, chunk: u32, batch: u32, quads: &[Quad]) {
        self.assert_within_bound(quads);
        self.add_checked_at(chunk, batch, quads);
    }

    /// [`Self::add_at`] for a batch whose objects that are triple terms the caller has had
    /// [`Self::check_term`] take: nothing of the batch is read again, so a batch without
    /// one costs nothing for the bound (the store's bulk readers check each such quad before
    /// they hand its batch over). Only a triple term can nest too deep, and one the check
    /// didn't take is the caller's error, a panic as that term is interned
    /// ([`crate::Dictionary::intern`]).
    ///
    /// Nor is a literal of `rdf:langString` or `rdf:dirLangString` without its language tag
    /// looked for: one would be stored. The caller brings the guarantee that there is none, as
    /// the store's bulk readers do, whose literals have a checked datatype
    /// ([`nrese_rdf::Datatype::new`]); a caller that can't uses [`Self::add_at`].
    pub fn add_checked_at(&self, chunk: u32, batch: u32, quads: &[Quad]) {
        let mut scratch = self.scratch.lock().pop().unwrap_or_default();
        let encoded = self.engine.shared.dictionary.intern_quads_pending(
            quads,
            &self.pending,
            (chunk, batch),
            &mut scratch,
        );
        self.scratch.lock().push(scratch);
        let full = {
            let mut batches = self.batches.lock();
            batches.quads += encoded.len();
            batches.batches.push(encoded);
            self.chunk.is_some_and(|chunk| batches.quads >= chunk)
        };
        if full {
            self.spill(false);
        }
    }

    /// Every quad's object within the bound and without an untagged language string, or a panic
    /// before anything of them is interned: the checked functions' callers hand in such terms.
    fn assert_within_bound(&self, quads: &[Quad]) {
        let dictionary = &self.engine.shared.dictionary;
        for quad in quads {
            let object = quad.object.as_ref();
            dictionary.assert_within_bound(object);
            crate::error::assert_tagged(object);
        }
    }

    /// Hands the batches over to the spilling thread, starting it if needed: all of them
    /// with `rest`, else only once a chunk is full (another thread may have taken it).
    fn spill(&self, rest: bool) {
        let (Some(chunk), Some(durable)) = (self.chunk, &self.engine.shared.durable) else {
            return;
        };
        let mut spiller = self.spiller.lock();
        let batches = {
            let mut batches = self.batches.lock();
            if batches.quads == 0 || (!rest && batches.quads < chunk) {
                return;
            }
            std::mem::take(&mut *batches).batches
        };
        if self.spill_failed.lock().is_some() {
            return;
        }
        if spiller.is_none() {
            match Spiller::start(durable.root()) {
                Ok(started) => *spiller = Some(started),
                Err(error) => {
                    *self.spill_failed.lock() = Some(error);
                    return;
                }
            }
        }
        let sent = spiller
            .as_ref()
            .is_some_and(|spiller| spiller.send(batches));
        if !sent {
            // The thread stopped on an error, which `finish` reports.
            let failed = self.spill_failed.lock().is_some();
            if !failed && let Some(stopped) = spiller.take() {
                let error = match stopped.finish() {
                    Err(error) => error,
                    Ok(_) => std::io::Error::other("the spilling thread stopped"),
                };
                *self.spill_failed.lock() = Some(error);
            }
        }
    }

    /// Publishes the loaded quads as one new revision (see the module docs for durability).
    /// Returns the revision and the asserted and inferred quads added and removed.
    pub fn finish(self) -> EngineResult<CommitSummary> {
        self.finish_with(|_| Ok(None))
    }

    /// The load says what became of it in `told`.
    pub fn tell(&mut self, told: Arc<OutcomeCell>) {
        self.told = Some(told);
    }

    /// [`finish`](Self::finish), calling `before_publish` once the load is known to publish,
    /// under its writer slot and before anything of the new version is written (its
    /// checkpoint) or served. A load that changes nothing, or fails before, doesn't call it;
    /// its error fails the load, nothing published. The certificate it returns is the new
    /// version's, published with it ([`super::Certificate`]; none: the version has none).
    pub fn finish_with(
        self,
        before_publish: impl FnOnce(super::WriterHeld<'_>) -> EngineResult<Option<super::Certificate>>,
    ) -> EngineResult<CommitSummary> {
        let prepared = self.prepare_with(before_publish)?;
        let certificate = prepared.snapshot().certificate().cloned();
        prepared
            .adopt(certificate)
            .map(|finished| finished.summary())
    }

    /// Builds a load without publishing it. The prepared load still holds the writer slot.
    pub fn prepare(self) -> EngineResult<Prepared<'e>> {
        self.prepare_with(|_| Ok(None))
    }

    /// Prepares a load, calling `before_stage` for a changed load before writing its prefix.
    /// The prepared snapshot reads under the callback's certificate.
    pub fn prepare_with(
        self,
        before_stage: impl FnOnce(super::WriterHeld<'_>) -> EngineResult<Option<super::Certificate>>,
    ) -> EngineResult<Prepared<'e>> {
        // A load that spilled sends what is left as its last chunk.
        if self.spiller.lock().is_some() {
            self.spill(true);
        }
        let Self {
            engine,
            told,
            _slot,
            mode,
            batches,
            spiller,
            spill_failed,
            pending,
            scratch,
            _huge_pages,
            ..
        } = self;
        drop(scratch);
        let shared = &engine.shared;
        // No commit can run (writer slot): `base` stays the latest content, though a merge or
        // a mapped checkpoint may replace its runs with the same statements. The new version
        // is built from it without the compaction slot, which `publish` takes to install it:
        // nothing that waits for that slot waits for the load's parallel work.
        let base = shared.snapshot();
        let started = Instant::now();
        let hold = WriteHold {
            engine,
            told,
            _huge_pages,
            slot: _slot,
        };
        let spilled = match (spill_failed.into_inner(), spiller.into_inner()) {
            (Some(error), spiller) => {
                // Joined, its directory gone, while the writer slot is held.
                drop(spiller);
                return Err(EngineError::Io(error));
            }
            (None, Some(spiller)) => Some(spiller.finish()?),
            (None, None) => None,
        };
        let current = base.version();
        let mut spilled = spilled;
        // The batches into one array, each freed once copied (not all held twice).
        let batches = batches.into_inner().batches;
        // What the threads freed while interning (the shards' arrays outgrown by doubling,
        // freed by whichever thread grew them) goes back before the largest allocation:
        // without, LUBM 1000's committed peak was 0.9 GB higher, at this copy.
        crate::memory::release_all();
        let mut quads: Vec<EncodedQuad> = Vec::with_capacity(batches.iter().map(Vec::len).sum());
        // What the copied batches held stays with the threads that interned them until
        // released: without, the batches would count twice at the peak.
        for (i, batch) in batches.into_iter().enumerate() {
            quads.extend_from_slice(&batch);
            if i % RELEASE_EVERY == RELEASE_EVERY - 1 {
                drop(batch);
                crate::memory::release_all();
            }
        }
        // The new terms numbered, the quads (and spilled chunks) renumbered to them.
        nrese_exec::heap::phase("load: numbering");
        let mut renumbered = Ok(());
        shared.dictionary.adopt_pending(pending, |adopted| {
            // The shards' arrays, freed as their texts moved into the segment's arena, go
            // back before any sort or index build (a spilled chunk's here, the quads' after):
            // held, the text would count twice. Here the adoption guard is let go.
            crate::memory::release_all();
            nrese_exec::heap::phase("load: renumbering");
            adopted.renumber(&mut quads);
            if let Some(spill) = spilled.as_mut() {
                renumbered = spill.sort_raw(&|quads: &mut [EncodedQuad]| adopted.renumber(quads));
            }
        });
        renumbered?;
        if let Some(spill) = spilled {
            // A load spills only what it holds: it publishes.
            let certificate = before_stage(super::WriterHeld::new())?;
            return publish_spilled(hold, spill, current, started, certificate);
        }
        // By radix over the bits the ids use ([`nrese_exec::sort`]).
        nrese_exec::heap::phase("load: sorting");
        let kept = nrese_exec::sort::sort_dedup_keys(crate::quad::as_keys_mut(&mut quads));
        quads.truncate(kept);

        // Nothing else in the new version: its permutations go straight into the checkpoint.
        nrese_exec::heap::phase("load: permutations");
        let streamed = streamable(engine, mode);
        let (next, summary) = match mode {
            _ if streamed => {
                let summary = CommitSummary {
                    revision: current.revision + 1,
                    inserted: quads.len() as u64,
                    deleted: current.asserted.len(),
                    inferred_inserted: 0,
                    inferred_deleted: current.inferred.len(),
                    // Replaced by the published version's once it is out.
                    asserted: current.asserted_content,
                };
                let layout = Layout::holding(&quads);
                let next = Next::Streamed {
                    layout,
                    builder: PermutationBuilder::planned(quads, layout.permutations()),
                    revision: summary.revision,
                    stamp: Stamp {
                        previous: current.committed_micros,
                    },
                    dictionary_len: shared.dictionary.len(),
                };
                (next, summary)
            }
            BulkMode::Replace => {
                let summary = CommitSummary {
                    revision: current.revision + 1,
                    inserted: quads.len() as u64,
                    deleted: current.asserted.len(),
                    inferred_inserted: 0,
                    inferred_deleted: current.inferred.len(),
                    // Replaced by the published version's once it is out.
                    asserted: current.asserted_content,
                };
                let next = VersionData {
                    content: super::Content::fresh(),
                    asserted_content: super::AssertedIdentity::fresh(),
                    asserted: IndexVersion::from_quads(Layout::holding(&quads), quads),
                    inferred: IndexVersion::empty(Layout::DefaultGraph),
                    revision: summary.revision,
                    // Stamped as it commits ([`publish`]).
                    committed_micros: None,
                    dictionary_len: shared.dictionary.len(),
                    equality: Default::default(),
                    // An empty inferred stack, kept by no program: read as stored.
                    reading: None,
                    certificate: None,
                    canonical: Default::default(),
                    own: Default::default(),
                };
                let stamp = Stamp {
                    previous: current.committed_micros,
                };
                (Next::Built(next, stamp), summary)
            }
            BulkMode::Append => {
                // Into a store asserting nothing every quad is new: moved, not filtered into
                // a copy, a second array of 32 bytes a quad beside the first while the
                // index is built (DBpedia core's load peaked 2 GB higher, as on main;
                // fleet pm-ib1801-1, 21 Oct 2026).
                let inserts: Vec<EncodedQuad> = match current.asserted.len() {
                    0 => quads,
                    _ => quads
                        .into_par_iter()
                        .filter(|quad| !base.stack_contains(Stack::Asserted, quad))
                        .collect(),
                };
                // Disjointness: newly asserted statements leave the inferred stack.
                let explicit: Vec<EncodedQuad> = match current.inferred.len() {
                    0 => Vec::new(),
                    _ => inserts
                        .par_iter()
                        .filter(|quad| {
                            quad.graph.is_default_graph()
                                && base.stack_contains(Stack::Inferred, quad)
                        })
                        .copied()
                        .collect(),
                };
                let summary = CommitSummary {
                    revision: current.revision + 1,
                    inserted: inserts.len() as u64,
                    deleted: 0,
                    inferred_inserted: 0,
                    inferred_deleted: explicit.len() as u64,
                    // Replaced by the published version's once it is out.
                    asserted: current.asserted_content,
                };
                // The first quad in a named graph turns a default-graph stack into a quad
                // stack.
                let asserted = match Layout::holding(&inserts) {
                    Layout::Quads => current.asserted.with_quads_layout_alone(),
                    Layout::DefaultGraph => current.asserted.clone(),
                };
                let run = Run::from_quads(asserted.layout(), inserts);
                let next = VersionData {
                    content: super::Content::fresh(),
                    asserted_content: super::AssertedIdentity::fresh(),
                    asserted: asserted.with_run(run),
                    inferred: current.inferred.with_delta(&[], &explicit),
                    revision: summary.revision,
                    // Stamped as it commits ([`publish`]).
                    committed_micros: None,
                    dictionary_len: shared.dictionary.len(),
                    equality: Default::default(),
                    // The inferred stack kept (less what is now asserted): read as before.
                    reading: current.reading,
                    certificate: None,
                    canonical: Default::default(),
                    own: Default::default(),
                };
                // It keeps what was there: of unknown time if that is.
                let stamp = Stamp {
                    previous: current.committed_micros,
                };
                (Next::Built(next, stamp), summary)
            }
        };
        if summary.inserted + summary.deleted + summary.inferred_deleted == 0 {
            let summary = CommitSummary {
                revision: current.revision,
                ..summary
            };
            return Ok(Prepared {
                snapshot: candidate(shared, current.copy_data()),
                install: Install::Unchanged,
                summary,
                operation: Operation::None,
                hold,
            });
        }

        let certificate = before_stage(super::WriterHeld::new())?;
        let built = started.elapsed();
        let (data, install) = match next {
            Next::Built(mut data, stamp) => {
                data.certificate = certificate;
                let install = stage_built(shared, &mut data, stamp)?;
                (data, install)
            }
            Next::Streamed {
                layout,
                builder,
                revision,
                stamp,
                dictionary_len,
            } => prepare_streamed(
                shared,
                Source::Memory(builder),
                layout,
                revision,
                stamp,
                dictionary_len,
                certificate,
            )?,
        };
        let summary = CommitSummary {
            asserted: data.asserted_content,
            ..summary
        };
        let snapshot = candidate(shared, data);
        #[cfg(test)]
        if shared.durable.is_some() && !streamed {
            read_checkpoint_candidate(&snapshot);
        }
        Ok(Prepared {
            snapshot,
            install,
            summary,
            operation: Operation::Load { started, built },
            hold,
        })
    }
}

/// Whether a load in `mode` publishes a version holding nothing but the loaded quads,
/// written into the checkpoint permutation by permutation ([`Next::Streamed`]).
fn streamable(engine: &Inner, mode: BulkMode) -> bool {
    let current = engine.shared.snapshot();
    let current = current.version();
    engine
        .shared
        .durable
        .as_ref()
        .is_some_and(|durable| durable.config.map_checkpoints)
        && (mode == BulkMode::Replace || current.asserted.len() + current.inferred.len() == 0)
}

/// [`BulkLoad::finish`] of a load that spilled: its chunks merged into the checkpoint.
fn publish_spilled<'e>(
    hold: WriteHold<'e>,
    spill: Spill,
    current: &Version,
    started: Instant,
    certificate: Option<super::Certificate>,
) -> EngineResult<Prepared<'e>> {
    let shared = &hold.engine.shared;
    let revision = current.revision + 1;
    let dictionary_len = shared.dictionary.len();
    let layout = spill.layout();
    let (data, install) = prepare_streamed(
        shared,
        Source::Spilled(spill),
        layout,
        revision,
        Stamp {
            previous: current.committed_micros,
        },
        dictionary_len,
        certificate,
    )?;
    let summary = CommitSummary {
        revision,
        inserted: data.asserted.len(),
        deleted: current.asserted.len(),
        inferred_inserted: 0,
        inferred_deleted: current.inferred.len(),
        asserted: data.asserted_content,
    };
    Ok(Prepared {
        snapshot: candidate(shared, data),
        install,
        summary,
        operation: Operation::Spilled(started),
        hold,
    })
}

/// The packed permutations of a streamed load.
enum Source {
    /// Sorted in memory.
    Memory(PermutationBuilder),
    /// Merged from chunks on disk.
    Spilled(Spill),
}

impl Source {
    fn packed(&mut self, permutation: Permutation) -> EngineResult<PackedKeys> {
        match self {
            Self::Memory(builder) => Ok(builder.packed(permutation)),
            Self::Spilled(spill) => Ok(spill.merged(permutation)?),
        }
    }
}

/// The version a bulk load publishes.
enum Next {
    /// Built in memory, its time stamped as it commits.
    Built(VersionData, Stamp),
    /// Asserted quads and nothing else: their permutations are built one at a time, each
    /// written to the checkpoint and dropped before the next (durable, `map_checkpoints`).
    /// The load's peak then holds one packed permutation instead of all of them.
    Streamed {
        /// The asserted stack's: the default-graph one unless a quad is in a named graph.
        layout: Layout,
        builder: PermutationBuilder,
        revision: u64,
        stamp: Stamp,
        dictionary_len: u64,
    },
}

/// The time a bulk publication's version takes, stamped as it commits ([`Stamp::take`]): at
/// its checkpoint's end, just before the file is synced and renamed, not when the version was
/// built (a long checkpoint write could then commit after a time it was stamped before).
#[derive(Debug, Clone, Copy)]
struct Stamp {
    /// The time of the version it follows, which a replacement takes too, though it keeps
    /// nothing of it: while that time is unknown, a commit may have been made after any time
    /// the store's clock gives (a legacy store's version 4 log keeps no times, so a reopen
    /// loses them), and no later time is certified.
    previous: Option<u64>,
}

impl Stamp {
    /// The version's times, taken now: the commit is stamped by the store's clock
    /// ([`super::Shared::stamp`]: never before an earlier commit whose time it knows), and the
    /// version's time is the later of that and the previous version's, unknown if that is
    /// ([`later`]). Returns that and the clock ([`checkpoint::Times`]).
    fn take(self, shared: &super::Shared) -> checkpoint::Times {
        let commit = shared.stamp();
        (later(self.previous, Some(commit)), commit)
    }
}

struct WriteHold<'e> {
    engine: &'e Inner,
    told: Told,
    _huge_pages: HugePagesPhase,
    slot: MutexGuard<'e, ()>,
}

enum Operation {
    None,
    Load {
        started: Instant,
        built: std::time::Duration,
    },
    Spilled(Instant),
    Rebuild(Instant),
}

enum Install<'e> {
    Unchanged,
    Reading,
    Version(Stamp, Option<Box<CommitImage<'e>>>),
}

/// An unpublished engine version under the writer slot. Dropping it abandons the
/// publication. A durable load also keeps its checkpoint slot until it is resolved.
pub struct Prepared<'e> {
    // The snapshot must drop before the staged image checks for retained mappings.
    snapshot: Snapshot,
    install: Install<'e>,
    summary: CommitSummary,
    operation: Operation,
    hold: WriteHold<'e>,
}

impl<'e> Prepared<'e> {
    /// The prepared version in its own reading, under its preparation certificate.
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Proof that the writer slot is held for this preparation.
    pub fn writer(&self) -> super::WriterHeld<'_> {
        super::WriterHeld::new()
    }

    /// Its adoption says what became of it in `told`.
    pub fn tell(&mut self, told: Arc<OutcomeCell>) {
        self.hold.told = Some(told);
    }

    /// Rebuilds the inferred stack over this version under the same writer hold. For a
    /// staged load, compile the program with [`BulkLoad::intern`] before preparing the
    /// load so the terms are in the prefix. The rebuild takes over that prefix and its
    /// checkpoint hold.
    pub fn rematerialisation(self) -> Rematerialisation<'e> {
        let Self {
            snapshot,
            install,
            summary,
            operation,
            hold,
        } = self;
        Rematerialisation {
            base: snapshot,
            load: Some(LoadPreparation {
                install,
                summary,
                operation,
            }),
            hold,
        }
    }

    /// Publishes the prepared version and keeps the writer slot until the returned
    /// value is dropped. An unchanged write still checks that the log can acknowledge it.
    ///
    /// The installed version carries `certificate` (`None` leaves it uncertified).
    /// The engine treats the certificates as opaque. The caller must ensure that
    /// the final certificate states the same facts about the rows as the one used
    /// to read the prepared snapshot.
    ///
    /// ```compile_fail
    /// # fn publish(prepared: nrese_engine::Prepared<'_>) {
    /// prepared.adopt().unwrap();
    /// # }
    /// ```
    pub fn adopt(
        self,
        certificate: Option<super::Certificate>,
    ) -> EngineResult<super::Finished<'e>> {
        let Self {
            snapshot,
            install,
            summary,
            operation,
            hold,
        } = self;
        let WriteHold {
            engine,
            told,
            _huge_pages,
            slot,
        } = hold;
        let shared = &engine.shared;
        match install {
            Install::Unchanged => {
                shared.acknowledge_unchanged()?;
                let revision = summary.revision;
                say(&told, Outcome::Unchanged { revision });
            }
            Install::Reading => {
                shared.acknowledge_unchanged()?;
                shared.install(snapshot.version().reading, certificate, &told);
                #[cfg(any(test, feature = "fault-points"))]
                if let Some(durable) = &shared.durable {
                    crate::fault_points::after_bulk_install(durable.root())?;
                }
            }
            Install::Version(stamp, Some(image)) => {
                adopt_staged(shared, *image, snapshot, stamp, certificate, &told)?
            }
            Install::Version(stamp, None) => {
                publish_whole(shared, snapshot, stamp, certificate, &told)?
            }
        }
        match operation {
            Operation::None => return Ok(super::Finished::new(summary, slot)),
            Operation::Load { started, built } => tracing::info!(
                revision = summary.revision,
                inserted = summary.inserted,
                index_build_ms = built.as_millis() as u64,
                checkpoint_ms = (started.elapsed() - built).as_millis() as u64,
                "bulk load published"
            ),
            Operation::Spilled(started) => tracing::info!(
                revision = summary.revision,
                inserted = summary.inserted,
                ms = started.elapsed().as_millis() as u64,
                "bulk load published from spilled chunks"
            ),
            Operation::Rebuild(started) => tracing::info!(
                revision = summary.revision,
                inferred_inserted = summary.inferred_inserted,
                inferred_deleted = summary.inferred_deleted,
                ms = started.elapsed().as_millis() as u64,
                "inferred stack replaced"
            ),
        }
        engine.after_commit(0);
        Ok(super::Finished::new(summary, slot))
    }
}

fn candidate(shared: &super::Shared, data: VersionData) -> Snapshot {
    let reading = data.reading;
    Snapshot::new(
        Arc::new(Version::new(Watch::unwatched(), data)),
        Arc::clone(&shared.dictionary),
        Arc::clone(&shared.statistics),
        reading,
        Arc::clone(&shared.views.read()),
    )
}

#[cfg(test)]
fn read_checkpoint_candidate(snapshot: &Snapshot) {
    crate::durability::fault::IMAGE_READER.with_borrow_mut(|reader| {
        if let Some(read) = reader {
            read(snapshot);
        }
    });
}

fn stage_built<'e>(
    shared: &'e super::Shared,
    data: &mut VersionData,
    stamp: Stamp,
) -> EngineResult<Install<'e>> {
    let Some(durable) = &shared.durable else {
        return Ok(Install::Version(stamp, None));
    };
    let mut image = CommitImage::begin(durable, data.revision)?;
    if let Some(asserted) = image.stage(|| {
        checkpoint::Prefix::stage(
            durable.root(),
            shared.admission.as_ref(),
            data.revision,
            &shared.dictionary,
            data.dictionary_len,
            data.asserted.layout(),
            &mut |p| Ok(data.asserted.packed(p)),
        )
    })? {
        data.asserted = asserted;
    }
    Ok(Install::Version(stamp, Some(Box::new(image))))
}

/// Streams the asserted permutations to the prefix one by one. The load itself still
/// publishes an empty inferred stack, before the store's worker builds its closure.
fn prepare_streamed(
    shared: &super::Shared,
    mut source: Source,
    layout: Layout,
    revision: u64,
    stamp: Stamp,
    dictionary_len: u64,
    certificate: Option<super::Certificate>,
) -> EngineResult<(VersionData, Install<'_>)> {
    let durable = shared.durable.as_ref().expect("a streamed load is durable");
    let mut image = CommitImage::begin(durable, revision)?;
    // Return the freed dictionary and permutation scratch before building the next one.
    crate::memory::release_all();
    let asserted = match image.stage(|| {
        checkpoint::Prefix::stage(
            durable.root(),
            shared.admission.as_ref(),
            revision,
            &shared.dictionary,
            dictionary_len,
            layout,
            &mut |p| {
                crate::memory::release_all();
                Ok(std::borrow::Cow::Owned(source.packed(p)?))
            },
        )
    })? {
        Some(asserted) => asserted,
        None => {
            // Mapping failed. The source is still available, so build the heap
            // stack here without keeping all permutations on the mapped path.
            let packed = layout
                .permutations()
                .iter()
                .map(|&p| Ok((p, source.packed(p)?)))
                .collect::<EngineResult<_>>()?;
            IndexVersion::from_packed(packed).map_err(EngineError::Corruption)?
        }
    };
    let data = VersionData {
        content: super::Content::fresh(),
        asserted_content: super::AssertedIdentity::fresh(),
        asserted,
        inferred: IndexVersion::empty(Layout::DefaultGraph),
        revision,
        committed_micros: None,
        dictionary_len,
        equality: Default::default(),
        reading: None,
        certificate,
        canonical: Default::default(),
        own: Default::default(),
    };
    Ok((data, Install::Version(stamp, Some(Box::new(image)))))
}

fn adopt_staged(
    shared: &super::Shared,
    mut image: CommitImage<'_>,
    snapshot: Snapshot,
    stamp: Stamp,
    certificate: Option<super::Certificate>,
    told: &Told,
) -> EngineResult<()> {
    let mapped = image.map.is_some();
    let _charge = snapshot.preparation_charge();
    let version = snapshot.version();
    let mut data = if mapped {
        version.data_with_stacks(
            IndexVersion::empty(version.asserted.layout()),
            version.inferred.clone(),
        )
    } else {
        version.copy_data()
    };
    data.certificate = certificate;
    // All of our asserted-map holders are gone before the file can be opened for completion.
    drop(snapshot);
    let adopted = image.adopt(&data.inferred, &mut || {
        let times = stamp.take(shared);
        // The file is whole and about to get its name.
        say(told, Outcome::Unknown);
        data.committed_micros = times.0;
        times
    });
    let path = adopted.inspect_err(|error| not_kept(told, error))?;
    shared
        .checkpoints
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = if mapped {
        let (base, [asserted, inferred]) = checkpoint::map_written(&path).map_err(|error| {
            tracing::error!(%error, revision = data.revision, "a committed bulk load's checkpoint could not be mapped");
            let revision = data.revision;
            say(told, Outcome::StoredUnserved { revision });
            EngineError::CommitUnsettled { revision }
        })?;
        data.asserted = asserted;
        data.inferred = inferred;
        Some(base)
    } else {
        None
    };
    install_version(shared, data, told, Some(&mut image), base)
}

/// With no staged image, a rebuild writes its whole image at adoption. In memory it
/// installs the prepared data directly.
fn publish_whole(
    shared: &super::Shared,
    snapshot: Snapshot,
    stamp: Stamp,
    certificate: Option<super::Certificate>,
    told: &Told,
) -> EngineResult<()> {
    let _charge = snapshot.preparation_charge();
    let mut data = snapshot.version().copy_data();
    data.certificate = certificate;
    let Some(durable) = &shared.durable else {
        data.committed_micros = stamp.take(shared).0;
        drop(snapshot);
        return install_version(shared, data, told, None, None);
    };
    #[cfg(test)]
    read_checkpoint_candidate(&snapshot);
    let written = commit_image(durable, data.revision, || {
        checkpoint::write_stamped(
            durable.root(),
            &snapshot,
            shared.admission.as_ref(),
            &mut || {
                let times = stamp.take(shared);
                say(told, Outcome::Unknown);
                data.committed_micros = times.0;
                times
            },
        )
    });
    let (path, mut image) = written.inspect_err(|error| not_kept(told, error))?;
    shared
        .checkpoints
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    drop(snapshot);
    let base = if durable.config.map_checkpoints {
        match checkpoint::map_written(&path) {
            Ok((base, [asserted, inferred])) => {
                data.asserted = asserted;
                data.inferred = inferred;
                Some(base)
            }
            Err(error) => {
                tracing::warn!(%error, "checkpoint not mapped; data stays in memory");
                None
            }
        }
    } else {
        None
    };
    install_version(shared, data, told, Some(&mut image), base)
}

fn install_version(
    shared: &super::Shared,
    data: VersionData,
    told: &Told,
    image: Option<&mut CommitImage<'_>>,
    base: Option<crate::term::dictionary::Base>,
) -> EngineResult<()> {
    let current = shared.versions.load();
    let watch = shared.watch_after_bulk(&current, &data.asserted, data.asserted_content);
    let revision = data.revision;
    let next = Version::new(watch, data);
    drop(current);
    let compaction = shared.versions.compaction_slot.lock();
    let durable = image.as_ref().map(|image| image.durable);
    let mut wal = durable.map(|durable| durable.wal.lock());
    say(told, Outcome::Unknown);
    shared.versions.install(next);
    if let Some(image) = image {
        image.installed();
    }
    #[cfg(test)]
    crate::durability::fault::checkpoint_cut(crate::durability::fault::CheckpointCut::BeforeNote)?;
    say(told, Outcome::Installed { revision });
    if let (Some(durable), Some(wal)) = (durable, wal.as_mut()) {
        release_covered(wal, durable.root(), revision);
    }
    drop(wal);
    drop(compaction);
    shared.versions.notify();
    if let Some(base) = base
        && let Err(error) = shared.dictionary.rebase(base)
    {
        tracing::warn!(%error, "checkpoint dictionary not mapped; it stays in memory");
    }
    #[cfg(any(test, feature = "fault-points"))]
    if let Some(durable) = durable {
        crate::fault_points::after_bulk_install(durable.root())?;
    }
    Ok(())
}

/// A file that failed before it had its name, proven absent ([`CommitImage::write_error`]).
fn not_kept(told: &Told, error: &EngineError) {
    if !matches!(error, EngineError::CommitUnsettled { .. }) {
        say(told, Outcome::NotApplied);
    }
}

fn commit_image(
    durable: &Durable,
    revision: u64,
    write: impl FnOnce() -> EngineResult<PathBuf>,
) -> EngineResult<(PathBuf, CommitImage<'_>)> {
    let image = CommitImage::begin(durable, revision)?;
    let path = write().map_err(|error| image.write_error(error))?;
    Ok((path, image))
}

/// The durable publication's fence and checkpoint hold. Once the WAL has rotated
/// and the fence is armed, every exit before install poisons the log except a clean
/// discard or failed write with the checkpoint proven absent. An unwind or a retained
/// map keeps the fence armed until reopen. A successful install disarms it.
struct CommitImage<'e> {
    durable: &'e Durable,
    revision: u64,
    prefix: Option<checkpoint::Prefix>,
    map: Option<crate::mapped::Map>,
    retained_map: bool,
    pending: Option<PendingInstall<'e>>,
    _checkpoint: MutexGuard<'e, ()>,
}

impl<'e> CommitImage<'e> {
    fn begin(durable: &'e Durable, revision: u64) -> EngineResult<Self> {
        let checkpoint = super::admit(&durable.checkpoint_slot, "checkpoint")?;
        {
            let mut wal = durable.wal.lock();
            wal.settle_names()?;
            wal.rotate(revision)?;
        }
        let image = Self {
            durable,
            revision,
            prefix: None,
            map: None,
            retained_map: false,
            pending: Some(PendingInstall::arm(&durable.wal)),
            _checkpoint: checkpoint,
        };
        #[cfg(test)]
        crate::durability::fault::checkpoint_cut(crate::durability::fault::CheckpointCut::Fenced)?;
        Ok(image)
    }

    fn stage(
        &mut self,
        prefix: impl FnOnce() -> EngineResult<checkpoint::Prefix>,
    ) -> EngineResult<Option<IndexVersion>> {
        let prefix = prefix().map_err(|error| self.write_error(error))?;
        let asserted = if self.durable.config.map_checkpoints {
            match prefix.map_asserted() {
                Ok((map, asserted)) => {
                    self.map = Some(map);
                    Some(asserted)
                }
                Err(error) => {
                    tracing::warn!(%error, "checkpoint not mapped; data stays in memory");
                    None
                }
            }
        } else {
            None
        };
        self.prefix = Some(prefix);
        Ok(asserted)
    }

    fn adopt(
        &mut self,
        inferred: &IndexVersion,
        stamp: &mut dyn FnMut() -> checkpoint::Times,
    ) -> EngineResult<PathBuf> {
        self.unmap();
        if self.retained_map {
            return Err(EngineError::WalPoisoned);
        }
        self.prefix
            .take()
            .expect("staged image")
            .complete(
                self.durable.root(),
                inferred.layout(),
                &mut |p| Ok(inferred.packed(p)),
                stamp,
            )
            .map_err(|error| self.write_error(error))
    }

    fn unmap(&mut self) {
        // The candidate is dropped first; all its packed arrays share this same Arc.
        if let Some(map) = self.map.take()
            && Arc::try_unwrap(map).is_err()
        {
            self.retained_map = true;
            if let Some(prefix) = &mut self.prefix {
                prefix.keep_temporary();
            }
        }
    }

    fn write_error(&self, error: EngineError) -> EngineError {
        let revision = self.revision;
        match checkpoint::placed(self.durable.root(), revision) {
            Ok(false) => error,
            placed => {
                tracing::error!(%error, revision, ?placed, "a bulk publication's outcome is unknown until the engine is reopened");
                EngineError::CommitUnsettled { revision }
            }
        }
    }

    fn installed(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.disarm();
        }
    }
}

impl Drop for CommitImage<'_> {
    fn drop(&mut self) {
        self.unmap();
        drop(self.prefix.take());
        if self.pending.is_some()
            && !self.retained_map
            && !std::thread::panicking()
            && matches!(
                checkpoint::placed(self.durable.root(), self.revision),
                Ok(false)
            )
        {
            self.installed();
        }
    }
}

/// Removes what a published checkpoint at `revision` covers: the log segments before it and
/// the older checkpoints. After the version is installed this is cleanup, not part of the
/// commit, which has happened (its checkpoint is written and synced): a failure keeps those
/// files, which recovery skips (the newest checkpoint and the records after it count), and the
/// next checkpoint that writes removes them. Returning it would report a published commit as
/// failed.
fn release_covered(wal: &mut crate::durability::wal::Wal, root: &std::path::Path, revision: u64) {
    if let Err(error) = wal.release_through(revision) {
        tracing::warn!(%error, revision, "log segments the checkpoint covers kept for now; the next checkpoint releases them");
    }
    if let Err(error) = checkpoint::remove_older_than(root, revision) {
        tracing::warn!(%error, revision, "older checkpoints kept for now; the next checkpoint removes them");
    }
}

/// A rematerialisation in progress: the reasoner reads [`base`](Self::base), computes the
/// complete inferred set, and [`finish`](Self::finish) replaces the inferred stack with it
/// as one revision. The batch counterpart of [`Transaction::insert_inferred`](crate::Transaction::insert_inferred),
/// for initial reasoning after a bulk load and for
/// ruleset changes; durable the way bulk loads are.
///
/// It holds the writer slot for its lifetime, so the base can't change underneath. Dropping
/// it without `finish` aborts it.
pub struct Rematerialisation<'e> {
    base: Snapshot,
    load: Option<LoadPreparation<'e>>,
    hold: WriteHold<'e>,
}

struct LoadPreparation<'e> {
    install: Install<'e>,
    summary: CommitSummary,
    operation: Operation,
}

impl<'e> Rematerialisation<'e> {
    pub(super) fn new(engine: &'e Inner, slot: MutexGuard<'e, ()>) -> Self {
        let base = engine.shared.snapshot();
        Self {
            base,
            load: None,
            hold: WriteHold {
                engine,
                told: None,
                _huge_pages: HugePagesPhase::begin(),
                slot,
            },
        }
    }

    /// The state the inferences are derived from.
    pub fn base(&self) -> &Snapshot {
        &self.base
    }

    /// The id of `term`, interning it: rules mention constants the data may not contain.
    pub fn intern(&self, term: nrese_rdf::TermRef<'_>) -> crate::TermId {
        self.hold.engine.shared.dictionary.intern(term)
    }

    /// Proof that this rematerialisation holds the writer slot.
    pub fn writer(&self) -> super::WriterHeld<'_> {
        super::WriterHeld::new()
    }

    /// The rebuild says what became of it in `told`.
    pub fn tell(&mut self, told: Arc<OutcomeCell>) {
        self.hold.told = Some(told);
    }

    /// Replaces the inferred stack with `inferred` (in the default graph). Statements that
    /// are asserted in the default graph are dropped: the stacks stay disjoint. Returns the
    /// revision and the inferred statements added and removed. The new stack is read as the
    /// one it replaces ([`Self::finish_held`] gives it a reading of its own).
    pub fn finish(self, inferred: Vec<EncodedTriple>) -> EngineResult<CommitSummary> {
        let reading = self.base.version().reading;
        self.finish_held(inferred, reading, None)
            .map(|finished| finished.summary())
    }

    /// [`Self::finish`], keeping the writer slot until the returned [`super::Finished`] drops:
    /// what describes the published inferences (a store's reasoning certificate) is recorded
    /// before any other write can change the data they were computed over. The new stack is
    /// installed with `reading` (`VersionData::reading`), in one install: a reader reads the old
    /// stack in its reading or the new one in this. A stack whose stored rows don't change
    /// still takes `reading`, without a new revision (`Shared::install`). The new stack
    /// carries `certificate` ([`super::Certificate`]). A failure installs nothing.
    pub fn finish_held(
        self,
        inferred: Vec<EncodedTriple>,
        reading: Option<crate::TermId>,
        certificate: Option<super::Certificate>,
    ) -> EngineResult<super::Finished<'e>> {
        self.prepare(inferred, reading, certificate.clone())?
            .adopt(certificate)
    }

    /// Builds the final inferred stack and its reading before publishing. The prepared
    /// view reads under `certificate` and can be discarded under the same writer hold.
    /// Give the certificate to install to [`Prepared::adopt`].
    pub fn prepare(
        self,
        inferred: Vec<EncodedTriple>,
        reading: Option<crate::TermId>,
        certificate: Option<super::Certificate>,
    ) -> EngineResult<Prepared<'e>> {
        let shared = &self.hold.engine.shared;
        let base = &self.base;
        let chained = self
            .load
            .as_ref()
            .filter(|load| matches!(load.install, Install::Version(..)));
        let published = chained.map(|_| shared.snapshot());
        let prior = published.as_ref().unwrap_or(base);
        let budget = chained
            .map(|_| Arc::new(nrese_exec::Budget::unlimited().within(shared.admission.clone())));
        let mut scratch = budget
            .as_ref()
            .map(|budget| nrese_exec::Reservation::new(Arc::clone(budget)));
        if let Some(scratch) = &mut scratch {
            let len = base.dictionary_len();
            if let Some(id) = inferred
                .par_iter()
                .flat_map_iter(|triple| [triple.subject, triple.predicate, triple.object])
                .chain(reading)
                .find_first(|id| id.kind().is_dictionary() && id.payload() >= len)
            {
                return Err(EngineError::UnknownTerm(id.raw()));
            }
            let rows = inferred
                .len()
                .saturating_add(prior.version().inferred.len() as usize);
            scratch.charge(rows.saturating_mul(size_of::<EncodedQuad>()))?;
        }
        // The new stack is built from `base` alone (the writer slot keeps it the latest
        // content) without the compaction slot, which adoption takes to install it: nothing
        // that waits for that slot waits for this parallel work.
        let started = Instant::now();
        // Indexed collection allocates the charged length once. All inferred rows are
        // in the default graph, so a non-default graph marks duplicates until compaction.
        let mut quads: Vec<EncodedQuad> = inferred
            .into_par_iter()
            .map(|triple| {
                let mut quad = triple.in_default_graph();
                if base.stack_contains(Stack::Asserted, &quad) {
                    quad.graph = crate::TermId::from_raw(1);
                }
                quad
            })
            .collect();
        quads.retain(|quad| quad.graph.is_default_graph());
        quads.par_sort_unstable();
        quads.dedup();
        // The stored rows: rows that only read alike (compact and expanded) still change.
        let mut old = Vec::with_capacity(prior.version().inferred.len() as usize);
        let stored = prior.stored();
        old.extend(stored.quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all()));
        old.par_sort_unstable();
        let inserted = quads
            .par_iter()
            .filter(|q| old.binary_search(q).is_err())
            .count();
        let deleted = old
            .par_iter()
            .filter(|q| quads.binary_search(q).is_err())
            .count();
        drop(old);
        let summary = CommitSummary {
            revision: base.revision() + 1,
            inserted: 0,
            deleted: 0,
            inferred_inserted: inserted as u64,
            inferred_deleted: deleted as u64,
            // Rematerialisation keeps the asserted stack.
            asserted: base.asserted_identity(),
        };
        if chained.is_none() && inserted + deleted == 0 {
            let summary = CommitSummary {
                revision: base.revision(),
                ..summary
            };
            let data = VersionData {
                reading,
                certificate,
                ..base.version().copy_data()
            };
            return Ok(Prepared {
                snapshot: candidate(shared, data),
                install: Install::Reading,
                summary,
                operation: Operation::None,
                hold: self.hold,
            });
        }
        let (inferred, reservation) = if let Some(budget) = budget {
            let empty = IndexVersion::empty(Layout::DefaultGraph);
            let mut held = nrese_exec::Reservation::new(Arc::clone(&budget));
            held.charge(
                empty.runs_bytes(1)
                    + crate::term::ChargedArc::<Run>::COST
                    + Snapshot::preparation_charge_overhead(),
            )?;
            let (run, run_charge) =
                Run::from_delta_within_parallel(Layout::DefaultGraph, &quads, &[], &budget)?;
            held.absorb(run_charge);
            (empty.with_run(run), Some(held))
        } else {
            (IndexVersion::from_quads(Layout::DefaultGraph, quads), None)
        };
        // A merge may have replaced the asserted runs since `base` was taken, with the same
        // statements: the latest ones are kept.
        let current = chained.is_none().then(|| shared.snapshot());
        let current = current.as_ref().unwrap_or(base).version();
        debug_assert_eq!(current.revision, base.revision(), "single writer");
        let revision = chained.map_or(summary.revision, |load| load.summary.revision);
        let next = VersionData {
            content: super::Content::fresh(),
            // Rematerialisation: the inferred stack only.
            asserted_content: current.asserted_content,
            asserted: current.asserted.clone(),
            inferred,
            revision,
            // Stamped at adoption.
            committed_micros: None,
            dictionary_len: if chained.is_some() {
                base.dictionary_len()
            } else {
                shared.dictionary.len()
            },
            equality: Default::default(),
            reading,
            certificate,
            canonical: Default::default(),
            own: Default::default(),
        };
        // It keeps the asserted stack: of unknown time if that is.
        let stamp = Stamp {
            previous: current.committed_micros,
        };
        let mut snapshot = candidate(shared, next);
        if let Some(reservation) = reservation {
            snapshot.keep_preparation(reservation);
        }
        let Self { base, load, hold } = self;
        drop(base);
        let (install, summary, operation) = match load {
            Some(load) if matches!(load.install, Install::Version(..)) => {
                let summary = CommitSummary {
                    inferred_inserted: summary.inferred_inserted,
                    inferred_deleted: summary.inferred_deleted,
                    ..load.summary
                };
                (load.install, summary, load.operation)
            }
            _ => (
                Install::Version(stamp, None),
                summary,
                Operation::Rebuild(started),
            ),
        };
        Ok(Prepared {
            snapshot,
            install,
            summary,
            operation,
            hold,
        })
    }
}
