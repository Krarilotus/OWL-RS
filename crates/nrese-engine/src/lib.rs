//! NRESE storage engine (layer L1, see `docs/ARCHITECTURE.md` and ADR-0002).
//!
//! Owns the physical representation of an RDF dataset:
//! - [`term`]: RDF terms ⇄ 64-bit [`TermId`]s (dictionary plus inline canonical values)
//! - [`quad`]: encoded quads, patterns, and which permutation answers which pattern
//! - `index`: immutable sorted runs over seven permutations (four for the inferred stack),
//!   merged with sign-sum visibility, and size-tiered compaction
//! - [`engine`]: the public façade: [`Engine`], MVCC [`Snapshot`]s over an asserted and an
//!   inferred stack ([`ReadModel`]), single-writer [`Transaction`]s with exact deltas, and
//!   inline/background compaction
//! - `durability`: redo WAL, checkpoints and crash recovery behind [`Engine::open`]
//!
//! Not owned here: SPARQL (L2 `nrese-sparql`), reasoning and validation (L2), mutation
//! policy (L3 `nrese-store`), transport (L4). Fix storage-layout, visibility and durability
//! bugs here and nowhere else.

/// The unit tests' allocator: the system's, counting what measured operations hold
/// against their budgets ([`nrese_exec::measure`]), so that an allocation not charged to its
/// budget fails a test.
#[cfg(test)]
#[global_allocator]
static MEASURED: nrese_exec::measure::Measured<std::alloc::System> =
    nrese_exec::measure::Measured(std::alloc::System);
#[cfg(test)]
#[path = "../tests/it/support.rs"]
mod check_tier;
pub mod cpu;
mod durability;
pub mod engine;
pub mod error;
#[cfg(any(test, feature = "fault-points"))]
pub mod fault_points;
mod index;
mod mapped;
pub mod memory;
pub mod quad;
pub mod term;
pub mod visit;
#[cfg(any(test, all(feature = "witness", debug_assertions)))]
pub mod witness;

pub use durability::checkpoint::{check_checkpoint_format, image_revision};
pub use durability::{
    DurabilityConfig, Judge, RESTORE_PENDING, RestoreReport, RestoreStop, StoreFormat, StoreLock,
    SyncPolicy, WalDamage, check_unfinished_restore, last_commit, place,
};
pub use engine::Certificate;
pub use engine::{
    Admission, Applied, AssertedIdentity, BulkLoad, BulkMode, CommitNote, CommitSummary, Content,
    CorpusTuning, Count, CountedSnapshot, DEFAULT_READER_CORPUS_BYTES, Engine, EngineConfig,
    EngineStats, EqualityClasses, Finished, GroupCounts, HeavyGroups, ImageInfo, InferredMask,
    InferredSubset, LogBatch, LogCounts, LogExpectation, NoteError, Outcome, OutcomeCell, OwnState,
    PendingView, PendingWrite, Prepared, PrivateTransaction, ProbeCursor, ReadModel, RecordWriter,
    Rematerialisation, ScanColumns, SearchRefused, Seek, SharedState, Snapshot, SnapshotIdentity,
    TextCorpusStats, TextScope, Transaction, WatchedRef, WriterHeld,
};
pub use error::{EngineError, EngineResult};
pub use index::cursor::SeekStats;
pub use index::{CompactionPolicy, IndexEncoding, TripleVersion, set_index_encoding};
/// Vector literals, metrics and indexes ([`Snapshot::vector_search`]).
pub use nrese_vector as vector;
pub use quad::{EncodedQuad, EncodedTriple, GraphSelector, QuadPattern};
pub use term::vocabulary::{VocabularyEncoding, set_vocabulary_encoding};
pub use term::{
    Dictionary, DictionaryStats, Placement, StringScan, StringTest, TermId, TermKind, TermView,
    TextMatch, TextQuery, VectorQuery, VectorSearchReport, VectorStrategy,
};
pub use visit::{Stopped, Visitor};
