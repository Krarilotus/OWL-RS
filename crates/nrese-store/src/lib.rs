//! `nrese-store` (layer L3): the operations the product offers - query, update, graph
//! store, tell, backup/restore, stats - and the mutation pipeline that owns commit semantics.
//! No HTTP concerns live here. See `docs/ARCHITECTURE.md`.

/// The unit tests' allocator: the system's, counting what measured operations hold against
/// their budgets ([`nrese_exec::measure`]), so that an allocation not charged to its budget
/// fails a test (as `nrese-engine`'s unit tests do).
#[cfg(test)]
#[global_allocator]
static MEASURED: dl::entailment::scratch_lifetime_tests::WatchFrees =
    dl::entailment::scratch_lifetime_tests::WatchFrees;

pub mod access;
pub mod autocomplete;
mod backup;
mod bulk_load;
pub mod catalog;
mod classification;
pub mod config;
mod delta;
pub mod dl;
pub mod draft_check;
mod entailment;
pub mod error;
/// Process-memory measurements and explicit host policy helpers. Store operations use
/// [`StoreConfig::process_memory_bytes`] for their own watches; opening a store does not
/// install a process-wide limit. An embedding host may install that fallback explicitly.
pub use nrese_exec::memory;
pub mod graph_store;
mod graph_store_executor;
#[cfg(all(test, target_os = "linux"))]
mod huge_pages_tests;
pub mod image_backup;
pub mod jobs;
mod language_strings;
mod loader;
mod metadata;
pub mod mutation;
#[cfg(test)]
mod names_on_disk_tests;
pub mod namespaces;
/// The reasoner's random ontologies, for the unit tests here.
#[cfg(test)]
#[path = "../../nrese-reasoner/src/tests/ontology_generator.rs"]
mod ontology_generator;
#[cfg(test)]
mod order_of_names_tests;
mod process_settings;
#[cfg(test)]
mod process_settings_tests;
mod ql_consistency;
pub mod quarantine;
pub mod query;
mod query_executor;
mod rdf_io;
mod reader_facts;
pub mod reasoning;
pub mod reasoning_state;
mod removal;
#[cfg(test)]
mod removal_tests;
mod repairs;
pub mod running;
mod runtime;
pub mod scope;
mod scopes;
pub mod service;
#[allow(
    dead_code,
    reason = "the lifecycle is checked before it is wired to sessions"
)]
mod session_step;
pub mod sessions;
pub mod shacl;
pub mod statements;
mod stats;
mod store_role;
pub mod support;
mod tell;
pub mod update;
mod view;
#[cfg(test)]
mod witness;
#[cfg(test)]
mod write_effect_tests;

pub use backup::{
    DIGEST_PREFIX, DatasetBackupArtifact, DatasetBackupFormat, DatasetExport, DatasetRestoreReport,
    DatasetRestoreRequest,
};
pub use bulk_load::{BulkLoadReport, BulkLoadRequest, LoadProgress};
pub use classification::{ClassificationReport, RealisationReport};
pub use config::{
    DEFAULT_QUERY_CACHE_BYTES, DEFAULT_SHAPES_GRAPH, FederationConfig, GateSeverity, ProcessMemory,
    QlConsistency, QlRewritingMode, ShaclGate, StoreConfig, StoreMode,
};
pub use delta::MutationDeltaPreview;
pub use dl::{DlAnswers, DlConfig, DlConsistency, DlDetail, OutsideProfile};
pub use draft_check::{
    DRAFT_CHECK_PROFILES, DRAFT_CHECK_PROTOCOL, DRAFT_CHECK_PROTOCOL_EARLIER,
    DRAFT_CHECK_PROTOCOLS, DRAFT_CHECK_SEMANTICS, DraftInputs, DraftLimits, DraftOperation,
    DraftOutcome, DraftStatus, DraftTerm, input_hash_mismatch, run_draft_check,
};
pub use entailment::{DlEntailment, Entailment};
pub use error::{IncompleteAnswer, Refusal, StoreError, StoreResult};
pub use graph_store::{
    GraphDeleteReport, GraphReadRequest, GraphReadResult, GraphTarget, GraphWriteReport,
    GraphWriteRequest,
};
pub use image_backup::{
    ImageManifest, prune_wal_archive, read_manifest, restore_image, restore_until,
    restore_until_within,
};
pub use mutation::{
    DeltaPlanner, MutationCommand, MutationCommitReport, MutationError, MutationKind,
    MutationPipeline, MutationReject, MutationTicket, ReasoningRunRecord, RejectAttribution,
    RejectAttributionCandidate, RejectKind, UndecidedCause, UndecidedPolicy, UpdateContext,
};
pub use namespaces::{NamespaceMap, Namespaces};
/// The CPU the binary was built for against the one it runs on, for the server's start.
pub use nrese_engine::cpu;
/// The engine's test hooks, for callers that reach it only through the store (the server's
/// commands).
#[cfg(feature = "fault-points")]
pub use nrese_engine::fault_points;
/// How the process returns freed memory to the system, registered by the binary that picks
/// the allocator.
pub use nrese_engine::memory::set_release as set_memory_release;
/// Durable placement of what recovery reads (a replica's data directory, for the server).
pub use nrese_engine::place;
pub use nrese_engine::{
    Applied, CorpusTuning, DEFAULT_READER_CORPUS_BYTES, EngineError, EngineStats, IndexEncoding,
    LogCounts, LogExpectation, ReadModel, StoreFormat, VocabularyEncoding, WalDamage,
};
pub use nrese_engine::{RestoreReport, RestoreStop};
pub use nrese_shacl::{ValidationReport, ValidationResult};
pub use nrese_sparql::{
    CancellationToken, PlanStep, PlannedStep, QueryEvaluationError, SearchScope,
};
pub use process_settings::{ProcessSettings, apply_process_settings, process_settings};
pub use quarantine::{
    EntryState, InvalidStatements, Outcome, Quarantine, QuarantineFilter, QuarantineItem,
    QuarantinedStatement, Readmission, Repair, Resolution, readmit,
};
pub use query::{
    GraphResultFormat, QueryResultKind, SerializedQueryResult, SolutionsResultFormat,
    SparqlQueryRequest,
};
pub use query_executor::PreparedQuery;
pub use service::Claim;
pub type Explanation = nrese_sparql::Explanation<Claim>;
pub type PlannedQuery = nrese_sparql::PlannedQuery<Claim>;
pub use rdf_io::{ChargedQuads, convert_file, parse_payload};
pub use reasoning::{InferenceStep, MaterialisationReport, OntologyDiagnostic};
pub use reasoning_state::{ConsistencyStatus, ReasoningState, WhyUndecided};
pub use repairs::Repaired;
pub use running::{RunningQueries, RunningQuery};
pub use runtime::Runtime;
pub use scope::{EntryPoint, ReadContext, ReadScope, Requester, WriteScope};
#[cfg(feature = "fault-points")]
pub use service::LoadPanic;
pub use service::{
    Publication, QueryRun, Receipt, ReceiptKind, RecordPublication, SettledInferences, ShaclCause,
    StoreService, SystemStore, WriteEffect,
};
pub use sessions::{SESSION_IDLE, Sessions};
pub use shacl::{
    ShaclGateState, ShaclRefusal, ShaclResultText, ShaclValidation, ShaclValidationRequest,
    ShapesSource, ValidatedGraphs,
};
pub use statements::{RdfPayload, StatementOp, StatementOps, StatementPattern, StatementsRequest};
pub use stats::StoreStats;
pub use store_role::StoreRole;
pub use tell::TellRequest;
pub use update::{SparqlUpdateRequest, UpdateExecutionReport};
