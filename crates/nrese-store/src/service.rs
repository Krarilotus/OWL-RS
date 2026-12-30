use std::fmt;
use std::path::{Path, PathBuf};

use nrese_engine::{Engine, EngineConfig, EngineError, ReadModel, Snapshot, TermId};
use nrese_exec::stop::StopSource;
use nrese_sparql::CancellationToken;

use crate::backup::{DatasetBackupArtifact, DatasetBackupFormat, DatasetExport, export_dataset};
use crate::bulk_load::{BulkLoadReport, BulkLoadRequest, bulk_load};
use crate::config::{StoreConfig, StoreMode};
use crate::dl::query::{Revision, answer, certify_closure, plan_status};
use crate::error::{StoreError, StoreResult};
use crate::graph_store::{GraphReadRequest, GraphReadResult, GraphTarget};
use crate::graph_store_executor::{graph_exists, write_graph};
use crate::loader::preload_ontology;
use crate::mutation::disposition::{Disposition, Route};
use crate::mutation::{MutationCommand, MutationCommitReport};
use crate::ql_consistency::AssessmentStop;
use crate::query::{SerializedQueryResult, SparqlQueryRequest};
use crate::query_executor::{
    PreparedQuery, explain_prepared, parse_error, plan_prepared, run_query,
};
use crate::stats::{StoreStats, collect_stats};
use crate::update::{SparqlUpdateRequest, UpdateExecutionReport};

/// A status header's text as its transport sends it, kept with a cached answer
/// ([`StoreService::run_query_reporting`]).
pub type StatusHeader = Option<std::sync::Arc<str>>;

#[path = "read_claim.rs"]
mod claim;
pub use claim::Claim;
pub(crate) use claim::{Evidence, RulesEntailment};

mod receipt;
mod system_store;
pub(crate) use receipt::{Install, severity};
pub use receipt::{Publication, Receipt, ReceiptKind, RecordPublication, ShaclCause, WriteEffect};
pub use system_store::SystemStore;

/// One run of a prepared query, opened by the store that runs it ([`StoreService::open_run`]),
/// with the memory envelope everything of the run draws on: its evaluations, retained results
/// and DL tasks, and what its transport holds of its output (an answer held whole,
/// [`Self::memory`]). Each run has an envelope of its own and executes once: two runs of one
/// prepared query, at once or one after another, share neither a limit nor a refusal, and
/// nothing else hands a query an envelope. The first, on the preparing runtime, shares its
/// parse's.
pub struct QueryRun {
    store: std::sync::Arc<StoreService>,
    prepared: PreparedQuery,
    memory: nrese_exec::Envelope,
}

impl QueryRun {
    /// The run's envelope, for what its transport holds of its output.
    pub fn memory(&self) -> &nrese_exec::Envelope {
        &self.memory
    }

    /// [`StoreService::run_query_reporting`], as this run.
    pub fn run_reporting(
        self,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Claim, StatusHeader) -> Option<String>,
    ) -> StoreResult<()> {
        self.store
            .run_reporting(&self.prepared, &self.memory, cancellation, out, report)
            .map(|_| ())
    }

    /// [`StoreService::run_query_pending_reporting`], as this run.
    pub fn run_pending_reporting(
        self,
        pending: &crate::StatementsRequest,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Claim, StatusHeader) -> Option<String>,
    ) -> StoreResult<()> {
        let (prepared, memory) = (&self.prepared, &self.memory);
        self.store
            .run_pending_reporting(pending, prepared, memory, cancellation, out, report)
    }

    /// [`StoreService::explain_query`], as this run.
    pub fn explain(self, cancellation: &CancellationToken) -> StoreResult<crate::Explanation> {
        self.store
            .explain_in(&self.prepared, &self.memory, cancellation)
    }

    /// [`StoreService::plan_query`], as this run.
    pub fn plan(self, cancellation: &CancellationToken) -> StoreResult<crate::PlannedQuery> {
        self.store
            .plan_in(&self.prepared, &self.memory, cancellation)
    }
}

/// The dataset and the operations on it. Reads run on an engine snapshot and never wait for
/// writers. Writes go through [`MutationPipeline`](crate::MutationPipeline), which gates
/// them (access, reasoning, consistency, SHACL); the store has no public write that
/// commits around it. Bulk loads, rematerialisation and a replica's log are operations of
/// their own.
#[derive(Clone)]
pub struct StoreService {
    config: StoreConfig,
    /// [`StoreConfig::process_memory_bytes`], found at its first need
    /// ([`Self::process_memory_bytes`]).
    process_memory: crate::ProcessMemory,
    /// What reads the memory the process may use: [`nrese_exec::memory::capacity`], or a
    /// test's.
    capacity: fn() -> nrese_exec::memory::Reading,
    engine: Engine,
    preloaded_ontology: Option<PathBuf>,
    /// Whether the reasoning state file may exist (see [`Self::reasoning_state`]); saves a
    /// file-system call per write once it is gone.
    marker: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When queries are rewritten for OWL 2 QL ([`StoreConfig::ql_rewriting`], or the
    /// repository's own, [`Self::set_ql_rewriting`]).
    ql_mode: std::sync::Arc<std::sync::RwLock<crate::QlRewritingMode>>,
    /// What a classification answers outside OWL 2 DL ([`crate::DlConfig::outside_profile`],
    /// or the repository's own, [`Self::set_outside_profile`]).
    outside_profile: std::sync::Arc<std::sync::RwLock<crate::OutsideProfile>>,
    role: crate::StoreRole,
    /// The latest full materialisation's report (startup, load, ruleset change).
    last_materialisation:
        std::sync::Arc<std::sync::Mutex<Option<crate::reasoning::MaterialisationReport>>>,
    /// What every query gets from the store: the default graph's meaning and the budget
    /// all running queries share.
    settings: crate::query_executor::StoreSettings,
    /// Namespace prefixes for clients ([`crate::namespaces`]).
    namespaces: std::sync::Arc<crate::namespaces::Namespaces>,
    /// Statements bulk loads couldn't read ([`crate::quarantine`]).
    quarantine: std::sync::Arc<crate::quarantine::Quarantine>,
    /// Client transactions ([`crate::sessions`]).
    sessions: std::sync::Arc<crate::sessions::Sessions>,
    /// The queries running now ([`crate::running`]).
    running: std::sync::Arc<crate::running::RunningQueries>,
    /// Inferred statements under graph access ([`crate::support`]).
    supports: std::sync::Arc<crate::support::Supports>,
    /// The `owl2-dl` mode's state ([`crate::dl`]).
    dl: std::sync::Arc<crate::dl::Dl>,
    /// The envelope for OWL 2 QL state held by published read bases.
    ql_kept: std::sync::Arc<nrese_exec::Budget>,
    /// The last QL rewriting made per closure, `owl2-ql`'s and `owl2-rl`'s
    /// ([`Self::rewriting`]).
    ql_rewritings: std::sync::Arc<[std::sync::Mutex<Option<Rewriting>>; 2]>,
    /// Why the store can't serve any more until the server restarts, if it can't
    /// ([`Self::unavailable`]): its state is neither the one before a failed change nor the
    /// one after it. Set once.
    unavailable: std::sync::Arc<std::sync::OnceLock<String>>,
    /// Why the published shapes count is still pending, if a refresh was deferred.
    pub(crate) shapes_deferred: std::sync::Arc<crate::shacl::ShapesDeferred>,
    /// Where the next bulk load panics ([`Self::panic_next_bulk_load`]).
    #[cfg(feature = "fault-points")]
    load_panic: std::sync::Arc<std::sync::Mutex<Option<LoadPanic>>>,
    #[cfg(feature = "fault-points")]
    explanation_work: std::sync::Arc<explanation_work::ExplanationWork>,
}

#[cfg(feature = "fault-points")]
mod explanation_work;
#[cfg(feature = "fault-points")]
pub(crate) use explanation_work::Stage as ExplanationStage;

/// Where a test makes the next bulk load panic ([`StoreService::panic_next_bulk_load`]).
#[cfg(feature = "fault-points")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadPanic {
    /// Before the loader started reading RDF.
    BeforeRead,
    /// In [`StoreService::bulk_load_with`], once the load published, before it returns.
    BeforeReturn,
    /// Where the load's caller calls [`StoreService::load_panic_point`] once it returned.
    AfterReturn,
}

/// The file recording what the inferred stack is exact for ([`crate::reasoning_state`]).
pub(crate) const REASONING_MARKER: &str = "reasoning.state";

/// The most of a contradiction's text the quarantine's line holds: a literal can be megabytes.
const LOGGED_CONTRADICTION_BYTES: usize = 2000;

/// What the store knows about a version's reasoning, published with it in the engine's slot
/// ([`nrese_engine::Certificate`]). Readers access it through [`Certificate::record`].
pub(crate) struct Certificate {
    /// What the inferred stack is exact for, where [`Self::exact`].
    pub(crate) state: crate::ReasoningState,
    /// The state describes the stack of this version.
    pub(crate) exact: bool,
    /// The store vouches for the rows: exact, not a replica, and
    /// made by the rules registered (or, with none registered, as the marker says).
    vouched: bool,
    /// The rules registered made the stack (`ReasoningState::made_by`): only then is `state`'s
    /// violation count the rules' word for this version.
    checked: bool,
    /// A rebuild in this process supplied the assessment, even without registered rules.
    rebuilt_here: bool,
    /// The rules assessed the whole closure.
    assessed: bool,
    /// A check found a clash and the store still holds it in quarantine.
    held: bool,
    /// Whether the rules equated a literal with another term in this version.
    pub(crate) literal: Literal,
    /// The QL rewriting its queries get: the store's for its closure
    /// ([`StoreService::rewriting`]), shared with the store's other publications of that
    /// closure, which a commit that maintains the closure notes its memberships in where its
    /// own record has it. `None`: no rewriting, and nothing noted.
    pub(crate) ql: Ql,
    /// [`nrese_sparql::QueryOptions::equality_closed`].
    pub(crate) equality_closed: bool,
    /// The `owl2-dl` mode's route, and whether user rules run with it ([`crate::dl::Dl`]).
    pub(crate) dl: bool,
    pub(crate) user_rules: bool,
    /// The DL route's lexical witness, unset until that route needs it.
    ill_typed: Option<std::sync::Mutex<IllTyped>>,
}

/// Evidence owned by the published version. The engine attaches it with the stacks, including
/// when a settings change replaces the version at the same revision.
pub(crate) struct PublicationBasis {
    pub(crate) id: u64,
    certificate: Option<Certificate>,
    pub(crate) ql: Option<std::sync::Arc<crate::ql_consistency::QlAssessment>>,
    ql_identity: Option<nrese_engine::AssertedIdentity>,
    pub(crate) ql_held: bool,
    pub(crate) generation: crate::support::Generation,
    /// True when this publication carries no reasoning certificate, no QL assessment, and no
    /// reasoner was ever registered on the store (`!generation.ever`).
    pub(crate) bare_unreasoned: bool,
    dl_route: (bool, bool),
    dl_status: std::sync::Mutex<Option<crate::dl::DlStatus>>,
    /// Set where the upper bound proved the version consistent for a read ([`Self::proof`]).
    proof: std::sync::OnceLock<()>,
    upper: std::sync::Mutex<Option<crate::dl::bounds::Published>>,
    left_out: std::sync::Mutex<Option<Option<String>>>,
    pub(crate) omission: std::sync::Mutex<Option<Option<String>>>,
    /// The read status's annotation-property decision ([`Self::annotations`]), with the
    /// asserted statements it was decided on.
    annotations: std::sync::OnceLock<(nrese_engine::AssertedIdentity, Option<String>)>,
    /// What it tells a reader of every graph ([`crate::reader_facts`]).
    pub(crate) facts: std::sync::Arc<crate::reader_facts::EveryGraphs>,
    shacl_receipt: receipt::PublicationReceipt,
}

impl PublicationBasis {
    /// This basis, just made, for reads under `mode` ([`crate::dl::Dl::mode`]).
    fn under(mut self: std::sync::Arc<Self>, mode: (bool, bool)) -> std::sync::Arc<Self> {
        let basis = std::sync::Arc::get_mut(&mut self).expect("a basis just made is shared");
        basis.dl_route = mode;
        self
    }

    pub(crate) fn of(snapshot: &Snapshot) -> Option<&Self> {
        snapshot.certificate()?.downcast_ref()
    }

    pub(crate) fn ql_at(
        snapshot: &Snapshot,
    ) -> Option<&std::sync::Arc<crate::ql_consistency::QlAssessment>> {
        let assessment = Self::of(snapshot)?.ql.as_ref()?;
        Some(if assessment.is_for(snapshot.asserted_identity()) {
            assessment
        } else {
            tracing::error!("OWL 2 QL assessment does not match the asserted publication");
            crate::ql_consistency::QlAssessment::mismatched_binding()
        })
    }

    pub(crate) fn dl_status(snapshot: &Snapshot) -> Option<crate::dl::DlStatus> {
        Self::of(snapshot)?
            .dl_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn left_out(snapshot: &Snapshot) -> Option<Option<String>> {
        Self::dl_status(snapshot)
            .and_then(|status| status.left_out)
            .or_else(|| {
                Self::of(snapshot)?
                    .left_out
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            })
    }

    /// `decide(snapshot)`, a function of its asserted statements alone, decided once per
    /// publication: kept from the first snapshot that shares the publication's state, and taken by
    /// a snapshot only where it asserts the statements it was decided on (a pending or private one
    /// has its own). A snapshot with a read budget decides for itself alone: its reads may be cut
    /// off. Decided outside the slot: no read waits for another's decision, only for a concurrent
    /// `set` to store its value.
    pub(crate) fn annotations(
        snapshot: &Snapshot,
        decide: fn(&Snapshot) -> Option<String>,
    ) -> Option<String> {
        let at = snapshot.asserted_identity();
        let basis = Self::of(snapshot).filter(|_| !snapshot.has_read_budget());
        let slot = basis.map(|basis| &basis.annotations);
        if let Some((_, kept)) = slot.and_then(|slot| slot.get()).filter(|(of, _)| *of == at) {
            return kept.clone();
        }
        let decided = decide(snapshot);
        if let Some(slot) = slot.filter(|_| snapshot.shared_state().is_some()) {
            let _ = slot.set((at, decided.clone()));
        }
        decided
    }

    /// The ontology's actual diagnostic, which can be known before the consistency verdict.
    pub(crate) fn record_left_out(snapshot: &Snapshot, left_out: Option<String>) {
        if let Some(basis) = Self::of(snapshot) {
            basis
                .left_out
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_or_insert(left_out);
        }
    }

    pub(crate) fn upper(snapshot: &Snapshot) -> Option<crate::dl::bounds::Published> {
        Self::of(snapshot)?
            .upper
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn record_upper(
        snapshot: &Snapshot,
        upper: crate::dl::bounds::Published,
    ) -> crate::dl::bounds::Published {
        let Some(basis) = Self::of(snapshot) else {
            return upper;
        };
        let mut recorded = basis.upper.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = recorded.as_ref().filter(|u| !u.refused()) {
            return existing.clone();
        }
        *recorded = Some(upper.clone());
        upper
    }

    /// Records `status` where the version has none, or an undecided one and `status` is
    /// decided; never back, whichever check (a read's, a write's) ends first.
    pub(crate) fn record_dl(snapshot: &Snapshot, status: crate::dl::DlStatus) {
        let decided = |s: &crate::dl::DlStatus| s.consistency.verdict.decided().is_some();
        if let Some(basis) = Self::of(snapshot) {
            let mut recorded = basis.dl_status.lock().unwrap_or_else(|p| p.into_inner());
            match &*recorded {
                Some(old) if decided(old) || !decided(&status) => {}
                _ => *recorded = Some(status),
            }
        }
    }
}

impl PublicationBasis {
    /// Keeps that the upper bound proved the version consistent for a read.
    pub(crate) fn record_proof(snapshot: &Snapshot) {
        if let Some(basis) = Self::of(snapshot) {
            basis.proof.get_or_init(|| ());
        }
    }

    /// The version's proof as a status, for what the store reports of itself alone. It is no
    /// [`Self::dl_status`]: a commit whose base has one is checked by what it touches, and a read
    /// before a commit must not change what that commit is checked by.
    fn proof(snapshot: &Snapshot) -> Option<crate::dl::DlStatus> {
        Self::of(snapshot)?.proof.get()?;
        Some(crate::dl::DlStatus {
            revision: snapshot.revision(),
            consistency: crate::dl::consistency::Checked {
                verdict: crate::dl::Verdict::Consistent,
                engine: "upper-bound",
                elapsed: std::time::Duration::ZERO,
            },
            left_out: None,
        })
    }
}

/// A version's ill-typed literal, if any: `None` until a search ends.
pub(crate) type IllTyped = Option<Option<nrese_engine::TermId>>;

/// Whether the rules equated a literal with another term ([`Certificate::literal`]): reads of
/// typed values aren't `complete` unless it is `Clear` (`dl::query::withhold`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Literal {
    /// A rebuild, the matching registered rules or, under those, the marker establish that none
    /// were equated.
    Clear,
    /// A rebuild or a commit derived one.
    Set,
    /// Opened from a marker that doesn't say, under rules that may equate literals.
    Unknown,
}

/// What [`Certificate::record`] answers of a version: every verdict a reader gives of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Assessment {
    /// The rules' word: `Unknown` where no record vouched under the rules registered assessed
    /// the version, or on a replica.
    pub(crate) rules: crate::ConsistencyStatus,
    /// The rules' hold: the store isn't ready.
    pub(crate) held: bool,
    /// The rules assessed the whole version. Held and not assessed (a commit in quarantine
    /// before its revalidation, an invalidation): nothing may be answered by the rules.
    pub(crate) assessed: bool,
}

/// What a reader answering by the rules may take as the premise ([`Assessment::premise`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Premise {
    /// The rules' word, as `rules` says it.
    Word,
    /// Held without the rules' word, the whole version assessed (a bare open over a marker
    /// with violations): inconsistent.
    HeldInconsistent,
    /// Held and not assessed: no answer by the rules.
    Unassessed,
}

impl Assessment {
    /// What a reader answering by the rules takes as its premise.
    pub(crate) fn premise(&self) -> Premise {
        match (self.held, self.rules, self.assessed) {
            (true, crate::ConsistencyStatus::Unknown, false) => Premise::Unassessed,
            (true, crate::ConsistencyStatus::Unknown, true) => Premise::HeldInconsistent,
            _ => Premise::Word,
        }
    }
}

/// What a new exact record says beside its state ([`StoreService::certificate`]).
struct Facts {
    literal: Literal,
    held: bool,
    assessed: bool,
    checked: bool,
    rebuilt_here: bool,
}

/// What a read inside a transaction lacks ([`StoreService::assess`]), under `owl2-dl` with
/// [`CLOSURE`]; and where its operations may delete, [`DELETES`].
const PENDING: &str = "a read inside a transaction: its pending operations aren't reasoned over \
                       before the commit";
const CLOSURE: &str = " (the committed closure, no DL bounds)";
const NO_BOUNDS: &str = " (no DL bounds)";
const DELETES: &str = "the pending operations may delete statements whose inferences remain \
                       until the commit";

/// A QL rewriting, shared.
type Rewriting = std::sync::Arc<nrese_sparql::ql::QlRewriting>;

/// A certificate's QL rewriting, if it has one.
type Ql = Option<Rewriting>;

/// The whole-store explanation of an undecided OWL 2 QL verdict.
#[derive(Debug, serde::Serialize)]
pub struct UndecidedReport {
    pub disposition: &'static str,
    #[serde(flatten)]
    pub reason: UndecidedReason,
    pub constructs: Option<Vec<UndecidedConstruct>>,
}

#[derive(Debug, serde::Serialize)]
pub struct UndecidedConstruct {
    pub kind: &'static str,
    pub text: &'static str,
    pub terms: Vec<String>,
    pub count: usize,
    pub decided_by: &'static str,
}

/// The facts and claim reported by repository information.
pub struct PublicationReport {
    pub claim: Claim,
    /// Beside `consistent`, an ontology the data import that isn't loaded, as a query's answer names
    /// it: the word speaks of the loaded data alone. For readers of every graph.
    pub unread_import: Option<String>,
    pub undecided: Option<UndecidedReport>,
    pub quarantined: bool,
    pub violations: Option<usize>,
    pub rule_policy_held: bool,
    pub revision: u64,
    pub stats: StoreStats,
    pub shacl: crate::shacl::ShaclGateState,
    pub dl_mode: bool,
    pub dl_engine: &'static str,
}

/// The justifications found over one publication and the store's assessment of the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementJustification {
    pub mode: crate::reasoning::JustificationMode,
    pub sets: Vec<Vec<crate::reasoning::JustifiedStatement>>,
    pub complete: bool,
    pub verified: Option<bool>,
    pub claim: Claim,
}

/// The explanation shared by a published verdict and a refusal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UndecidedReason {
    pub gate: &'static str,
    pub causes: Vec<&'static str>,
    pub decided_by: &'static str,
}

/// A verdict and its causes, independent of the number of rule matches.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ConsistencyReport {
    pub verdict: &'static str,
    pub causes: Vec<&'static str>,
    /// Beside `consistent`, what it rests on ([`Claim::ground`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ground: Option<&'static str>,
}

impl ConsistencyReport {
    pub(crate) fn of(status: crate::ConsistencyStatus, causes: Vec<&'static str>) -> Self {
        Self {
            verdict: status.as_str(),
            causes,
            ground: None,
        }
    }
}

impl Default for ConsistencyReport {
    fn default() -> Self {
        Self::of(crate::ConsistencyStatus::Unknown, Vec::new())
    }
}

impl Certificate {
    pub(crate) fn uses_owl2_ql(&self) -> bool {
        self.state.ruleset.split('+').next() == Some("owl2-ql")
    }

    /// Whether other rules than OWL 2 RL's made the closure `snapshot` is read with, going by its
    /// record; a user's beside them don't count. A pending snapshot has its base's.
    pub(crate) fn made_by_other_rules(snapshot: &Snapshot) -> bool {
        Self::record(snapshot)
            .is_some_and(|c| c.exact && c.state.ruleset.split('+').next() != Some("owl2-rl"))
    }

    /// Whether `snapshot` carries an exact, unheld, non-compact closure under a ruleset that
    /// closes named-class `rdfs:subClassOf` memberships (`cax-sco` / `rdfs9`).
    pub(crate) fn closes_subclass_memberships(snapshot: &Snapshot) -> bool {
        snapshot.identity().equality.is_none()
            && Self::of(snapshot).is_some_and(|c| {
                c.exact
                    && !c.held
                    && matches!(
                        c.state.ruleset.split('+').next(),
                        Some(
                            "owl2-rl"
                                | "owl2-dl"
                                | "owl-horst"
                                | "rdfs-plus"
                                | "rdfs"
                                | "rdfs-full"
                        )
                    )
            })
    }

    /// The version's reasoning record. A pending snapshot carries its base's record.
    /// A withheld view has only the certificate for producing rows ([`Self::for_rows`]).
    pub(crate) fn record(snapshot: &Snapshot) -> Option<&Self> {
        PublicationBasis::of(snapshot)?.certificate.as_ref()
    }

    /// The QL rewriting the publication `basis` gets, if its record has one: where a commit
    /// publishing it notes its membership changes ([`nrese_sparql::ql::QlRewriting::commit`]).
    pub(crate) fn rewriting_in(basis: &nrese_engine::Certificate) -> Ql {
        let basis = basis.downcast_ref::<PublicationBasis>()?;
        basis.certificate.as_ref()?.ql.clone()
    }

    /// `snapshot`'s record where the store vouches for its rows; any other reads as none.
    pub(crate) fn of(snapshot: &Snapshot) -> Option<&Self> {
        Self::record(snapshot).filter(|c| c.vouched)
    }

    /// The one `snapshot`'s rows are produced under ([`Snapshot::certificate_for_rows`]),
    /// vouched.
    pub(crate) fn for_rows(snapshot: &Snapshot) -> Option<&Self> {
        let rows = snapshot
            .certificate_for_rows()?
            .downcast_ref::<PublicationBasis>()?
            .certificate
            .as_ref()?;
        rows.vouched.then_some(rows)
    }

    /// The version's verdict and hold. Replicas have no rules verdict or hold.
    pub(crate) fn assessment(snapshot: &Snapshot, replica: bool) -> Assessment {
        let Some(record) = Self::record(snapshot) else {
            let rules = crate::ConsistencyStatus::Unknown;
            return Assessment {
                rules,
                held: false,
                assessed: false,
            };
        };
        let word = !replica && record.exact && record.checked && record.assessed;
        Assessment {
            rules: match word {
                true => record.state.consistency(),
                false => crate::ConsistencyStatus::Unknown,
            },
            held: !replica && record.held,
            assessed: record.assessed,
        }
    }

    /// Whether `snapshot` was never reasoned over: no inferred statement, no certificate (not
    /// even one a withheld view keeps for its rows), and no rules in place (`rules`). Anything
    /// else without a certificate is a stack nothing vouches for.
    pub(crate) fn bare(snapshot: &Snapshot, rules: bool) -> bool {
        snapshot.len_in(ReadModel::Inferred) == 0
            && !rules
            && Self::record(snapshot).is_none()
            && Self::for_rows(snapshot).is_none()
    }

    /// Whether `snapshot` reads under `owl2-dl`, and whether user rules run with it: as its
    /// certificate for rows says, else as the mode `dl` is now (a read without one is told
    /// `not-certified` all the same).
    pub(crate) fn route(snapshot: &Snapshot, dl: &crate::dl::Dl) -> (bool, bool) {
        PublicationBasis::of(snapshot)
            .map(|basis| basis.dl_route)
            .or_else(|| Self::for_rows(snapshot).map(|c| (c.dl, c.user_rules)))
            .unwrap_or_else(|| (dl.active(), dl.user_rules()))
    }

    /// The ill-typed literal `data`, this certificate's version, holds: found once, on the first
    /// need of a published snapshot, by one scan (`dl::query::ill_typed`; concurrent needs wait)
    /// that `stop` or the lack of `room` may end, `None` then, kept unset, so the need fails
    /// closed. A pending state reads the cell as it is. `Some(None)` outside `owl2-dl`.
    pub(crate) fn ill_typed(
        &self,
        data: &Snapshot,
        stop: &dyn Fn() -> bool,
        room: Option<&nrese_exec::memory::MemoryWatch>,
    ) -> IllTyped {
        let Some(cell) = &self.ill_typed else {
            return Some(None);
        };
        let mut cell = cell.lock().unwrap_or_else(|p| p.into_inner());
        if cell.is_none() && data.shared_state().is_some() {
            *cell = crate::dl::query::ill_typed(data, stop, room).ok();
        }
        *cell
    }

    /// [`Self::ill_typed`] as far as a need before has found it out: no search, and no wait for
    /// one that runs (`None` then too).
    pub(crate) fn known_ill_typed(&self) -> IllTyped {
        match self.ill_typed.as_ref()?.try_lock() {
            Ok(cell) => *cell,
            Err(std::sync::TryLockError::Poisoned(cell)) => *cell.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

/// The memory stop of one operation ([`StoreService::memory_stop`]).
pub(crate) struct MemoryStop(Option<nrese_exec::memory::MemoryWatch>);

/// A DL operation's deadline and process-memory watch.
pub(crate) struct DlStop {
    pub(crate) deadline: nrese_dl::limits::Deadline,
    pub(crate) memory: MemoryStop,
}

impl DlStop {
    pub(crate) fn reached(&self) -> bool {
        self.deadline.passed() || self.memory.exceeded()
    }
}

impl MemoryStop {
    /// The stop for a process memory limit as found ([`StoreService::process_memory_bytes`]):
    /// none for 0; one that reads as unread where the limit couldn't be found, so the
    /// operation has no room ([`Self::room`]) and stops ([`Self::exceeded`]): fail closed.
    fn of(limit: nrese_exec::memory::Reading) -> Self {
        use nrese_exec::memory::{MemoryWatch, Reading, Unread};
        fn unread() -> Reading {
            Err(Unread::Failed)
        }
        Self(match limit {
            Ok(0) => None,
            Ok(limit) => Some(MemoryWatch::new(limit)),
            Err(_) => Some(MemoryWatch::with_reader(0, unread)),
        })
    }

    pub(crate) fn exceeded(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(nrese_exec::memory::MemoryWatch::exceeded)
    }

    /// The watch, if the operation has one: for an assessment's room ([`AssessmentStop`]).
    pub(crate) fn watch(&self) -> Option<&nrese_exec::memory::MemoryWatch> {
        self.0.as_ref()
    }

    /// What the operation may still take under this watch now
    /// ([`nrese_exec::memory::MemoryWatch::room`]): its room for the reasoner
    /// ([`nrese_reasoner::eval::OperationStop::within`]), which admits by the least of it
    /// and the process's. Without a watch, no bound of its own.
    pub(crate) fn room(&self) -> nrese_exec::memory::Reading {
        self.0
            .as_ref()
            .map_or(Ok(u64::MAX), nrese_exec::memory::MemoryWatch::room)
    }

    /// The error of the operation `interrupted` ended, if memory ended it: this watch's
    /// stop (past its limit, or the memory unread), else by the cause the operation itself
    /// kept: the process limit's stop, or an allocation its room couldn't admit (by the
    /// least of this watch's and the process's limits, [`Self::room`]), named with the
    /// least of those limits set. `None`: its caller stopped it.
    pub(crate) fn error(
        &self,
        interrupted: nrese_reasoner::delta::Interrupted,
    ) -> Option<crate::StoreError> {
        use nrese_exec::memory::MemoryStopCause;
        let limit = || {
            [
                self.0.as_ref().map(nrese_exec::memory::MemoryWatch::limit),
                nrese_exec::memory::process_limit(),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(0)
        };
        let watch = self
            .0
            .as_ref()
            .and_then(|watch| Some((watch.limit(), watch.cause()?)))
            .or_else(|| Some((limit(), interrupted.memory?)));
        match watch {
            Some((limit, MemoryStopCause::Unread)) => {
                Some(crate::StoreError::MemoryUnreadable { limit })
            }
            Some((limit, MemoryStopCause::OverLimit)) => {
                Some(crate::StoreError::ProcessMemoryLimit { limit })
            }
            None => None,
        }
    }
}

impl fmt::Debug for StoreService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreService")
            .field("config", &self.config)
            .field("preloaded_ontology", &self.preloaded_ontology)
            .finish()
    }
}

/// What [`StoreService::settle_inferences`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettledInferences {
    /// Nothing: a replica's inferences are its primary's.
    Replica,
    /// Nothing: they were current.
    Current,
    Rebuilt,
    /// Reasoning is off: this many inferred statements were cleared.
    Cleared(u64),
}

impl StoreService {
    /// Opens the store alone. It knows no rules, so its reads have the inferences as they are
    /// stored: certified where the store's record vouches for them, `not-certified` where the
    /// last write or rebuild didn't finish. A program that reasons opens the store's pipeline
    /// over it ([`crate::MutationPipeline::open`]).
    pub fn new(config: StoreConfig) -> StoreResult<Self> {
        config
            .process_memory_bytes
            .supported(nrese_exec::memory::READS_MEMORY)?;
        let runtime = std::sync::Arc::new(crate::Runtime::for_process(
            config.process_memory_bytes,
            config.total_query_memory_bytes,
        ));
        Self::with_runtime(config, runtime)
    }

    /// Opens a store on resources shared with other stores. A catalog uses this for
    /// every repository; embedded applications can supply the same owner explicitly.
    /// The runtime's budgets apply, not `config.total_query_memory_bytes` or, for what is
    /// charged, `config.process_memory_bytes` (which stays this store's watch).
    pub fn with_runtime(
        config: StoreConfig,
        runtime: std::sync::Arc<crate::Runtime>,
    ) -> StoreResult<Self> {
        Self::open_as(config, runtime, crate::StoreRole::Repository, false)
    }

    /// [`Self::with_runtime`], a store on disk in the directory of a store of `role`; `again`
    /// after a conversion, which one open makes once.
    fn open_as(
        config: StoreConfig,
        runtime: std::sync::Arc<crate::Runtime>,
        role: crate::StoreRole,
        again: bool,
    ) -> StoreResult<Self> {
        config.validate()?;
        let process_memory = config.process_memory_bytes;
        process_memory.supported(nrese_exec::memory::READS_MEMORY)?;
        let claimed = match config.mode {
            StoreMode::InMemory => None,
            StoreMode::OnDisk => Some(crate::store_role::claim(&config.data_dir, role)?),
        };
        // The process's settings, set once (D16-489): a later store's differ and are left. A
        // directory refused leaves them to the first store accepted, so one that is still to be
        // judged sets them then.
        if claimed.as_ref().is_none_or(|(_, says)| *says) {
            crate::process_settings::apply_process_settings(&config);
        }
        let as_found = (config.rules_name_untagged).then_some(nrese_engine::StoreFormat::AsFound);
        let format = as_found.unwrap_or(config.format);
        // Read once; both constructors take the same limit.
        let defaults = EngineConfig {
            max_triple_term_depth: config.max_triple_term_depth,
            // A replica's content comes only from its primary's log, from the open on.
            replica: config.replica,
            compaction_memory: config.compaction_memory(),
            ..EngineConfig::default()
        };
        let engine = match claimed {
            None => Engine::new(defaults)?,
            Some((lock, says)) => {
                let engine_config = EngineConfig {
                    durability: nrese_engine::DurabilityConfig {
                        format,
                        verify_on_open: config.verify_on_open,
                        map_checkpoints: config.map_checkpoints,
                        checkpoint_after_wal_bytes: config.checkpoint_after_wal_bytes,
                        bulk_load_memory: (config.bulk_load_memory_bytes > 0)
                            .then_some(config.bulk_load_memory_bytes),
                        wal_archive: config.wal_archive,
                        wal_damage: config.wal_damage,
                        forget_on_cut: Some(REASONING_MARKER),
                        ..defaults.durability
                    },
                    ..defaults
                };
                let dir = &config.data_dir;
                let mut judged = Ok(());
                let mut judge = |held: &Snapshot| {
                    judged = crate::store_role::judge(dir, role, held)
                        .and_then(|()| crate::store_role::record(dir, role));
                    if judged.is_ok() {
                        crate::process_settings::apply_process_settings(&config);
                    }
                    judged.is_ok()
                };
                let judge: Option<nrese_engine::Judge<'_>> = match says {
                    true => None,
                    false => Some(&mut judge),
                };
                let opened = Engine::open_locked(dir, lock, engine_config, judge);
                judged?;
                opened?
            }
        };
        engine.watch_graph(nrese_rdf::NamedNode::new_unchecked(
            config.shapes_graph.clone(),
        ))?;
        // The canonical views versions keep (canonical equality answers) draw on the
        // memory the queries do.
        engine.set_canonical_view_budget(std::sync::Arc::new(
            nrese_exec::Budget::unlimited().within(runtime.query_memory()),
        ));
        // So do the corpora reader-scoped searches keep, where they are on.
        if config.search_scope == crate::SearchScope::Reader {
            start_reader_corpora(
                &engine,
                &runtime,
                config.reader_corpus_bytes,
                config.reader_corpus_tuning,
            );
        }
        let before = engine.snapshot().revision();
        // At the revision the engine recovered, before anything commits (the ontology's
        // preload may): its readmissions are in effect only where the store holds theirs.
        let quarantine = crate::quarantine::Quarantine::open(
            (config.mode == StoreMode::OnDisk).then_some(config.data_dir.as_path()),
            before,
            &config,
        )?;
        let raises = format == nrese_engine::StoreFormat::Raised && !config.replica;
        if raises && config.mode == StoreMode::OnDisk {
            crate::language_strings::settle_originals(&config.data_dir, before)?;
        }
        let preloaded_ontology = preload_ontology(&engine, &config)?;
        let ql_mode = config.ql_rewriting;
        let outside_profile = config.dl.outside_profile;
        let settings = crate::query_executor::StoreSettings {
            union_default_graph: config.union_default_graph,
            geosparql_stated_only: config.geosparql_stated_only,
            pattern_limits: config.pattern_limits,
            runtime,
            services: std::sync::Arc::default(),
            equality_canonical: config.equality_canonical_answers,
            equality_early_expansion: config.equality_early_expansion,
            result_cache: (config.query_cache_bytes > 0).then(|| {
                std::sync::Arc::new(nrese_sparql::ResultCache::new(config.query_cache_bytes))
            }),
            search_scope: std::sync::Arc::new(std::sync::RwLock::new(config.search_scope)),
            reader_corpus_bytes: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                config.reader_corpus_bytes,
            )),
        };
        let unavailable = std::sync::Arc::<std::sync::OnceLock<String>>::default();
        let namespaces = std::sync::Arc::new(crate::namespaces::Namespaces::open(
            (config.mode == StoreMode::OnDisk).then(|| config.data_dir.clone()),
            std::sync::Arc::clone(&unavailable),
        )?);
        // The support graph sets and restricted views draw on the memory the queries do,
        // as the canonical views.
        let supports = crate::support::Supports::new(std::sync::Arc::new(
            nrese_exec::Budget::unlimited().within(settings.runtime.query_memory()),
        ));
        // So does what client transactions keep between requests.
        let mut sessions = crate::sessions::Sessions::within(
            std::sync::Arc::new(
                nrese_exec::Budget::unlimited().within(settings.runtime.query_memory()),
            ),
            crate::sessions::SESSION_IDLE,
        );
        sessions.update_settings = Some((
            std::sync::Arc::clone(&namespaces),
            std::sync::Arc::clone(&settings.search_scope),
        ));
        // Kept data shares the catalog's query budget without request credit.
        let kept = || {
            std::sync::Arc::new(
                nrese_exec::Envelope::exact(None, settings.runtime.query_memory()).part(),
            )
        };
        engine.charge_statistics_to(kept());
        let ql_kept = kept();
        let dl_kept = kept();
        let service = Self {
            process_memory,
            capacity: nrese_exec::memory::capacity,
            settings,
            namespaces,
            quarantine: std::sync::Arc::new(quarantine),
            sessions: std::sync::Arc::new(sessions),
            running: std::sync::Arc::default(),
            supports: std::sync::Arc::new(supports),
            dl: std::sync::Arc::default(),
            ql_kept,
            ql_rewritings: std::sync::Arc::default(),
            config,
            engine,
            preloaded_ontology,
            marker: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            unavailable,
            ql_mode: std::sync::Arc::new(std::sync::RwLock::new(ql_mode)),
            outside_profile: std::sync::Arc::new(std::sync::RwLock::new(outside_profile)),
            role,
            last_materialisation: std::sync::Arc::default(),
            shapes_deferred: Default::default(),
            #[cfg(feature = "fault-points")]
            load_panic: std::sync::Arc::default(),
            #[cfg(feature = "fault-points")]
            explanation_work: std::sync::Arc::default(),
        };
        // Every store a replica server opens is a replica's from its open on, the default and
        // the catalog's others alike: its `owl2-dl` mode interns no term (the default's
        // dictionary continues the primary's), and its refusals say the replica's sentence.
        if service.config.replica {
            service.dl.set_replica();
        }
        // So are the owl2-dl bounds' U1 and read views (SYN-61), the same way.
        service.dl.bounds.set_kept(dl_kept);
        if service.engine.needs_conversion() && again {
            // That program may have begun a conversion of its own: half of one isn't served.
            return Err(StoreError::Configuration(format!(
                "the store in {} holds language strings without a language again, after they were made plain strings: another program wrote it meanwhile, and the next start converts it",
                service.config.data_dir.display()
            )));
        } else if service.engine.needs_conversion() {
            // Its shapes parse as deep as the kept ones, below.
            let width = rayon::current_num_threads();
            let done = on_stack(width, || service.make_plain())??;
            tracing::warn!("{done}");
            if done.converted > 0 {
                // Closed and opened again, which raises it. The new open asks for itself: between
                // the two the directory is anyone's.
                let config = service.config.clone();
                let runtime = std::sync::Arc::clone(service.runtime());
                drop(service);
                #[cfg(test)]
                hooks::run(&hooks::BETWEEN_OPENS);
                return Self::open_as(config, runtime, role, true);
            }
        }
        let held = as_found.map_or(0, |_| service.untagged_language_strings());
        if held > 0 && !service.config.replica {
            let dir = service.config.data_dir.display();
            tracing::warn!(
                "{held} values of the store in {dir} are language strings without a language, which its rules or the server's name. They stay, and such rules match no plain string by that name. Once neither names one, the next start makes them plain strings"
            );
        }
        // Under the writer slot, as every change of the certificate (Q06 remainder, invariant C).
        let tx = service.engine.transaction_for_marker()?;
        let writer = tx.writer();
        if service.engine.snapshot().revision() != before {
            service.forget_marker(writer)?;
        }
        // The marker, read once, here: the open's record. The reading isn't on disk: the
        // certified stack's is installed before the store is anyone's, with its record. What
        // the marker says of literals counts once the rules that made the stack are registered.
        let generation = service.supports.generation();
        let receipt = Self::OPEN_RECEIPT;
        match service.marker_state() {
            Some(state) => {
                let ql = if service.assesses_ql(&state.ruleset) {
                    let memory = service.memory_stop();
                    service.ql_assessment(
                        tx.base(),
                        &state.ruleset,
                        &service.operation_memory(),
                        AssessmentStop::new(&|| false, &|| memory.exceeded(), memory.watch()),
                        None,
                        std::sync::Arc::clone(&service.ql_kept),
                    )?
                } else {
                    None
                };
                service.certify(
                    &tx,
                    (state, Literal::Unknown),
                    generation,
                    ql,
                    |_| receipt,
                    None,
                );
            }
            None => tx.install_telling(
                None,
                Some(service.read_basis(None, generation, None, None, receipt)),
                None,
            ),
        }
        drop(tx);
        // The kept shapes' constraints and the pinned queries parse as deep as the parser
        // accepts: on a thread of the query stack, not the caller's (ADR-0012). With neither
        // there is nothing to parse, and no thread is built for it.
        let view = service.engine.snapshot();
        if service.config().pinned_queries.is_empty() && !service.has_shapes_to_compile(&view) {
            service.refresh_kept_shapes(&view, &StopSource::none());
        } else {
            drop(view);
            // Shapes compile on one thread; a pinned query runs its parallel parts (a sort)
            // across as many threads as the caller's pool has.
            let width = match service.config().pinned_queries.is_empty() {
                true => 1,
                false => rayon::current_num_threads(),
            };
            on_stack(width, || {
                service.refresh_kept_shapes(&service.engine.snapshot(), &StopSource::none());
                service.pin_configured_queries()
            })??;
        }
        Ok(service)
    }

    /// Installs the state and reading under the writer slot. Recertification carries the
    /// hold and assessment. Without a rebuild in this process literal certainty requires
    /// matching registered rules, and that these cannot equate literals or the marker says that
    /// they didn't.
    fn certify(
        &self,
        tx: &nrese_engine::RecordWriter<'_>,
        (state, literal): (crate::ReasoningState, Literal),
        generation: crate::support::Generation,
        ql: Option<std::sync::Arc<crate::ql_consistency::QlAssessment>>,
        receipt_for: impl FnOnce(Option<TermId>) -> Receipt,
        publication: Option<&RecordPublication>,
    ) {
        let writer = tx.writer();
        let base = Certificate::record(tx.base()).filter(|c| c.exact);
        let hide = self.config.hide_unnamed_classes;
        let registered = generation.rules.as_ref();
        let rebuilt_here = base.is_some_and(|c| c.rebuilt_here);
        let checked = registered.map_or(rebuilt_here, |p| state.made_by(p, hide));
        let none_equated = checked
            && registered.is_some_and(|program| {
                state.literals_clear
                    || !program.may_equate_literals() && state.ruleset == program.name()
            });
        let facts = Facts {
            literal: match literal {
                Literal::Unknown if none_equated => Literal::Clear,
                Literal::Clear if !rebuilt_here && !none_equated => Literal::Unknown,
                literal => literal,
            },
            held: base.map_or(state.violations > 0, |c| c.held),
            assessed: base.is_none_or(|c| c.assessed),
            checked,
            rebuilt_here,
        };
        let reading = self.note_equality(writer, &state);
        let receipt = receipt_for(reading);
        // The same stack recorded again: its rewriting stays where the closure does, from a
        // record the store vouched for. One it didn't (other rules registered) gave its
        // queries no rewriting, so the record made after it starts the rewriting anew.
        let kept = base.filter(|c| c.vouched).and_then(|c| c.ql.clone());
        let certificate = self.certificate(state, facts, &generation, kept, self.dl.mode());
        let ql = ql.map(|ql| (ql, tx.base().asserted_identity()));
        let basis = self.read_basis(
            Some(certificate),
            generation,
            ql,
            PublicationBasis::of(tx.base()),
            receipt,
        );
        tx.install_telling(
            reading,
            Some(basis),
            publication.map(|record| record.cell(receipt)),
        );
    }

    /// The current record made again under the settings now (a registration, the QL setting,
    /// the mode), `edit` applied to its state: nothing where no record describes the stack.
    fn recertify(
        &self,
        tx: &nrese_engine::RecordWriter<'_>,
        generation: crate::support::Generation,
        edit: impl FnOnce(&mut crate::ReasoningState),
        publication: Option<&RecordPublication>,
    ) {
        let record = Certificate::record(tx.base());
        let reading = tx.reading();
        let Some(base) = record.filter(|c| c.exact) else {
            let receipt = self.republication_receipt(reading, reading);
            tx.install_telling(
                reading,
                Some(self.read_basis(
                    Self::without_verdict(record),
                    generation,
                    None,
                    None,
                    receipt,
                )),
                publication.map(|record| record.cell(receipt)),
            );
            return;
        };
        let (mut state, literal) = (base.state.clone(), base.literal);
        edit(&mut state);
        let ql = PublicationBasis::ql_at(tx.base()).cloned();
        self.certify(
            tx,
            (state, literal),
            generation,
            ql,
            |after| self.republication_receipt(reading, after),
            publication,
        );
    }

    pub(crate) fn assesses_ql(&self, ruleset: &str) -> bool {
        self.config.ql_assessment_mode(ruleset) == crate::config::QlAssessmentMode::On
    }

    /// The assessment used by the QL gate and recorded if the candidate publishes.
    pub(crate) fn ql_candidate<'a>(
        &self,
        ruleset: Option<nrese_reasoner::rulesets::Ruleset>,
        tx: &nrese_engine::Transaction<'_>,
        budget: &std::sync::Arc<nrese_exec::Budget>,
        stop: impl FnOnce() -> AssessmentStop<'a>,
    ) -> StoreResult<Option<std::sync::Arc<crate::ql_consistency::QlAssessment>>> {
        if !ruleset.is_some_and(|ruleset| self.assesses_ql(ruleset.name())) {
            return Ok(None);
        }
        let stop = stop();
        stop.check_caller()?;
        let memory_answer = || {
            Some(std::sync::Arc::new(
                crate::ql_consistency::QlAssessment::assessment_memory_stop(),
            ))
        };
        let Some(base) = Certificate::of(tx.base()).filter(|base| base.uses_owl2_ql()) else {
            return Ok(None);
        };
        let previous = PublicationBasis::ql_at(tx.base());
        // An unassessed publication retries only when the store opens or rebuilds.
        if let Some(assessment) = previous.filter(|assessment| assessment.stopped_for_memory()) {
            return Ok(Some(std::sync::Arc::clone(assessment)));
        }
        let started = std::time::Instant::now();
        #[cfg(feature = "fault-points")]
        crate::ql_consistency::witness_skipped("asserted identity reservation", false);
        let publication = tx.asserted_identity_after();
        let room = stop.room();
        let local = stop.run(|stop| {
            Ok(match previous {
                Some(assessment) if assessment.unchanged(tx, stop, room)? => {
                    Some(assessment.for_publication(publication)?)
                }
                Some(assessment) => assessment
                    .maintain(tx, publication, stop, room)?
                    .map(std::sync::Arc::new),
                None => None,
            })
        })?;
        let Ok(local) = local else {
            return Ok(memory_answer());
        };
        let mut ql = if let Some(local) = local {
            tracing::debug!(
                revision = tx.base().revision() + 1,
                asserted = tx.len_in(ReadModel::Asserted),
                assessment_us = started.elapsed().as_micros() as u64,
                charged_bytes = budget.peak(),
                completed = !local.stopped_for_memory(),
                local = true,
                "OWL 2 QL consistency assessed"
            );
            Some(local)
        } else {
            let invalid = stop.run(|stop| match previous {
                Some(assessment) => assessment.invalid_after(tx, stop, room),
                None => Ok(None),
            })?;
            let Ok(invalid) = invalid else {
                return Ok(memory_answer());
            };
            #[cfg(feature = "fault-points")]
            crate::ql_consistency::witness_skipped("assessment pending snapshot", false);
            let snapshot = tx.pending_snapshot_within(budget)?;
            self.ql_assessment(
                &snapshot,
                &base.state.ruleset,
                budget,
                stop,
                invalid,
                std::sync::Arc::clone(&self.ql_kept),
            )?
        };
        if let Some(ql) = ql.as_mut().and_then(std::sync::Arc::get_mut) {
            ql.bind(publication);
        }
        #[cfg(any(debug_assertions, test))]
        if let Some(ql) = ql.as_ref().filter(|ql| !ql.stopped_for_memory()) {
            let mut reference = self
                .ql_assessment(
                    &tx.pending_snapshot(),
                    &base.state.ruleset,
                    &nrese_exec::Budget::unlimited(),
                    stop,
                    None,
                    std::sync::Arc::new(nrese_exec::Budget::unlimited()),
                )?
                .expect("the same QL candidate");
            std::sync::Arc::get_mut(&mut reference)
                .expect("a newly made assessment")
                .bind(publication);
            if !reference.stopped_for_memory() {
                ql.assert_fresh(&reference);
            }
        }
        Ok(ql)
    }

    /// The record a maintained commit `tx` publishes, from its base's: the same stack's state
    /// and settings, with the store's rewriting where the base has one ([`Self::rewriting`]);
    /// its literal mark `Set` where the commit derived a literal equality; the gate's
    /// ill-typed witness, or its own search under the memory stop where
    /// the gate didn't search and the base's witness is known; assessed where the base isn't
    /// held (a commit in quarantine checks only its own facts: the hold carried, not assessed).
    /// `None` where no record describes the base's stack.
    #[allow(
        clippy::too_many_arguments,
        reason = "the evidence belongs to the single next basis"
    )]
    pub(crate) fn successor(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        (literal_equality, witness): (bool, Option<IllTyped>),
        dl_status: Option<crate::dl::DlStatus>,
        dl_upper: Option<crate::dl::bounds::Published>,
        left_out: Option<Option<String>>,
        ql: Option<std::sync::Arc<crate::ql_consistency::QlAssessment>>,
        receipt: Receipt,
        commit_memory: &MemoryStop,
    ) -> Option<nrese_engine::Certificate> {
        let basis = PublicationBasis::of(tx.base())?;
        let finish = |next: std::sync::Arc<PublicationBasis>| -> nrese_engine::Certificate {
            *next.dl_status.lock().unwrap_or_else(|p| p.into_inner()) = dl_status;
            *next.upper.lock().unwrap_or_else(|p| p.into_inner()) = dl_upper;
            *next.left_out.lock().unwrap_or_else(|p| p.into_inner()) = left_out;
            next
        };
        let record = basis.certificate.as_ref();
        let Some(base) = record.filter(|c| c.exact) else {
            let next = self.read_basis(
                Self::without_verdict(record),
                basis.generation.clone(),
                None,
                None,
                receipt,
            );
            return Some(finish(next));
        };
        let ill_typed = base.ill_typed.as_ref().map(|cell| {
            let next = witness.unwrap_or_else(|| {
                let cell = *cell.lock().unwrap_or_else(|p| p.into_inner());
                cell.and_then(|cell| {
                    let (stop, room) = (|| commit_memory.exceeded(), commit_memory.watch());
                    crate::dl::query::ill_typed_after(tx, cell, &stop, room).ok()
                })
            });
            std::sync::Mutex::new(next)
        });
        let mut state = base.state.clone();
        state.literals_clear &= !literal_equality;
        let certificate = Certificate {
            state,
            ql: base.ql.clone(),
            equality_closed: base.equality_closed,
            dl: base.dl,
            user_rules: base.user_rules,
            ill_typed,
            exact: true,
            vouched: base.vouched,
            checked: base.checked,
            rebuilt_here: base.rebuilt_here,
            assessed: !base.held,
            held: base.held,
            literal: if literal_equality {
                Literal::Set
            } else {
                base.literal
            },
        };
        let ql = ql.map(|ql| (ql, tx.asserted_identity_after()));
        let next = self.read_basis(
            Some(certificate),
            basis.generation.clone(),
            ql,
            Some(basis),
            receipt,
        );
        Some(finish(next))
    }

    /// The record a publication that doesn't maintain the inferences carries, by a holder of
    /// the writer slot: no row vouched for, no verdict, the current record's hold kept; `None`
    /// where there is no hold to keep.
    fn withheld(
        &self,
        _writer: nrese_engine::WriterHeld<'_>,
        receipt: Receipt,
    ) -> Option<nrese_engine::Certificate> {
        let current = self.engine.snapshot();
        let certificate = Self::without_verdict(Certificate::record(&current));
        Some(self.read_basis(certificate, self.supports.generation(), None, None, receipt))
    }

    fn without_verdict(record: Option<&Certificate>) -> Option<Certificate> {
        let base = record.filter(|c| c.held)?;
        Some(Certificate {
            state: base.state.clone(),
            ql: None,
            equality_closed: false,
            dl: base.dl,
            user_rules: base.user_rules,
            ill_typed: base.dl.then(Default::default),
            exact: false,
            vouched: false,
            checked: false,
            rebuilt_here: false,
            assessed: false,
            held: true,
            literal: Literal::Unknown,
        })
    }

    /// Whether the store vouches for the stack `state` records: never on a replica (its reads
    /// are told `not-certified`, [`crate::StoreConfig::replica`]), and only where the rules
    /// registered made it ([`Self::use_reasoning_rules`]); with none ever registered (a
    /// library store), as its marker says, its label naming the marker's rules. Once rules
    /// have been registered, clearing them (`None`) vouches for nothing: any remaining stack
    /// is read as stored and told `not-certified` until the rules that made it are registered
    /// again, or it is rebuilt or cleared. A reader of some graphs who sees inferences is
    /// refused with no rules registered all the same: the view of what its graphs support
    /// needs rules to be made at all.
    fn read_basis(
        &self,
        certificate: Option<Certificate>,
        generation: crate::support::Generation,
        ql: Option<(
            std::sync::Arc<crate::ql_consistency::QlAssessment>,
            nrese_engine::AssertedIdentity,
        )>,
        previous: Option<&PublicationBasis>,
        receipt: Receipt,
    ) -> std::sync::Arc<PublicationBasis> {
        #[cfg(feature = "fault-points")]
        crate::ql_consistency::witness_skipped(
            "retained assessment",
            ql.is_none() && self.ql_kept.used() == 0,
        );
        static BASIS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let (ql, ql_identity) = ql.map_or((None, None), |(ql, identity)| {
            debug_assert!(ql.is_for(identity));
            (Some(ql), Some(identity))
        });
        use crate::ql_consistency::Decision::{Exact, Inconsistent, Singleton, Undecided};
        let ql_held = ql.as_ref().is_some_and(|next| match next.decision {
            Exact(_) | Singleton(_) => false,
            Inconsistent(_) => true,
            Undecided(_) => previous
                .filter(|basis| basis.ql_held)
                .and_then(|basis| basis.ql.as_ref())
                .is_some_and(|previous| !next.keys.is_disjoint(&previous.keys)),
        });
        let bare_unreasoned = certificate.is_none() && ql.is_none() && !generation.ever;
        std::sync::Arc::new(PublicationBasis {
            id: BASIS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            certificate,
            ql,
            ql_identity,
            ql_held,
            generation,
            bare_unreasoned,
            dl_route: (self.dl.active(), self.dl.user_rules()),
            dl_status: Default::default(),
            proof: Default::default(),
            upper: Default::default(),
            left_out: Default::default(),
            omission: Default::default(),
            annotations: Default::default(),
            facts: Default::default(),
            shacl_receipt: receipt::PublicationReceipt::new(receipt),
        })
    }

    /// The QL verdict of one asserted view and its own import resolution.
    fn ql_assessment(
        &self,
        snapshot: &Snapshot,
        ruleset: &str,
        budget: &nrese_exec::Budget,
        stop: AssessmentStop<'_>,
        invalid: Option<Option<nrese_engine::TermId>>,
        kept: std::sync::Arc<nrese_exec::Budget>,
    ) -> StoreResult<Option<std::sync::Arc<crate::ql_consistency::QlAssessment>>> {
        let Some(custom_rules) = crate::ql_consistency::QlAssessment::ruleset(ruleset) else {
            return Ok(None);
        };
        #[cfg(feature = "fault-points")]
        crate::ql_consistency::witness_skipped("fresh assessment", false);
        let started = std::time::Instant::now();
        let room = stop.room();
        let assessment = stop
            .run(|stop| {
                let unresolved = crate::dl::query::unread_imports(snapshot, None, stop).collect();
                let binding = crate::ql_consistency::Binding {
                    budget,
                    unresolved: &unresolved,
                    custom_rules,
                };
                crate::ql_consistency::decide_kept(
                    snapshot,
                    binding,
                    stop,
                    invalid,
                    kept,
                    self.config.ql_hub_degree,
                    room,
                )
            })
            .map(|result| {
                result.unwrap_or_else(|_| {
                    crate::ql_consistency::QlAssessment::assessment_memory_stop()
                })
            });
        tracing::debug!(
            revision = snapshot.revision(),
            asserted = snapshot.len_in(ReadModel::Asserted),
            assessment_us = started.elapsed().as_micros() as u64,
            charged_bytes = budget.peak(),
            completed = assessment
                .as_ref()
                .is_ok_and(|value| !value.stopped_for_memory()),
            local = false,
            "OWL 2 QL consistency assessed"
        );
        assessment.map(|assessment| Some(std::sync::Arc::new(assessment)))
    }

    /// A publication made without running the rules carries the current generation and mode
    /// and gives no verdict about the state of its closure. Called under the writer slot.
    pub(crate) fn unreasoned_basis(&self, receipt: Receipt) -> nrese_engine::Certificate {
        self.read_basis(None, self.supports.generation(), None, None, receipt)
    }

    /// `state`'s record of an exact stack under the store's settings and the `owl2-dl` mode
    /// passed in, with `facts`. Whether the recorded reasoning closes the data under
    /// `owl:sameAs` (a ruleset with the equality rules): queries may then rely on it. Its
    /// ill-typed literal isn't looked for until a need asks ([`Certificate::ill_typed`]).
    fn certificate(
        &self,
        state: crate::ReasoningState,
        facts: Facts,
        generation: &crate::support::Generation,
        kept: Ql,
        (dl, user_rules): (bool, bool),
    ) -> Certificate {
        Certificate {
            ql: self.ql_for(&state, kept, dl),
            equality_closed: nrese_reasoner::RuleProgram::closes_equality(&state.ruleset),
            dl,
            user_rules,
            vouched: !self.config.replica
                && generation.vouches_for(&state, self.config.hide_unnamed_classes),
            state,
            ill_typed: dl.then(Default::default),
            exact: true,
            checked: facts.checked,
            rebuilt_here: facts.rebuilt_here,
            assessed: facts.assessed,
            held: facts.held,
            literal: facts.literal,
        }
    }

    /// How the certified stack is read: a stack kept over representatives
    /// (`reasoner.equality = "compact"`) expanded by `owl:sameAs`, else as stored. Its
    /// publication installed that already; the open installs it ([`Self::certify`]).
    fn note_equality(
        &self,
        _writer: nrese_engine::WriterHeld<'_>,
        state: &crate::ReasoningState,
    ) -> Option<nrese_engine::TermId> {
        let closed = nrese_reasoner::RuleProgram::closes_equality(&state.ruleset);
        (closed && state.compact_equality)
            .then(|| {
                self.engine.snapshot().lookup(
                    nrese_rdf::NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#sameAs")
                        .into(),
                )
            })
            .flatten()
    }

    /// Switches the QL rewriting on for a closure it can rewrite over (docs/design/
    /// ql-rewriting.md §4): `owl2-ql` and `owl2-rl` make the data H-complete, `owl2-rl`
    /// with its list rules; the others don't close inverses or the domains of restrictions.
    /// Under `owl2-dl` the bounds give those answers ([`crate::dl`]): no rewriting.
    /// `kept`, the rewriting of the publication this one replaces, stays where its closure is
    /// the one `state` calls for, with what it asked of the data; any other publication
    /// starts the rewriting anew ([`Self::rewriting`]).
    fn ql_for(&self, state: &crate::ReasoningState, kept: Ql, dl: bool) -> Ql {
        use nrese_sparql::ql::Closure;
        let closure = match state.ruleset.as_str() {
            "owl2-rl" => Some(Closure { lists: true }),
            "owl2-ql" => Some(Closure { lists: false }),
            _ => None,
        };
        let closure = closure.filter(|_| self.ql_rewriting().applies_to(&state.ruleset) && !dl);
        kept.filter(|q| Some(q.closure()) == closure)
            .or_else(|| closure.map(|closure| self.rewriting(closure)))
    }

    /// The QL rewriting over `closure` for a publication that starts it anew: with the
    /// compiled schema and the notes of commits the store's rewritings over `closure` share
    /// (kept while the store is open, a cache over the schema's content, right by its key),
    /// but no answers of what the data has (design §3): those live with the publications
    /// that had them, as long as they do. The slot holds a rewriting no publication carries,
    /// which never answers. A read reaches a rewriting through its publication's basis alone,
    /// never as a fallback.
    fn rewriting(&self, closure: nrese_sparql::ql::Closure) -> Rewriting {
        let mut slot = self.ql_rewritings[usize::from(closure.lists)]
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let shared = slot.get_or_insert_with(|| {
            std::sync::Arc::new(nrese_sparql::ql::QlRewriting::new(closure))
        });
        std::sync::Arc::new(shared.without_probes())
    }

    /// When queries are rewritten for OWL 2 QL.
    pub fn ql_rewriting(&self) -> crate::QlRewritingMode {
        *self.ql_mode.read().unwrap_or_else(|p| p.into_inner())
    }

    /// What a classification answers on an input outside OWL 2 DL.
    pub fn outside_profile(&self) -> crate::OutsideProfile {
        *self
            .outside_profile
            .read()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Changes what a classification answers outside OWL 2 DL (a repository's setting): the
    /// classifications that start from now on read it.
    pub fn set_outside_profile(&self, profile: crate::OutsideProfile) {
        *self
            .outside_profile
            .write()
            .unwrap_or_else(|p| p.into_inner()) = profile;
    }

    /// What searches rank and select among ([`crate::StoreConfig::search_scope`]).
    pub fn search_scope(&self) -> crate::SearchScope {
        self.settings.search_scope()
    }

    /// Changes what searches rank and select among (a repository's setting): queries and
    /// updates that start from now on read it; running ones keep theirs. Their cached
    /// results stay apart ([`nrese_sparql::ResultCache`] keys a reader's scope).
    pub fn set_search_scope(&self, scope: crate::SearchScope) {
        let mut current = self
            .settings
            .search_scope
            .write()
            .unwrap_or_else(|p| p.into_inner());
        // Turned on: the corpora the engine keeps for it draw on the queries' memory.
        if scope == crate::SearchScope::Reader && *current != scope {
            self.start_reader_corpora();
        }
        *current = scope;
    }

    /// Changes the bytes a `reader` search scope's corpora may take (a repository's
    /// setting; [`crate::StoreConfig::reader_corpus_bytes`]): searches from now on keep
    /// theirs within it, and the corpora kept so far are let go. Under `global` it is read
    /// when `reader` is turned on.
    pub fn set_reader_corpus_bytes(&self, bytes: usize) {
        // Under the scope's lock: a scope turned on meanwhile reads the new bytes.
        let current = self
            .settings
            .search_scope
            .write()
            .unwrap_or_else(|p| p.into_inner());
        let before = self
            .settings
            .reader_corpus_bytes
            .swap(bytes, std::sync::atomic::Ordering::Relaxed);
        if before != bytes && *current == crate::SearchScope::Reader {
            self.start_reader_corpora();
        }
    }

    /// The bytes a `reader` search scope's corpora may take now.
    pub fn reader_corpus_bytes(&self) -> usize {
        self.settings
            .reader_corpus_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gives the engine's corpora their budget (the setting's bytes within the queries'
    /// memory) and their tuning: reader-scoped searches from now on use them.
    fn start_reader_corpora(&self) {
        start_reader_corpora(
            &self.engine,
            &self.settings.runtime,
            self.reader_corpus_bytes(),
            self.config.reader_corpus_tuning,
        );
    }

    /// Changes when queries are rewritten for OWL 2 QL (a repository's setting), at once.
    /// Under the writer slot: the certificate it reads can't be cleared meanwhile.
    pub fn set_ql_rewriting(&self, mode: crate::QlRewritingMode) {
        self.set_ql_rewriting_recording(mode, None);
    }

    pub(crate) fn set_ql_rewriting_recording(
        &self,
        mode: crate::QlRewritingMode,
        publication: Option<&RecordPublication>,
    ) {
        #[allow(clippy::disallowed_methods)] // the record alone
        let tx = self.engine.transaction_for_record();
        *self.ql_mode.write().unwrap_or_else(|p| p.into_inner()) = mode;
        #[cfg(test)]
        hooks::run(&hooks::AFTER_QL_READ);
        self.recertify(&tx, self.supports.generation(), |_| {}, publication);
        if let Some(record) = publication {
            let _ = record.told(Ok(()));
        }
    }

    /// The store's namespace prefixes ([`crate::namespaces`]).
    pub fn namespaces(&self) -> &crate::namespaces::Namespaces {
        &self.namespaces
    }

    /// Why the store can't serve until the server restarts, if it can't: a change failed
    /// and its state couldn't be brought back to a known one (the reason says which file
    /// and how to repair it). Its server answers every request to it with 503.
    pub fn unavailable(&self) -> Option<&str> {
        self.unavailable.get().map(String::as_str)
    }

    /// The store's [`Self::unavailable`], shared: a server reads it on every request
    /// without taking the store.
    pub fn unavailable_flag(&self) -> std::sync::Arc<std::sync::OnceLock<String>> {
        std::sync::Arc::clone(&self.unavailable)
    }

    /// Makes the store unavailable until a restart, for `why` (the first reason stays).
    pub(crate) fn make_unavailable(&self, why: String) {
        tracing::error!(%why, "store unavailable until the server restarts");
        let _ = self.unavailable.set(why);
    }

    /// The statements bulk loads couldn't read ([`crate::quarantine`]).
    pub fn quarantine(&self) -> &crate::quarantine::Quarantine {
        &self.quarantine
    }

    /// The store's client transactions ([`crate::sessions`]).
    pub fn sessions(&self) -> &crate::sessions::Sessions {
        &self.sessions
    }

    fn marker_path(&self) -> Option<PathBuf> {
        (self.config.mode == StoreMode::OnDisk).then(|| self.config.data_dir.join(REASONING_MARKER))
    }

    /// The marker's state ([`crate::ReasoningState::from_text`]); read by the open only.
    fn marker_state(&self) -> Option<crate::ReasoningState> {
        let text = std::fs::read_to_string(self.marker_path()?).ok()?;
        crate::ReasoningState::from_text(&text)
    }

    /// What the inferred stack is exact for, as the current version's record says
    /// (`Certificate::exact`); `None` if unknown (never materialised, or a write that didn't
    /// maintain the inferences), and for a commit in quarantine until its revalidation's
    /// rebuild assesses the version (held, not assessed): the next commit rebuilds first.
    pub fn reasoning_state(&self) -> Option<crate::ReasoningState> {
        let snapshot = self.engine.snapshot();
        Self::reasoning_state_at(&snapshot).cloned()
    }

    fn reasoning_state_at(snapshot: &Snapshot) -> Option<&crate::ReasoningState> {
        Certificate::record(snapshot)
            .filter(|c| c.exact && c.assessed)
            .map(|c| &c.state)
    }

    /// Whether the data is consistent, starting from the current version's rules assessment
    /// (`Certificate::assessment`; see [`crate::reasoning_state`] for the quarantine this
    /// reports). `Unknown` on a replica, and where no record the rules registered checked
    /// assessed the version. Under `owl2-dl` or `owl2-ql`, also for no clash where the version
    /// holds an ill-typed literal, which OWL 2 doesn't admit, or the search for one, on this
    /// first need, stopped (`Certificate::ill_typed`). A clean OWL 2 QL assessment
    /// remains undecided until a consistency check can decide it. `Inconsistent` where a check
    /// under `owl2-dl` has found the version so.
    pub fn consistency(&self) -> crate::ConsistencyStatus {
        self.publication_claim(&self.engine.snapshot())
            .0
            .consistency()
    }

    /// The claim of `snapshot`'s publication, and the OWL 2 DL status it rests on.
    fn publication_claim(&self, snapshot: &Snapshot) -> (Claim, Option<crate::dl::DlStatus>) {
        let dl = self.known_dl(snapshot);
        let verdict = dl.as_ref().map(|status| status.consistency.verdict.clone());
        let evidence = Evidence::Publication(verdict);
        (self.assess(Revision::Committed(snapshot), evidence), dl)
    }

    /// What a check of `snapshot`'s version under `owl2-dl` found, if one has ended, or a read's
    /// proof of it; none is run.
    fn known_dl(&self, snapshot: &Snapshot) -> Option<crate::dl::DlStatus> {
        let under_dl = Certificate::route(snapshot, &self.dl).0;
        let checked = || PublicationBasis::dl_status(snapshot);
        under_dl.then(|| checked().or_else(|| PublicationBasis::proof(snapshot)))?
    }

    /// Whether a version's known OWL 2 DL `verdict` quarantines it: a clash. Never on a replica: it
    /// takes no write and vouches for no version, so no check records a verdict there.
    pub(crate) fn dl_holds(&self, verdict: Option<&crate::dl::Verdict>) -> bool {
        verdict == Some(&crate::dl::Verdict::Inconsistent)
    }

    /// [`Self::consistency`] of `snapshot`'s version, reusing its literal check when supplied.
    pub(crate) fn consistency_at(
        &self,
        snapshot: &Snapshot,
        witness: Option<IllTyped>,
    ) -> crate::ConsistencyStatus {
        use crate::ConsistencyStatus::{Consistent, Unknown};
        if let Some(ql) = PublicationBasis::ql_at(snapshot) {
            return Certificate::of(snapshot).map_or(Unknown, |_| ql.status());
        }
        let status = Certificate::assessment(snapshot, self.config.replica).rules;
        if !self.config.replica
            && let Some(record) = Certificate::record(snapshot)
            && record.exact
            && record.assessed
            && !record.dl
            && record.uses_owl2_ql()
            && !self.assesses_ql(&record.state.ruleset)
        {
            let rules = match status {
                Unknown if record.state.violations == 0 => return status,
                Unknown => record.state.consistency(),
                _ => status,
            };
            return rules.without_ql_assessment(record.held);
        }
        let Some(certificate) = Certificate::of(snapshot).filter(|_| status == Consistent) else {
            return status;
        };
        let found = witness.unwrap_or_else(|| {
            let memory = self.memory_stop();
            certificate.ill_typed(snapshot, &|| memory.exceeded(), memory.watch())
        });
        match found {
            Some(None) => status,
            _ => Unknown,
        }
    }

    /// The verdict, its OWL 2 QL explanation when available, and quarantine on one snapshot.
    pub fn undecided_report(&self) -> (crate::ConsistencyStatus, Option<UndecidedReport>, bool) {
        let snapshot = self.engine.snapshot();
        let (claim, _) = self.publication_claim(&snapshot);
        let (report, quarantined) = self.disposition_at(&snapshot, &claim);
        (claim.consistency(), report, quarantined)
    }

    /// Tells at the start of `repository` that it is in quarantine, unless a rebuild since the
    /// store's open has.
    pub(crate) fn log_quarantine(&self, repository: &str) {
        let snapshot = self.engine.snapshot();
        if self.last_materialisation().is_none() && self.is_quarantined_in(&snapshot) {
            self.tell_quarantine(&snapshot, Some(repository), None, None);
        }
    }

    /// The one line that tells the quarantine of `snapshot`'s version, and why: with the
    /// `first` contradiction, where the rebuild that found it has one (an undecided OWL 2 QL
    /// verdict has none): the rule, or the OWL 2 QL clash, and the statements or terms it is
    /// about. Only in the log: they may be in graphs a reader can't read.
    fn tell_quarantine(
        &self,
        snapshot: &Snapshot,
        repository: Option<&str>,
        at_least: Option<bool>,
        first: Option<&str>,
    ) {
        let Some(state) = Self::reasoning_state_at(snapshot) else {
            return;
        };
        let ql = PublicationBasis::ql_at(snapshot).filter(|ql| self.ql_quarantines(ql.status()));
        let causes = ql.map(|ql| &ql.report().causes);
        let (ruleset, violations) = (&state.ruleset, state.violations);
        let text = match ql.map_or(state.consistency(), |ql| ql.status()) {
            crate::ConsistencyStatus::Undecided { why, .. } => why.text(violations),
            _ => "the data is inconsistent".to_owned(),
        };
        tracing::error!(
            repository,
            ruleset,
            violations,
            violations_at_least = at_least,
            ?causes,
            first_contradiction = first,
            "{text}; the store is in quarantine until it is repaired"
        );
    }

    fn disposition_at(
        &self,
        snapshot: &Snapshot,
        claim: &Claim,
    ) -> (Option<UndecidedReport>, bool) {
        use crate::{ConsistencyStatus::Undecided, WhyUndecided::OutsideQl};
        let quarantined = self.quarantined_at(snapshot, claim);
        let report = match claim.consistency() {
            Undecided { why: OutsideQl, .. } => {
                let disposition = self.dispose(Route::Published);
                Some(UndecidedReport {
                    disposition: disposition.published_status(),
                    reason: UndecidedReason {
                        gate: "consistency",
                        causes: claim
                            .ql_report()
                            .map_or_else(Vec::new, |report| report.causes.clone()),
                        decided_by: "owl2-dl",
                    },
                    constructs: Self::ql_constructs(snapshot),
                })
            }
            _ => None,
        };
        (report, quarantined)
    }

    fn quarantined_at(&self, snapshot: &Snapshot, claim: &Claim) -> bool {
        let held = Certificate::assessment(snapshot, self.config.replica).held;
        if claim.ql_report().is_none() {
            return held || self.dl_holds(claim.dl_verdict());
        }
        let rule_held = held
            && Certificate::record(snapshot)
                .is_some_and(|record| record.state.ruleset.contains("+custom:"));
        rule_held
            || PublicationBasis::of(snapshot).is_some_and(|basis| basis.ql_held)
            || self.ql_quarantines(claim.consistency())
    }

    /// Whether an OWL 2 QL assessment that ends in `status` quarantines what it is of.
    fn ql_quarantines(&self, status: crate::ConsistencyStatus) -> bool {
        let undecided = matches!(status, crate::ConsistencyStatus::Undecided { .. });
        matches!(status, crate::ConsistencyStatus::Inconsistent { .. })
            || undecided && self.dispose(Route::Published) == Disposition::Quarantined
    }

    fn ql_constructs(snapshot: &Snapshot) -> Option<Vec<UndecidedConstruct>> {
        let basis = PublicationBasis::of(snapshot)?;
        let mut groups = basis
            .certificate
            .as_ref()?
            .ql
            .as_ref()?
            .constructs(snapshot)
            .into_iter()
            .map(|group| UndecidedConstruct {
                kind: group.kind,
                text: group.text,
                terms: group.terms,
                count: group.count,
                decided_by: group.decided_by,
            })
            .collect::<Vec<_>>();
        let assessment = PublicationBasis::ql_at(snapshot)?;
        if !assessment.unresolved.is_empty() {
            let mut terms = assessment
                .unresolved
                .iter()
                .filter_map(|&id| snapshot.decode(id))
                .map(|term| match term {
                    nrese_rdf::Term::NamedNode(iri) => iri.into_string(),
                    term => term.to_string(),
                })
                .collect::<Vec<_>>();
            terms.sort_unstable();
            groups.push(UndecidedConstruct {
                kind: "unread",
                text: "ontology named by an unresolved owl:imports",
                count: assessment.unresolved.len(),
                terms,
                decided_by: "owl2-dl where the input is OWL 2 DL",
            });
        }
        Some(groups)
    }

    /// Whether the store is in quarantine, readable and repairable but not ready: the current
    /// version's record holds a rules clash, a check of it under `owl2-dl` has found one, or the
    /// consistency policy quarantines its undecided OWL 2 QL verdict.
    pub fn is_quarantined(&self) -> bool {
        self.is_quarantined_in(&self.engine.snapshot())
    }

    fn is_quarantined_in(&self, snapshot: &Snapshot) -> bool {
        if PublicationBasis::ql_at(snapshot).is_none() {
            let dl = self.known_dl(snapshot).map(|dl| dl.consistency.verdict);
            let held = Certificate::assessment(snapshot, self.config.replica).held;
            return held || self.dl_holds(dl.as_ref());
        }
        self.quarantined_at(snapshot, &self.publication_claim(snapshot).0)
    }

    /// The answer and metadata for repository information, from a single held publication.
    pub fn publication_report(&self) -> PublicationReport {
        let snapshot = self.engine.snapshot();
        #[cfg(test)]
        hooks::run(&hooks::AFTER_DECIDED);
        let dl_mode = Certificate::route(&snapshot, &self.dl).0;
        let (claim, dl) = self.publication_claim(&snapshot);
        let (undecided, quarantined) = self.disposition_at(&snapshot, &claim);
        let recorded = Certificate::record(&snapshot);
        let rule_policy_held = claim.ql_report().is_some()
            && recorded
                .is_some_and(|record| record.held && record.state.ruleset.contains("+custom:"));
        let violations = match claim.ql_report() {
            Some(_) => recorded.map(|record| record.state.violations),
            // Found by OWL 2 DL alone, before the rules have checked this version.
            None if self.dl_holds(claim.dl_verdict())
                && Certificate::assessment(&snapshot, false).rules
                    == crate::ConsistencyStatus::Unknown =>
            {
                None
            }
            None => match claim.consistency() {
                crate::ConsistencyStatus::Inconsistent { violations }
                | crate::ConsistencyStatus::Undecided { violations, .. } => Some(violations),
                _ => None,
            },
        };
        let unread_import = (claim.consistency() == crate::ConsistencyStatus::Consistent)
            .then(|| crate::dl::query::unread_import(&snapshot, None))
            .flatten()
            .map(|iri| iri.trim_matches(['<', '>']).to_owned());
        PublicationReport {
            claim,
            unread_import,
            undecided,
            quarantined,
            violations,
            rule_policy_held,
            revision: snapshot.revision(),
            stats: collect_stats(&snapshot),
            shacl: self.shacl_gate_state_at(&snapshot),
            dl_mode,
            dl_engine: dl
                .as_ref()
                .map_or("none", |status| status.consistency.engine),
        }
    }

    /// Whether the certificate covers `program` for a holder of the writer slot: no write can
    /// change it, or the data it covers, until the holder lets the slot go. A writer that maintains
    /// the closure checks it here, under its own transaction.
    pub(crate) fn reasoning_is_current_held(
        &self,
        _writer: nrese_engine::WriterHeld<'_>,
        program: &nrese_reasoner::RuleProgram,
    ) -> bool {
        self.reasoning_is_current(program)
    }

    /// Forgets what the inferred stack is exact for, taking the writer slot to do so: no
    /// rematerialisation certifies it meanwhile. Never call it under the slot (it isn't
    /// reentrant): a holder calls `Self::invalidate_held`.
    pub fn invalidate_reasoning(&self) -> StoreResult<()> {
        let tx = self.engine.transaction_for_marker()?;
        let writer = tx.writer();
        // The stack stays, read as it was; the version vouches for nothing, its hold kept.
        let reading = Certificate::record(tx.base())
            .filter(|c| c.exact)
            .and_then(|c| self.note_equality(writer, &c.state));
        let receipt = if self.config.replica {
            Self::REPLICA_RECEIPT
        } else {
            self.republication_receipt(tx.reading(), reading)
        };
        let withheld = self.invalidate_held(writer, receipt)?;
        tx.install_telling(reading, withheld, None);
        Ok(())
    }

    /// [`Self::invalidate_reasoning`] by a holder of the writer slot, before a publication that
    /// doesn't maintain the inferences: the marker goes first ([`Self::forget_marker`]), then
    /// the record that publication is to carry ([`Self::withheld`]) is returned. The record
    /// changes only with a publication, so no reader takes the old one for changed data.
    pub(crate) fn invalidate_held(
        &self,
        writer: nrese_engine::WriterHeld<'_>,
        receipt: Receipt,
    ) -> StoreResult<Option<nrese_engine::Certificate>> {
        #[cfg(test)]
        hooks::run(&hooks::INSIDE_INVALIDATION);
        self.forget_marker(writer)?;
        Ok(self.withheld(writer, receipt))
    }

    /// Removes the marker durably, by a holder of the writer slot: a removal that fails fails
    /// the write before it changes anything, and leaves the current record over the data it
    /// was computed for.
    pub(crate) fn forget_marker(&self, _writer: nrese_engine::WriterHeld<'_>) -> StoreResult<()> {
        use std::sync::atomic::Ordering;
        if self.marker.load(Ordering::Acquire)
            && let Some(path) = self.marker_path()
        {
            // The removal durable too (DUR-3): a marker back after a power loss would claim the
            // inferred stack exact for reasoning it no longer reflects. Gone already (an
            // earlier try whose sync failed) still needs the sync ([`crate::metadata::remove`]).
            // Failed, the file may still be there, or its removal not durable: the next
            // invalidation tries again (the review of 3 October 2026, A4).
            crate::metadata::remove(&path).map_err(crate::error::StoreError::Io)?;
        }
        self.marker.store(false, Ordering::Release);
        Ok(())
    }

    /// Takes back what the marker says of literals, before a commit over `base` that equates two is
    /// logged: a failure fails the commit. A marker removed because the inferences are to change
    /// isn't made again; one that couldn't be written after a rebuild can be, and is true then.
    pub(crate) fn literals_equated(
        &self,
        writer: nrese_engine::WriterHeld<'_>,
        base: &Snapshot,
    ) -> StoreResult<()> {
        let marked = self.marker.load(std::sync::atomic::Ordering::Acquire);
        let record = Certificate::record(base).filter(|c| c.exact && c.state.literals_clear);
        let Some(record) = record.filter(|_| marked) else {
            return Ok(());
        };
        let mut state = record.state.clone();
        state.literals_clear = false;
        self.record_reasoning(writer, &state)
    }

    /// Writes the marker for the inferred stack just published with `state`'s record, still
    /// under the writer slot of its publication ([`nrese_engine::Finished`]): no other write
    /// comes between them.
    fn record_reasoning(
        &self,
        _writer: nrese_engine::WriterHeld<'_>,
        state: &crate::ReasoningState,
    ) -> StoreResult<()> {
        let text = state.to_text();
        let Some(path) = self.marker_path() else {
            return Ok(());
        };
        // "A marker may be in place", before anything is written: a
        // publication that fails after its rename leaves the marker under its name, and the
        // next invalidation must remove it, or refuse, not skip it.
        self.marker
            .store(true, std::sync::atomic::Ordering::Release);
        // Synced and durably named, the store's path included (DUR-3): read
        // at open, a marker lost or short after a power loss would misstate what the inferred
        // stack is exact for.
        crate::metadata::write(&path, text.as_bytes())?;
        Ok(())
    }

    /// Empties the inferred stack (reasoning switched off), forgetting the marker. The rules
    /// no longer run, so their hold goes with the record, and the `owl2-dl` mode with them.
    pub fn clear_inferred(&self) -> StoreResult<u64> {
        self.clear_inferred_recording(None)
    }

    pub(crate) fn clear_inferred_recording(
        &self,
        publication: Option<&RecordPublication>,
    ) -> StoreResult<u64> {
        self.refuse_on_replica()?;
        let rematerialisation = self.engine.try_rematerialisation()?;
        self.forget_marker(rematerialisation.writer())?;
        #[cfg(test)]
        hooks::run(&hooks::BEFORE_CLEAR_PUBLICATION);
        let own = RecordPublication::default();
        let record = publication.unwrap_or(&own);
        let base = rematerialisation.base();
        let bare = Certificate::bare(base, false) && !self.dl.active();
        let (basis, told) = if bare && base.shares_equality(&base.stored()) {
            (base.certificate().cloned(), None)
        } else {
            let receipt = self.rebuild_receipt();
            let generation = self.supports.generation();
            let basis = self.read_basis(None, generation, None, None, receipt);
            let basis: nrese_engine::Certificate = basis.under((false, false));
            (Some(basis), Some(record.cell(receipt)))
        };
        let finished = (rematerialisation.prepare(Vec::new(), None, basis.clone()))
            .and_then(|prepared| prepared.adopt(basis, told));
        let finished = record.told(finished.map_err(StoreError::from))?;
        self.dl.set_active(false, false);
        Ok(finished.summary().inferred_deleted)
    }

    /// Waits until the engine's background maintenance has nothing requested or running
    /// ([`Engine::settle`]), or reports that the worker ended: for measurements of what the
    /// store holds.
    #[doc(hidden)]
    pub fn settle(&self) -> StoreResult<()> {
        self.engine.settle().map_err(Into::into)
    }

    /// The background maintenance worker's recorded error, once it has ended.
    pub fn maintenance_error(&self) -> Option<EngineError> {
        self.engine.maintenance_error()
    }

    pub(crate) fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn config(&self) -> &StoreConfig {
        &self.config
    }

    /// The process memory limit this store watches ([`StoreConfig::process_memory_bytes`]);
    /// 0: none, read nothing. Else found at this first need, from the memory the process may
    /// use, read once per process ([`nrese_exec::memory::capacity`]; a later ask, or another
    /// store's, reads nothing). Opening a store needs it only where the open evaluates
    /// queries ([`StoreConfig::pinned_queries`]), which charge the process's budget. Unread where that memory can't be read: what asked can't be
    /// held to the limit, and stops (fail closed).
    pub fn process_memory_bytes(&self) -> nrese_exec::memory::Reading {
        self.process_memory.bytes_with(self.capacity)
    }

    /// This store reading the memory the process may use with `capacity`.
    #[cfg(test)]
    pub(crate) fn with_capacity(mut self, capacity: fn() -> nrese_exec::memory::Reading) -> Self {
        self.capacity = capacity;
        self
    }

    pub fn preloaded_ontology_path(&self) -> Option<&Path> {
        self.preloaded_ontology.as_deref()
    }

    /// Revision of the latest commit. Persistent in on-disk mode; unchanged by commits
    /// without net effect.
    pub fn current_revision(&self) -> u64 {
        self.engine.snapshot().revision()
    }

    pub fn stats(&self) -> StoreResult<StoreStats> {
        Ok(collect_stats(&self.engine.snapshot()))
    }

    /// The engine's sizes: quads, runs, index and dictionary memory.
    pub fn engine_stats(&self) -> nrese_engine::EngineStats {
        self.engine.stats()
    }

    /// The corpora a `reader` search scope keeps: their bytes against their budget, and how
    /// many were walked or derived; `started` false while none was made.
    pub fn text_corpus_stats(&self) -> nrese_engine::TextCorpusStats {
        self.engine.snapshot().text_corpus_stats()
    }

    /// Every statement in `format` (a backup); for a scope that reads every graph.
    pub fn export_dataset(
        &self,
        scope: &crate::ReadScope,
        format: DatasetBackupFormat,
    ) -> StoreResult<DatasetBackupArtifact> {
        scope.require_all("an export")?;
        export_dataset(&self.engine.snapshot(), format)
    }

    /// An export of the latest snapshot, to be written as it is read
    /// ([`DatasetExport::write`]); for a scope that reads every graph.
    pub fn dataset_export(
        &self,
        scope: &crate::ReadScope,
        format: DatasetBackupFormat,
    ) -> StoreResult<DatasetExport> {
        scope.require_all("an export")?;
        Ok(DatasetExport::of(self.engine.snapshot(), format))
    }

    /// What this store's updates are evaluated with, drawing on `memory`: the request's
    /// envelope, or for a transaction's operations replayed for a read, the reading query's.
    pub(crate) fn update_context<'a>(
        &'a self,
        memory: nrese_exec::Envelope,
        cancellation: &'a CancellationToken,
    ) -> crate::mutation::command::UpdateContext<'a> {
        crate::mutation::command::UpdateContext {
            memory,
            shared: self.settings.runtime.query_memory(),
            cancellation,
            union_default_graph: self.config.union_default_graph,
            geosparql_stated_only: self.config.geosparql_stated_only,
            pattern_limits: self.config.pattern_limits,
            search_scope: self.search_scope(),
            services: self.services(),
            namespaces: self.namespaces.all(),
            supports: std::sync::Arc::clone(&self.supports),
            compilation: self.support_compilation(),
        }
    }

    /// `request` parsed for this store: a prefix it uses without declaring it means what the
    /// store's namespaces bind it to ([`PreparedQuery::parse_with`]). The parse is charged
    /// to an envelope of the request's memory limit within the queries' budget, held until
    /// the prepared query and its runs drop.
    /// Results that may hold RDF 1.2 terms announce it: the query makes or matches them
    /// ([`PreparedQuery::announce_rdf12`]), or a graph the reader reads holds a triple term.
    /// For a reader of every graph that is decided here, on the latest snapshot; for a reader
    /// of some graphs, by its first run on what it reads.
    pub fn prepare_query(&self, request: &SparqlQueryRequest) -> StoreResult<PreparedQuery> {
        let memory = self.settings.envelope(request.memory_limit);
        let namespaces = self.namespaces.all();
        // A refused parse is told as a run's refusal is.
        let mut prepared = PreparedQuery::parse_in(request, Some(&namespaces), Some(&memory))
            .map_err(|error| request.scope.told_refusal(error, &memory))?;
        prepared.hand_over(&self.settings.runtime, memory);
        if PreparedQuery::uses_rdf12(prepared.query()) {
            prepared.announce_rdf12();
        }
        if prepared.access().is_none() {
            prepared.announce_on(&self.engine.snapshot(), None);
        }
        Ok(prepared)
    }

    /// The latest snapshot as a reader with `access` sees it (`None`: every graph): with
    /// `inferred = "supported"`, only the inferred statements its graphs derive
    /// ([`crate::support`]). What making that view reads and builds is charged to the
    /// queries' memory; `Err` if it has no room (never a partial view).
    pub fn read_snapshot(
        &self,
        access: Option<&std::sync::Arc<nrese_sparql::GraphAccess>>,
    ) -> StoreResult<nrese_engine::Snapshot> {
        self.view_of(
            &self.engine.snapshot(),
            access,
            || self.settings.envelope(None),
            None,
        )
    }

    /// [`Self::read_snapshot`] for a request, its view's working memory charged to the
    /// request's envelope, which `memory` gives where a view is made; cancelling the request
    /// (its time running out) stops the view's computation with the request's cancellation
    /// error.
    pub(crate) fn read_snapshot_within(
        &self,
        access: Option<&std::sync::Arc<nrese_sparql::GraphAccess>>,
        memory: impl FnOnce() -> nrese_exec::Envelope,
        cancellation: &CancellationToken,
    ) -> StoreResult<nrese_engine::Snapshot> {
        let read = self.view_of(&self.engine.snapshot(), access, memory, Some(cancellation));
        #[cfg(test)]
        hooks::run(&hooks::AFTER_DECIDED);
        read
    }

    /// [`Self::read_snapshot`] for a statement or graph read (RDF4J, the Graph Store): its
    /// view stops with the read's cancellation. Such a read has no envelope of its own, so
    /// its view's working memory is the queries', as [`Self::read_snapshot`]'s is.
    fn read_snapshot_for(
        &self,
        read: &crate::ReadContext<'_>,
    ) -> StoreResult<nrese_engine::Snapshot> {
        self.read_snapshot_within(
            read.scope.access(),
            || self.settings.envelope(None),
            &read.cancel,
        )
    }

    /// The envelope a statement read's replay of a transaction's pending changes is charged
    /// to: the one its transport holds its answer in, where it holds it
    /// ([`crate::ReadContext::within`]: a reader of every graph's, over HTTP/1.0); else none
    /// of its own, so the queries', as [`Self::read_snapshot`]'s is.
    fn read_memory(&self, read: &crate::ReadContext<'_>) -> nrese_exec::Envelope {
        read.memory
            .clone()
            .unwrap_or_else(|| self.settings.envelope(None))
    }

    /// [`Self::read_snapshot_within`] of `snapshot`, a committed revision
    /// ([`crate::scopes::Layer::committed`]). The unrestricted path (every graph, or no
    /// inferences, or every inference over every named graph) is the snapshot itself: no
    /// support state is read.
    fn view_of(
        &self,
        snapshot: &nrese_engine::Snapshot,
        access: Option<&std::sync::Arc<nrese_sparql::GraphAccess>>,
        memory: impl FnOnce() -> nrese_exec::Envelope,
        cancellation: Option<&CancellationToken>,
    ) -> StoreResult<nrese_engine::Snapshot> {
        let read = self.read_of(snapshot, access, memory, cancellation);
        read.map(|(view, _)| view)
    }

    /// [`Self::view_of`], with what is kept of what the view tells its reader.
    fn read_of(
        &self,
        snapshot: &nrese_engine::Snapshot,
        access: Option<&std::sync::Arc<nrese_sparql::GraphAccess>>,
        memory: impl FnOnce() -> nrese_exec::Envelope,
        cancellation: Option<&CancellationToken>,
    ) -> StoreResult<crate::scopes::Read> {
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(ExplanationStage::ViewAdmission);
        let rights = crate::ReadScope::of(access.cloned());
        let own = std::cell::OnceCell::new();
        let means = || self.means(own.get_or_init(memory), cancellation);
        match crate::scopes::resolve(means, &rights, None).layer {
            Some(layer) => Ok(layer.read(snapshot)?),
            None => Ok((snapshot.clone(), None)),
        }
    }

    /// What this store makes a read's layer with ([`crate::scopes::resolve`]).
    fn means<'a>(
        &'a self,
        memory: &'a nrese_exec::Envelope,
        cancellation: Option<&'a CancellationToken>,
    ) -> crate::scopes::Means<'a> {
        crate::scopes::Means {
            supports: &self.supports,
            compilation: self.support_compilation(),
            memory,
            cancellation,
        }
    }

    fn query_view(
        &self,
        base: &Snapshot,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancel: &CancellationToken,
    ) -> StoreResult<crate::scopes::Read> {
        #[cfg(test)]
        if let Some(view) = hooks::QUERY_VIEW.with_borrow_mut(Option::take) {
            return Ok((view(base), None));
        }
        let means = || self.means(memory, Some(cancel));
        let Some(layer) = crate::scopes::of_dataset_query(means, prepared) else {
            return self.read_of(base, prepared.access(), || memory.clone(), Some(cancel));
        };
        let view = layer.scoped(base, prepared.read_model())?;
        self.refuse_exact(prepared, base, || {
            let at = Revision::View {
                base,
                snapshot: &view,
                facts: None,
                memory: Some(memory),
            };
            self.status_outside_dl(prepared, None, at, None)
        })?;
        Ok((view, None))
    }

    pub(crate) fn support_compilation(&self) -> crate::support::Compilation {
        crate::support::Compilation {
            hide_unnamed_classes: self.config.hide_unnamed_classes,
            by_representatives: self.config.equality_by_representatives,
            compact: self.config.equality_compact,
            cap: self.config.support_sets,
            replica: self.dl.replica(),
        }
    }

    /// Computes the support graph sets of the latest revision on a thread of their own,
    /// so the first read under `inferred = "supported"` doesn't wait for them (at start,
    /// when the policy turns to it; the store does it itself after a rematerialisation
    /// while readers use them). Returns at once.
    pub fn prepare_support_sets(&self) {
        self.supports.prepare(
            self.engine.snapshot(),
            self.support_compilation(),
            self.settings.envelope(None),
        );
    }

    /// Inferred statements under graph access ([`crate::support`]): the mutation pipeline
    /// reports its commits to it.
    pub(crate) fn supports(&self) -> &std::sync::Arc<crate::support::Supports> {
        &self.supports
    }

    /// How the support graph sets of [`Self::read_snapshot`] were obtained so far.
    pub fn support_statistics(&self) -> crate::support::SupportStatistics {
        self.supports.statistics()
    }

    /// The rules the inferred stack is maintained with (reasoner v2; `None`: none), for
    /// the support graph sets of [`Self::read_snapshot`]. The mutation pipeline registers
    /// its own. What the store vouches for follows them: a stack other
    /// rules made is read as stored and told `not-certified` until it is rebuilt; with `None`
    /// after a registration the store vouches for no reasoned stack, so any remaining stack is
    /// told `not-certified`. Taken under the writer
    /// slot, as every change of the certificate: it waits for a write, a bulk load or a
    /// rematerialisation running meanwhile, and must not be called by a holder of the slot.
    pub fn use_reasoning_rules(&self, rules: Option<nrese_reasoner::RuleProgram>) {
        #[allow(clippy::disallowed_methods)] // the record alone
        let tx = self.engine.transaction_for_record();
        // The record made under the new rules is installed before the slot goes back; a
        // reader judges each version by its own record.
        let generation = self
            .supports
            .generation()
            .with_rules(rules.map(|rules| self.program(rules)));
        #[cfg(test)]
        hooks::run(&hooks::AFTER_RULES_REGISTERED);
        self.recertify(&tx, generation.clone(), |_| {}, None);
        self.supports.set_generation(generation);
    }

    /// Whether rules are registered now ([`Self::use_reasoning_rules`]). For tests: a write
    /// path without a reasoner over such a store registers none.
    #[doc(hidden)]
    pub fn rules_registered(&self) -> bool {
        self.supports.generation().rules.is_some()
    }

    /// Switches the `owl2-dl` mode's work on or off ([`crate::dl`]): the mutation
    /// pipeline running the reasoner's `owl2-dl` mode registers it, and whether user rules
    /// run with it. Registered again as it is, the mode's word on a state with violations stays.
    pub fn use_dl(&self, active: bool, user_rules: bool) {
        self.use_dl_where(active, user_rules, || true);
    }

    /// [`Self::use_dl`] where the inferences `fit` it, else nothing; which it was.
    fn use_dl_where(&self, active: bool, user_rules: bool, fit: impl FnOnce() -> bool) -> bool {
        // The writer slot covers the question, the mode change and installation of its record.
        #[allow(clippy::disallowed_methods)] // the record alone
        let tx = self.engine.transaction_for_record();
        if !fit() {
            return false;
        }
        let judged = active && self.dl.active() && self.dl.user_rules() == user_rules;
        self.dl.set_active(active, user_rules);
        // The record with the mode's route: on, no QL rewriting (the bounds give the answers
        // through existentials, see `ql_for`); off, the rewriting the closure and the setting
        // call for, whatever came first. A state with violations: whether `owl2-dl` decides
        // them, derived under the mode now set (`ReasoningState::undecided`).
        let treatments = &self.config.dl.treatments;
        let task = active.then(|| self.dl_stop(None));
        self.recertify(
            &tx,
            self.supports.generation(),
            |state| {
                if state.violations > 0 && !judged {
                    state.undecided = task.as_ref().and_then(|task| {
                        self.dl.undecided(tx.base(), treatments, &|| task.reached())
                    });
                }
            },
            None,
        );
        true
    }

    /// The `owl2-dl` mode's state.
    pub fn dl(&self) -> &crate::dl::Dl {
        &self.dl
    }
    /// The `owl2-dl` mode's bounds at the latest revision (`crate::dl::bounds`): the
    /// upper bound U1 built afresh if it doesn't describe that revision.
    pub fn dl_bounds(&self) -> crate::dl::BoundsReport {
        crate::dl::bounds::report(self)
    }

    /// U1's facts beyond L, as maintained or (`afresh`) evaluated anew; for the
    /// differential tests of its maintenance.
    #[doc(hidden)]
    pub fn dl_upper_facts(&self, afresh: bool) -> Option<Vec<[String; 3]>> {
        crate::dl::bounds::upper_facts(self, afresh)
    }

    /// Stack and eligible program facts from the same U1, for integration tests.
    #[cfg(feature = "fault-points")]
    #[doc(hidden)]
    pub fn dl_upper_partitions_for_test(&self, afresh: bool) -> Option<[Vec<[String; 3]>; 2]> {
        crate::dl::bounds::upper_partitions(self, afresh)
    }

    pub fn execute_query(
        &self,
        request: &SparqlQueryRequest,
    ) -> StoreResult<SerializedQueryResult> {
        let prepared = self.prepare_query(request)?;
        let mut payload = Vec::new();
        let mut completeness = None;
        let cancellation = CancellationToken::new();
        let memory = self.settings.query_envelope(&prepared);
        let (_, ql) = self.run_reporting(
            &prepared,
            &memory,
            &cancellation,
            &mut payload,
            |status, _| {
                completeness = Some(status);
                None
            },
        )?;
        Ok(SerializedQueryResult {
            kind: prepared.kind(),
            media_type: prepared.media_type(),
            payload,
            ql: ql
                .zip(completeness.as_ref())
                .map(|(report, claim)| ql_claim(report, claim)),
            completeness: completeness.and_then(Claim::into_report),
        })
    }

    /// Hits, misses and size of the result cache ([`nrese_sparql::cache`]); all zero
    /// without one.
    pub fn query_cache_stats(&self) -> nrese_sparql::ResultCacheStats {
        self.settings
            .result_cache
            .as_ref()
            .map(|cache| cache.stats())
            .unwrap_or_default()
    }

    /// Runs `request` and pins its result in the result cache under `name`: it is kept
    /// while the store doesn't change and pinned again when the query runs after a change
    /// (replacing what `name` pinned before). An error if the cache is off, the query
    /// can't be cached (`RAND`, `NOW`, `UUID`, `STRUUID`, `BNODE`, `SERVICE`), or its
    /// result doesn't fit in the budget beside the other pinned ones.
    pub fn pin_query(
        &self,
        name: &str,
        request: &SparqlQueryRequest,
        cancellation: &CancellationToken,
    ) -> StoreResult<nrese_sparql::PinnedResult> {
        let mut prepared = self.prepare_query(request)?;
        prepared.pin_as(name);
        self.run_query(&prepared, cancellation, std::io::sink())?;
        self.pinned_queries()
            .into_iter()
            .find(|pin| pin.name == name)
            .ok_or_else(|| {
                crate::StoreError::Configuration(format!("the result of '{name}' was not pinned"))
            })
    }

    /// Unpins `name`'s result (it stays cached like any other); `false` if nothing is
    /// pinned under that name.
    pub fn unpin_query(&self, name: &str) -> bool {
        self.settings
            .result_cache
            .as_ref()
            .is_some_and(|cache| cache.unpin(name))
    }

    /// The pinned queries, by name; a result computed before the latest commit isn't
    /// held (the cache drops it when the next query runs).
    pub fn pinned_queries(&self) -> Vec<nrese_sparql::PinnedResult> {
        let Some(cache) = &self.settings.result_cache else {
            return Vec::new();
        };
        let revision = self.engine.snapshot().revision();
        cache
            .pins()
            .into_iter()
            .map(|pin| match pin.revision {
                Some(held) if held < revision => nrese_sparql::PinnedResult {
                    revision: None,
                    rows: 0,
                    bytes: 0,
                    ..pin
                },
                _ => pin,
            })
            .collect()
    }

    /// Drops every cached result that isn't pinned.
    pub fn clear_query_cache(&self) {
        if let Some(cache) = &self.settings.result_cache {
            cache.clear();
        }
    }

    /// Pins the queries of [`StoreConfig::pinned_queries`], each under its file name
    /// without the extension.
    fn pin_configured_queries(&self) -> StoreResult<()> {
        for path in &self.config.pinned_queries {
            let name = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| {
                    crate::StoreError::Configuration(format!(
                        "pinned query {} has no file name",
                        path.display()
                    ))
                })?;
            let text = std::fs::read_to_string(path).map_err(|error| {
                crate::StoreError::Configuration(format!(
                    "pinned query {}: {error}",
                    path.display()
                ))
            })?;
            let request = SparqlQueryRequest::new(text, crate::ReadScope::All);
            self.pin_query(name, &request, &CancellationToken::new())
                .map_err(|error| {
                    crate::StoreError::Configuration(format!(
                        "pinned query {}: {error}",
                        path.display()
                    ))
                })?;
        }
        Ok(())
    }

    /// Evaluates a prepared query on the latest snapshot, writing results to `out` as they
    /// are produced. Cancelling `cancellation` stops evaluation promptly; the output is then
    /// incomplete.
    pub fn run_query(
        &self,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
    ) -> StoreResult<()> {
        self.run_query_reporting(prepared, cancellation, out, |_, _| None)
    }

    /// [`Self::run_query`], handing `report` whether the answers are complete, where a
    /// reasoning path can leave some out (`None` where none can), before any answer is
    /// written: a transport sends it ahead of them. Under `owl2-dl` the bounds' status
    /// ([`crate::dl`]; the answers are then completed before the first byte), else the
    /// OWL 2 QL rewriting's where it applies, else a ruleset closure's
    /// ([`Self::status_without_dl`]). One status, [`nrese_sparql::Completeness`].
    /// A reader of some graphs who sees every inference is told `not-certified` where the
    /// rewriting ran, and any reader of some graphs under `owl2-dl`: either assessment reads
    /// the schema of every graph. With the status, `report` is handed the header text kept
    /// with the answer where the result cache gives it (made by an earlier `report` for a
    /// request told the same status), and returns the text it made for an answer written
    /// now (`None`: none), which the store keeps with the answer where it offers that to
    /// the cache.
    pub fn run_query_reporting(
        &self,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Option<Claim>, StatusHeader) -> Option<String>,
    ) -> StoreResult<()> {
        let memory = self.settings.query_envelope(prepared);
        self.run_reporting(prepared, &memory, cancellation, out, |claim, kept| {
            report(claim.into_report(), kept)
        })
        .map(|_| ())
    }

    /// [`Self::run_query`] with the answers' status and, under `owl2-dl`, what decided it
    /// (the paths, the candidates proved and refuted; empty outside the mode); `None`
    /// where no reasoning path can leave answers out. For tests and the lab.
    #[doc(hidden)]
    pub fn run_query_dl(
        &self,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
    ) -> StoreResult<Option<(Claim, crate::dl::DlDetail)>> {
        let mut status = None;
        let memory = self.settings.query_envelope(prepared);
        let (detail, _) = self.run_reporting(prepared, &memory, cancellation, out, |s, _| {
            status = s.into_report();
            None
        })?;
        Ok(status.map(|s| (s, detail.unwrap_or_default())))
    }

    /// Every query run but a transaction's pending one, in its envelope `memory`: its refusal
    /// as its reader may be told it ([`for_its_reader`]; the answers are the reader's own).
    fn run_reporting(
        &self,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Claim, StatusHeader) -> Option<String>,
    ) -> StoreResult<(
        Option<crate::dl::DlDetail>,
        Option<nrese_sparql::ql::QlReport>,
    )> {
        let run = self.run_reporting_whole(prepared, memory, cancellation, out, report);
        for_its_reader(prepared, crate::EntryPoint::Run, memory, run, |_| {})
    }

    fn run_reporting_whole(
        &self,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Claim, StatusHeader) -> Option<String>,
    ) -> StoreResult<(
        Option<crate::dl::DlDetail>,
        Option<nrese_sparql::ql::QlReport>,
    )> {
        let _running = self
            .running
            .register(prepared.text(), prepared.origin(), cancellation);
        // The run's one envelope: every evaluation, retained result and DL task of the run
        // draws from it.
        let memory = memory.clone();
        // One snapshot the route, the answers and their status are all of (T3, N5).
        let base = self.engine.snapshot();
        let read = self.query_view(&base, prepared, &memory, cancellation)?;
        let (snapshot, at) = (&read.0, Revision::of_read(&base, &read, &memory));
        prepared.announce_on(snapshot, self.own(prepared, at).as_ref());
        let cache_enabled = self.settings.result_cache.is_some();
        if let Some(mode) = self.dl_mode(prepared, &base) {
            use crate::dl::query::{Outcome, Read};
            let mut context = Vec::new();
            let detail = match answer(
                self,
                at,
                prepared,
                cancellation,
                &memory,
                mode,
                cache_enabled.then_some(&mut context),
            )? {
                Outcome::Answers(answers, status, detail) => {
                    report(status, None);
                    crate::query_executor::write_answers(prepared, answers, cancellation, out)?;
                    detail
                }
                // Streamed over the snapshot the status was decided on (L's view where
                // L adds memberships, kept per revision, whose identity is its own),
                // never a later revision's.
                Outcome::Stream(status, read, detail) => {
                    let snapshot = match read {
                        Read::Lower(snapshot) | Read::At(snapshot) => snapshot,
                    };
                    run_query(
                        &snapshot,
                        prepared,
                        &self.settings,
                        cancellation,
                        &memory,
                        out,
                        |_| (context, move |kept| report(status, kept)),
                    )?;
                    detail
                }
            };
            return Ok((Some(detail), None));
        }
        #[cfg(test)]
        hooks::run(&hooks::AFTER_DECIDED);
        let status = || self.status_outside_dl(prepared, None, at, None);
        if prepared.inference_scope.is_none() {
            self.refuse_exact(prepared, &base, status)?;
        }
        // Set where the status is decided, before the answer, a cached one too.
        let mut withheld = true;
        let ql = run_query(
            snapshot,
            prepared,
            &self.settings,
            cancellation,
            &memory,
            out,
            |mut ql| {
                self.certify_ql(ql.as_deref_mut(), prepared, at);
                let ql = ql.as_deref();
                let mut context = Vec::new();
                let claim =
                    self.status_outside_dl(prepared, ql, at, cache_enabled.then_some(&mut context));
                withheld = withholds_report(prepared, &claim);
                (context, move |kept| report(claim, kept))
            },
        )?;
        Ok((None, ql.filter(|_| !withheld)))
    }

    /// The status of answers outside the DL bounds: the QL rewriting's report where it ran,
    /// certified ([`Self::certify_ql`]: what neither it nor the closure answers, the list
    /// mark among it, composed onto it); else [`Self::status_without_dl`], marked for the
    /// data `at` the answers were read from.
    fn status_outside_dl(
        &self,
        prepared: &PreparedQuery,
        ql: Option<&nrese_sparql::ql::QlReport>,
        at: Revision<'_>,
        mut cache: Option<&mut Vec<u8>>,
    ) -> Claim {
        if ql.is_none()
            && let Some(claim) = self.bare_query_claim(at, &mut cache)
        {
            return claim;
        }
        self.status_outside_dl_full(prepared, ql, at, cache)
    }

    /// Fast path of [`Self::status_outside_dl`] for a bare, unreasoned published snapshot with
    /// no QL rewriting: verified against [`Self::status_outside_dl_full`] across real
    /// publications, derived/withheld views, scopes, rules changes, and QL transitions in
    /// `context_tests`.
    fn bare_query_claim(
        &self,
        at: Revision<'_>,
        cache: &mut Option<&mut Vec<u8>>,
    ) -> Option<Claim> {
        let unreasoned = claim::Unreasoned::check(at)?;
        if let Some(cache) = cache.as_deref_mut() {
            cache.clear();
            cache.extend_from_slice(&[0u8, b'N', 0u8]);
        }
        Some(Claim::unreasoned(unreasoned))
    }

    fn status_outside_dl_full(
        &self,
        prepared: &PreparedQuery,
        ql: Option<&nrese_sparql::ql::QlReport>,
        at: Revision<'_>,
        cache: Option<&mut Vec<u8>>,
    ) -> Claim {
        self.assess(
            at,
            Evidence::Query {
                prepared,
                rewriting: ql,
                cache,
            },
        )
    }

    /// The one composition of a read's status (T3), on the snapshot `at` it read, after the
    /// status of its `route` (the closure's, the QL report's or the bounds'; asked for only
    /// where the read's rests on it), each step only taking away. A route `reported`, the
    /// rewriting's certified report, has taken the store's conditions on that snapshot
    /// ([`Self::certify_ql`]): they aren't asked again. A read of a version no one
    /// vouched for, or of an unpublished one passed as committed, is `not-certified`: `None`
    /// only where the version carries no
    /// certificate, no reasoner was ever registered on the store (clearing the rules
    /// doesn't count) and the inferred stack is empty. Pending
    /// operations aren't reasoned over before the commit, and may delete what their
    /// inferences rest on. Under `owl2-dl` the question-only
    /// individuals ([`crate::dl::query::mark`]); then the negation rule again, over all that
    /// was taken away. Nothing is asked for a reader who is [`told_no_status`].
    fn compose_query_status(
        &self,
        prepared: &PreparedQuery,
        at: Revision<'_>,
        route: impl FnOnce() -> Option<nrese_sparql::Completeness>,
        reported: bool,
    ) -> Option<nrese_sparql::Completeness> {
        let snapshot = at.snapshot();
        if prepared.inference_scope.is_some() {
            return (!Certificate::bare(snapshot, false))
                .then(nrese_sparql::Completeness::not_certified);
        }
        if prepared.read_model() == ReadModel::Asserted {
            return None;
        }
        let unpublished = matches!(at, Revision::Committed(_) | Revision::View { .. })
            && snapshot.shared_state().is_none();
        let Some(certificate) = Certificate::of(snapshot).filter(|_| !unpublished) else {
            let ever = PublicationBasis::of(at.base()).is_some_and(|basis| basis.generation.ever);
            let bare = Certificate::bare(snapshot, ever);
            return (!bare).then(nrese_sparql::Completeness::not_certified);
        };
        if told_no_status(
            prepared,
            certificate.dl,
            reported,
            self.config.equality_compact,
        ) {
            return Some(nrese_sparql::Completeness::not_certified());
        }
        let mut status = route()?;
        let source = if certificate.dl { "dl" } else { "transaction" };
        if let Revision::Pending { deletes, .. } = at {
            // Under `owl2-dl` a pending read has no DL bounds whatever its dataset; it reads the
            // committed closure where it surely reads the default graph.
            let closure = if !certificate.dl {
                ""
            } else if crate::dl::query::closure_reach(self, prepared).surely {
                CLOSURE
            } else {
                NO_BOUNDS
            };
            status.incomplete(source, format!("{PENDING}{closure}"));
            if deletes {
                status.unsound("transaction", DELETES.to_owned());
            }
        }
        // It reads every graph; a reader of some was answered above.
        if certificate.dl {
            crate::dl::query::mark(self, prepared, at, &mut status);
        }
        let (reads, decided) = (prepared.reads(), matches!(at, Revision::Decided(_)));
        let own = self.own(prepared, at);
        if matches!(at, Revision::Pending { .. }) {
            crate::dl::query::negation_rule(&mut status, reads, source);
        } else if certificate.dl {
            crate::dl::query::certify(
                &mut status,
                reads,
                "dl",
                decided,
                Some(at.snapshot()),
                self.canonical_spelling_read(prepared, snapshot),
                own.as_ref(),
            );
        }
        if !reported {
            let rules = if certificate.dl { "dl" } else { "rules" };
            let read = (snapshot, certificate);
            crate::dl::query::withhold(&mut status, reads, rules, read, self, own.as_ref());
        }
        Some(status)
    }

    /// The graphs of the data `at` that `prepared`'s reader may read, where it may not read every
    /// one, for its status, with what is kept of it: their list is held in the run's envelope, in
    /// one under the query's limit where no run asks.
    fn own<'a>(
        &self,
        prepared: &'a PreparedQuery,
        at: Revision<'a>,
    ) -> Option<crate::dl::query::Own<'a>> {
        prepared.access().map(|access| {
            let alone = || self.settings.envelope(prepared.memory_limit());
            let resources = nrese_sparql::Resources {
                memory: at.memory().cloned().unwrap_or_else(alone),
                ..Default::default()
            };
            crate::dl::query::Own {
                graphs: nrese_sparql::dataset::ReadableGraphs::new(
                    at.snapshot(),
                    access,
                    resources,
                ),
                facts: at.facts(),
            }
        })
    }

    /// The status of answers that don't go through the DL bounds, of the committed closure before
    /// the QL rewriting and a transaction's pending operations. `None` only where no reasoning path
    /// can leave answers out: asserted statements alone, or no reasoning. Over a ruleset's closure:
    /// sound, complete only for what it derives, never certain answers under OWL 2 DL. Under
    /// `owl2-dl`, the rules' closure without the bounds, the inferred statements alone or every
    /// statement (`Self::dl_mode`): sound only, unsound where a missing row can make a returned one
    /// wrong (`NOT EXISTS`, …: `crate::dl::query::certify_closure`). As `prepared`'s reader is
    /// told it (`status_for_its_reader`), but where reasoning is on a reader by support is told
    /// `not-certified` whatever its read tells: its status is its view's, known only as the read
    /// runs. The read's status is the authority; `not-certified` here says nothing of the data.
    pub fn status_without_dl(&self, prepared: &PreparedQuery) -> Option<Claim> {
        let snapshot = self.engine.snapshot();
        let ever = PublicationBasis::of(&snapshot).is_some_and(|basis| basis.generation.ever);
        let reasoned = !Certificate::bare(&snapshot, ever);
        let at = Revision::Committed(&snapshot);
        if reasoned && prepared.access().is_some_and(|a| a.inferred_by_support) {
            return Some(self.assess(at, Evidence::Unviewed));
        }
        self.status_outside_dl(prepared, None, at, None)
            .into_report()
    }

    /// [`Self::status_without_dl`] of a read of the data `at`.
    fn status_without_dl_at(
        &self,
        prepared: &PreparedQuery,
        at: Revision<'_>,
    ) -> Option<nrese_sparql::Completeness> {
        if prepared.read_model() == ReadModel::Asserted {
            return None;
        }
        let certificate = Certificate::of(at.snapshot())?;
        let omission_reason = prepared.dataset_omission_reason();
        let own = self.own(prepared, at);
        if certificate.dl {
            // A read of every statement inside a transaction lacks only the pending
            // operations' reasoning (`Self::assess`); any other read, the DL bounds.
            let mut status = nrese_sparql::Completeness::under(nrese_sparql::Regime::Owl2Dl);
            let pending = matches!(at, Revision::Pending { .. });
            if let Some(reason) = omission_reason {
                status.incomplete("dl", reason.to_owned());
            } else if prepared.read_model() != ReadModel::Materialised || !pending {
                // The closure named only where the read surely reads it.
                let reason = if crate::dl::query::closure_reach(self, prepared).surely {
                    "a read of the rules' closure alone, without the DL \
                     bounds; certain answers under OWL 2 DL may be missing"
                } else {
                    "a read without the DL bounds; certain answers under OWL 2 DL may be missing"
                };
                status.incomplete("dl", reason.to_owned());
            }
            certify_closure(
                &mut status,
                prepared.reads(),
                "dl",
                Some(at.snapshot()),
                self.canonical_spelling_read(prepared, at.snapshot()),
                own.as_ref(),
            );
            return Some(status);
        }
        let ruleset = certificate.state.ruleset.clone();
        let mut status =
            nrese_sparql::Completeness::under(nrese_sparql::Regime::of_ruleset(&ruleset));
        let reason = match omission_reason {
            Some(reason) => reason.to_owned(),
            None => format!(
                "answers over the {ruleset} closure: what its rules derive, complete for \
                 the ontologies of their profile, which isn't checked per query; not every \
                 certain answer under OWL 2 DL (reasoner.mode = \"owl2-dl\" gives those)"
            ),
        };
        status.incomplete("rules", reason);
        if status.regime == Some(nrese_sparql::Regime::Owl2Rl)
            && let Some(key) = crate::dl::query::key_without_property(at.snapshot(), own.as_ref())
        {
            status.incomplete("rules", key);
        }
        certify_closure(
            &mut status,
            prepared.reads(),
            "rules",
            Some(at.snapshot()),
            self.canonical_spelling_read(prepared, at.snapshot()),
            own.as_ref(),
        );
        Some(status)
    }

    /// Under `owl2-dl`, the answers a query reading the inferred statements asks for;
    /// `None` for any other query (or mode).
    fn dl_mode(&self, prepared: &PreparedQuery, at: &Snapshot) -> Option<crate::DlAnswers> {
        (prepared.inference_scope.is_none()
            && Certificate::route(at, &self.dl).0
            && prepared.read_model() == ReadModel::Materialised)
            .then(|| prepared.dl_answers().unwrap_or(self.config.dl.answers))
    }

    /// Exact answers asked for under `owl2-dl` on a read past the bounds (the inferred
    /// statements alone, or a transaction's pending state), which isn't certified complete:
    /// refused before it runs by the rule the bounds' path follows
    /// ([`crate::dl::query::refuse_unless_complete`]), with the `status` the read would
    /// carry, built only when exact answers are asked for.
    fn refuse_exact(
        &self,
        prepared: &PreparedQuery,
        at: &Snapshot,
        status: impl FnOnce() -> Claim,
    ) -> StoreResult<()> {
        let mode = prepared.dl_answers().unwrap_or(self.config.dl.answers);
        if mode != crate::DlAnswers::Exact || !Certificate::route(at, &self.dl).0 {
            return Ok(());
        }
        crate::dl::query::refuse_unless_complete(mode, &status(), Vec::new)
    }

    /// What every query gets from the store.
    pub(crate) fn query_settings(&self) -> &crate::query_executor::StoreSettings {
        &self.settings
    }

    pub fn runtime(&self) -> &std::sync::Arc<crate::Runtime> {
        &self.settings.runtime
    }

    /// A request's memory envelope within the catalog's budget: `limit` bytes of its
    /// own, or none: for a read a transport holds memory for without a query of its own (a
    /// query run's is [`Self::open_run`]).
    pub fn envelope(&self, limit: Option<usize>) -> nrese_exec::Envelope {
        self.settings.envelope(limit)
    }

    /// What reading and checking the store's shapes may use where no write asks for it: memory within
    /// the catalog's budget, and the store's limits on a pattern.
    pub(crate) fn resources(
        &self,
        cancellation: Option<nrese_sparql::CancellationToken>,
    ) -> nrese_sparql::Resources {
        nrese_sparql::Resources {
            cancellation,
            memory: self.envelope(None),
            pattern_limits: self.config().pattern_limits,
            workers: Default::default(),
        }
    }

    /// Opens one run of `prepared` on this store, with an envelope of its own: its memory
    /// limit within this catalog's budget, which the run draws on and so does what its
    /// transport holds of its output ([`QueryRun::memory`]).
    pub fn open_run(self: &std::sync::Arc<Self>, prepared: &PreparedQuery) -> QueryRun {
        QueryRun {
            store: std::sync::Arc::clone(self),
            prepared: prepared.clone(),
            memory: self.settings.query_envelope(prepared),
        }
    }

    /// Runs a prepared query on the latest snapshot to completion and reports how it ran:
    /// the executor, each operator with estimated and actual rows, and times. To a reader
    /// who may not read every graph, only what is its own (`for_its_reader`).
    pub fn explain_query(
        &self,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
    ) -> StoreResult<crate::Explanation> {
        let memory = self.settings.query_envelope(prepared);
        self.explain_in(prepared, &memory, cancellation)
    }

    /// [`Self::explain_query`] in the envelope `memory`.
    fn explain_in(
        &self,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
    ) -> StoreResult<crate::Explanation> {
        for_its_reader(
            prepared,
            crate::EntryPoint::Explain,
            memory,
            self.explain_whole(prepared, memory, cancellation),
            |explanation| {
                explanation.steps.clear();
                explanation.rewrites.clear();
                explanation.decoded = 0;
            },
        )
    }

    fn explain_whole(
        &self,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
    ) -> StoreResult<crate::Explanation> {
        let _running = self
            .running
            .register(prepared.text(), prepared.origin(), cancellation);
        let memory = memory.clone();
        let base = self.engine.snapshot();
        let read = self.query_view(&base, prepared, &memory, cancellation)?;
        let (snapshot, at) = (&read.0, Revision::of_read(&base, &read, &memory));
        #[cfg(test)]
        hooks::run(&hooks::AFTER_DECIDED);
        // EXPLAIN runs the query, so it asks for the answers the query asks for, and exact
        // answers are refused where the query refuses them, before anything runs
        // ([`Self::run_reporting_whole`]): through the bounds by `answer`, whose decision the
        // explanation then reports, and past them by `refuse_exact`. Other answers are
        // decided after the run.
        let dl_mode = self.dl_mode(prepared, &base);
        let decide = |mode| -> StoreResult<(Claim, crate::dl::DlDetail)> {
            use crate::dl::query::Outcome;
            Ok(
                match answer(self, at, prepared, cancellation, &memory, mode, None)? {
                    Outcome::Answers(_, status, detail) | Outcome::Stream(status, _, detail) => {
                        (status, detail)
                    }
                },
            )
        };
        let exact = match dl_mode {
            Some(mode @ crate::DlAnswers::Exact) => Some(decide(mode)?),
            _ => None,
        };
        if dl_mode.is_none() && prepared.inference_scope.is_none() {
            self.refuse_exact(prepared, &base, || {
                self.status_outside_dl(prepared, None, at, None)
            })?;
        }
        let mut explanation =
            explain_prepared(snapshot, prepared, &self.settings, cancellation, &memory)?;
        self.certify_ql(explanation.ql.as_mut(), prepared, at);
        let claim = if let Some(mode) = dl_mode {
            let (status, detail) = match exact {
                Some(decided) => decided,
                None => decide(mode)?,
            };
            explanation.decided_by = detail.paths;
            explanation.candidates = Some(nrese_sparql::Candidates {
                proved: detail.proved,
                refuted: detail.refuted,
                refuted_by_labels: detail.refuted_by_labels,
            });
            status
        } else {
            self.status_outside_dl(prepared, explanation.ql.as_ref(), at, None)
        };
        let ql = explanation
            .ql
            .filter(|_| !withholds_report(prepared, &claim))
            .map(|report| ql_claim(report, &claim));
        Ok(nrese_sparql::Explanation {
            executor: explanation.executor,
            rewrites: explanation.rewrites,
            steps: explanation.steps,
            rows: explanation.rows,
            decoded: explanation.decoded,
            micros: explanation.micros,
            ql,
            completeness: Some(claim),
            decided_by: explanation.decided_by,
            candidates: explanation.candidates,
        })
    }

    /// The plan `prepared` would run as, each node with its estimated rows, without
    /// running it (EXPLAIN without ANALYZE), within the query's memory envelope. Planning
    /// stops with [`nrese_sparql::QueryEvaluationError::Cancelled`] once `cancellation` is
    /// cancelled. To a reader who may not read every graph, only what is its own
    /// (`for_its_reader`).
    pub fn plan_query(
        &self,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
    ) -> StoreResult<crate::PlannedQuery> {
        let memory = self.settings.query_envelope(prepared);
        self.plan_in(prepared, &memory, cancellation)
    }

    /// [`Self::plan_query`] in the envelope `memory`.
    fn plan_in(
        &self,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
    ) -> StoreResult<crate::PlannedQuery> {
        for_its_reader(
            prepared,
            crate::EntryPoint::Plan,
            memory,
            self.plan_whole(prepared, memory, cancellation),
            |planned| {
                planned.steps.clear();
                planned.rewrites.clear();
            },
        )
    }

    fn plan_whole(
        &self,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
    ) -> StoreResult<crate::PlannedQuery> {
        let memory = memory.clone();
        let base = self.engine.snapshot();
        let read = self.query_view(&base, prepared, &memory, cancellation)?;
        let (snapshot, at) = (&read.0, Revision::of_read(&base, &read, &memory));
        #[cfg(test)]
        hooks::run(&hooks::AFTER_DECIDED);
        let mut planned = plan_prepared(snapshot, prepared, &self.settings, cancellation, &memory)?;
        self.certify_ql(planned.ql.as_mut(), prepared, at);
        let claim = match self.dl_mode(prepared, &base) {
            Some(mode) => plan_status(self, at, prepared, mode, cancellation)?,
            None => self.status_outside_dl(prepared, planned.ql.as_ref(), at, None),
        };
        let ql = planned
            .ql
            .filter(|_| !withholds_report(prepared, &claim))
            .map(|report| ql_claim(report, &claim));
        Ok(nrese_sparql::PlannedQuery {
            rewrites: planned.rewrites,
            steps: planned.steps,
            ql,
            completeness: Some(claim),
        })
    }

    /// Bytes the running queries have reserved now, the most reserved at once, and the
    /// limit; `None` without a limit ([`StoreConfig::total_query_memory_bytes`]). A
    /// reservation is what a query's intermediate results hold plus what it took ahead and
    /// hasn't used yet: its credit (at most 64 KiB) and its operators' spare, both bounded
    /// per query and returned when it ends.
    pub fn query_memory(&self) -> Option<(usize, usize, usize)> {
        let budget = self.settings.runtime.query_pool()?;
        Some((budget.used(), budget.peak(), budget.limit()))
    }

    /// `query` printed as standard SPARQL 1.1 for a store without reasoning that holds
    /// this store's asserted statements (its schema included): answering as this store does
    /// under `owl2-rl` with the QL rewriting on (docs/design/ql-rewriting.md §8), or why it
    /// can't be written exactly. For benchmarks of stores without reasoning.
    pub fn print_query(
        &self,
        query: &str,
        form: nrese_sparql::ql::PrintForm,
    ) -> StoreResult<nrese_sparql::ql::Printed<Claim>> {
        use nrese_sparql::ql::Printed;
        #[allow(clippy::disallowed_methods)] // a benchmark's own text
        let query = nrese_sparql::compat::parse_query(query, None)?;
        let snapshot = self.engine.snapshot();
        Ok(match nrese_sparql::ql::print(&snapshot, &query, form)? {
            Printed::NotExpressible(reasons) => Printed::NotExpressible(reasons),
            Printed::Query { text, completeness } => Printed::Query {
                text,
                completeness: self.assess(
                    Revision::Committed(&snapshot),
                    Evidence::Printed {
                        query: &query,
                        status: completeness,
                    },
                ),
            },
        })
    }

    /// A query over every graph (the server's own work, tests).
    pub fn execute_query_str(&self, query: &str) -> StoreResult<SerializedQueryResult> {
        self.execute_query(&SparqlQueryRequest::new(query, crate::ReadScope::All))
    }

    /// A graph (Graph Store Protocol `GET`) as the read sees it, in memory: for callers that
    /// want it so (tests, embedding); the server streams [`Self::write_graph`].
    pub fn execute_graph_read(
        &self,
        read: &crate::ReadContext<'_>,
        request: &GraphReadRequest,
    ) -> StoreResult<GraphReadResult> {
        let mut payload = Vec::new();
        let exists = self.write_graph(read, request, &mut payload)?;
        Ok(GraphReadResult {
            media_type: request.format.media_type(),
            payload,
            exists,
        })
    }

    /// A graph (Graph Store Protocol `GET`) as the read sees it, written to `out` as it is
    /// read; `false` (nothing written) for a graph that doesn't exist for the read, as a
    /// graph its scope doesn't read.
    pub fn write_graph(
        &self,
        read: &crate::ReadContext<'_>,
        request: &GraphReadRequest,
        out: impl std::io::Write,
    ) -> StoreResult<bool> {
        let whole = || -> StoreResult<bool> {
            if !self.readable(read, &request.target)? {
                return Ok(false);
            }
            let view = self.read_snapshot_for(read)?;
            write_graph(&view, request, read.model(), &read.cancel, out)
        };
        read.scope.told(
            crate::EntryPoint::GraphRead,
            || self.read_memory(read),
            whole(),
        )
    }

    /// Whether a graph exists as the read sees it (Graph Store Protocol `HEAD`), as
    /// [`Self::write_graph`] would answer, with nothing decoded.
    pub fn graph_exists(
        &self,
        read: &crate::ReadContext<'_>,
        target: &GraphTarget,
    ) -> StoreResult<bool> {
        let whole = || -> StoreResult<bool> {
            if !self.readable(read, target)? {
                return Ok(false);
            }
            graph_exists(&self.read_snapshot_for(read)?, target, read.model())
        };
        read.scope.told(
            crate::EntryPoint::GraphExists,
            || self.read_memory(read),
            whole(),
        )
    }

    /// Whether the read's scope reads `target`: a graph it doesn't read doesn't exist for it.
    fn readable(&self, read: &crate::ReadContext<'_>, target: &GraphTarget) -> StoreResult<bool> {
        Ok(match read.scope.access() {
            Some(access) => access.patterns.allows_graph(&target.graph_name()?),
            None => true,
        })
    }

    /// Runs `read` on the data as it would be after `pending` (an RDF4J transaction's
    /// operations), which are applied to a speculative transaction: never committed, so no
    /// writer slot is taken.
    /// In a session, the result is kept for its next read on the same data
    /// ([`crate::sessions`]), with what it told its reader; `scope` is the reader's, by which
    /// the operations were scoped.
    /// What the operations' replay and the reader's view read and build is charged to
    /// `memory`, the reading query's envelope ([`Self::read_snapshot_within`]).
    /// A pending declaration rebuild and the reader's access view use `base`, the transaction's
    /// committed one, and its published rules.
    fn with_pending<T>(
        &self,
        base: Snapshot,
        pending: &crate::StatementsRequest,
        scope: &crate::ReadScope,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
        read: impl FnOnce(&crate::sessions::Pending) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let generation = PublicationBasis::of(&base).map(|basis| &basis.generation);
        let epoch = generation.map_or(0, |generation| generation.epoch);
        if let Some(kept) = self.sessions.view(&base, scope, pending, epoch) {
            return read(&kept);
        }
        // Never committed: no writer slot, so other clients commit meanwhile. The operations
        // read and change the graphs the reader may read: one on another graph is refused, as
        // the commit refuses it. The right to write is checked at the commit. A private transaction
        // (dictionary lifecycle V1): the operations' own terms and pending changes are charged
        // to the reading query's envelope, and none enters the dictionary; the commit replays
        // the operations, never these ids. One budget for the request, so its pending snapshot
        // is made once (`pending_snapshot_within`'s memo).
        let budget = std::sync::Arc::new(memory.part());
        let mut tx = self
            .engine
            .speculative_over(&base, std::sync::Arc::clone(&budget))?;
        let context = self.update_context(memory.clone(), cancellation);
        let writes = crate::WriteScope::of(scope.access().cloned());
        let requester = crate::Requester::new(scope.clone(), writes);
        crate::statements::apply_statements(
            &mut tx,
            pending,
            &requester,
            &budget,
            &mut |tx, request| {
                crate::mutation::command::apply_sparql_update(tx, request, &requester, &context)
            },
        )
        .map_err(crate::StoreError::refusal_within)?;
        cancellation.check()?;
        let means = || self.means(memory, Some(cancellation));
        let view = match crate::scopes::resolve(means, scope, None).layer {
            Some(layer) => layer.pending(&tx, &budget)?,
            // Operations that touch no input of the list scan (a list fact; under compact
            // equality, any) leave out the lists their base does (a reader's own view, above,
            // may drop equality's copies of list cells: it scans).
            None => {
                use crate::{reader_facts::ReaderFacts, reasoning::Program};
                let view = tx.pending_snapshot_within(&budget)?;
                if let Some(&known) = ReaderFacts::of_every_graph(tx.base()).list_left_out.get()
                    && !Program::touches_a_list(&view, tx.inserted().chain(tx.deleted()))
                {
                    let facts = ReaderFacts::of_every_graph(&view);
                    let _ = facts.list_left_out.set(known);
                }
                view
            }
        };
        // For a status under `owl2-dl` (`dl::query::mark`): a reader of some graphs is told none.
        if scope.access().is_none() && Certificate::route(&base, &self.dl).0 {
            crate::dl::query::PendingAnswers::keep_changes(&view, &tx, memory);
        }
        let facts = crate::reader_facts::ReaderFacts::of(&view);
        let made = (view, facts);
        self.sessions.keep_view(
            tx.base().clone(),
            scope,
            pending,
            made.clone(),
            epoch,
            PublicationBasis::of(&self.engine.snapshot()).map_or(0, |basis| basis.generation.epoch),
        );
        read(&made)
    }

    /// [`run_query`](Self::run_query) on the data as `pending` would leave it.
    pub fn run_query_pending(
        &self,
        pending: &crate::StatementsRequest,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
    ) -> StoreResult<()> {
        self.run_query_pending_reporting(pending, prepared, cancellation, out, |_, _| None)
    }

    /// [`Self::run_query_pending`], handing `report` the answers' status as
    /// [`Self::run_query_reporting`] does. A transaction reads the latest revision: with
    /// no operations pending, exactly as a query outside it (under `owl2-dl`, through that
    /// revision's bounds). Pending operations aren't reasoned over until the commit: the
    /// status says so, sound only, and not sound where they may delete statements whose
    /// inferences remain.
    pub fn run_query_pending_reporting(
        &self,
        pending: &crate::StatementsRequest,
        prepared: &PreparedQuery,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Option<Claim>, StatusHeader) -> Option<String>,
    ) -> StoreResult<()> {
        let memory = self.settings.query_envelope(prepared);
        self.run_pending_reporting(
            pending,
            prepared,
            &memory,
            cancellation,
            out,
            |claim, kept| report(claim.into_report(), kept),
        )
    }

    /// [`Self::run_query_pending_reporting`] in the envelope `memory`.
    fn run_pending_reporting(
        &self,
        pending: &crate::StatementsRequest,
        prepared: &PreparedQuery,
        memory: &nrese_exec::Envelope,
        cancellation: &CancellationToken,
        out: impl std::io::Write,
        report: impl FnOnce(Claim, StatusHeader) -> Option<String>,
    ) -> StoreResult<()> {
        if pending.ops.is_empty() {
            return self
                .run_reporting(prepared, memory, cancellation, out, report)
                .map(|_| ());
        }
        if prepared.inference_scope.is_some() {
            return Err(nrese_sparql::QueryEvaluationError::Argument(
                "inference-scope=dataset is unavailable with operations pending".into(),
            )
            .into());
        }
        let _running = self
            .running
            .register(prepared.text(), prepared.origin(), cancellation);
        let scope = crate::ReadScope::of(prepared.access().cloned());
        let shared = || self.settings.runtime.query_memory();
        let adds = |all: bool, op| StoreResult::Ok(all && adds_only(op, shared(), memory, &scope)?);
        let deletes = !pending.ops.iter().try_fold(true, adds)?;
        let memory = memory.clone();
        // Announced on the committed view, as outside a transaction: what the transaction
        // asserts itself isn't (a refused view is told as the run's refusal is).
        let latest = self.engine.snapshot();
        let own = || memory.clone();
        let committed = self.read_of(&latest, prepared.access(), own, Some(cancellation));
        let announced = committed.map(|read| {
            let at = Revision::of_read(&latest, &read, &memory);
            prepared.announce_on(&read.0, self.own(prepared, at).as_ref());
        });
        if let Err(error) = announced {
            let run = Err(error);
            return for_its_reader(
                prepared,
                crate::EntryPoint::RunPending,
                &memory,
                run,
                |_| {},
            );
        }
        let run = self.with_pending(
            latest.clone(),
            pending,
            &scope,
            &memory,
            cancellation,
            |(snapshot, facts)| {
                // The status the answers carry, of the pending state `at` they are read from.
                // Under `owl2-dl` the QL rewriting doesn't run: the status needs no report.
                let at = Revision::Pending {
                    base: &latest,
                    snapshot,
                    deletes,
                    cancel: cancellation,
                    facts: Some(facts),
                    memory: Some(&memory),
                };
                let status = || self.status_outside_dl(prepared, None, at, None);
                self.refuse_exact(prepared, &latest, status)?;
                run_query(
                    snapshot,
                    prepared,
                    &self.settings,
                    cancellation,
                    &memory,
                    out,
                    |mut ql| {
                        // A transaction's pending state: never answered from the cache.
                        self.certify_ql(ql.as_deref_mut(), prepared, at);
                        let ql = ql.as_deref();
                        let status = self.status_outside_dl(prepared, ql, at, None);
                        report(status, None);
                        (Vec::new(), |_| None)
                    },
                )
                .map(|_| ())
            },
        );
        for_its_reader(
            prepared,
            crate::EntryPoint::RunPending,
            &memory,
            run,
            |_| {},
        )
    }

    /// The queries running now ([`crate::running`]).
    pub fn running_queries(&self) -> &crate::running::RunningQueries {
        &self.running
    }

    /// Every graph with statements and its number of asserted statements, the default
    /// graph first (as `None`), then the named graphs `access` lets the requester read
    /// (every one with `None`), in IRI order.
    pub fn graph_sizes(
        &self,
        scope: &crate::ReadScope,
    ) -> Vec<(Option<nrese_rdf::NamedOrBlankNode>, u64)> {
        let access = scope.access().map(|access| &**access);
        use nrese_engine::{GraphSelector, QuadPattern};
        let snapshot = self.engine.snapshot();
        // A group a graph: as many as the store has graphs, bounded by them, not by a
        // request (uncharged as before; the follow-up is D16-039 F7).
        let unlimited = nrese_exec::Budget::unlimited();
        let counts: Vec<(TermId, u64)> = snapshot
            .group_counts_in(
                ReadModel::Asserted,
                &QuadPattern::all(),
                nrese_engine::quad::Permutation::Gspo,
                &unlimited,
            )
            .expect("an unlimited budget")
            .map(|groups| groups.into_parts().0)
            .unwrap_or_else(|| {
                std::iter::once(TermId::DEFAULT_GRAPH)
                    .chain(snapshot.named_graphs())
                    .map(|graph| {
                        let pattern = QuadPattern {
                            graph: GraphSelector::Exact(graph),
                            ..QuadPattern::all()
                        };
                        (
                            graph,
                            snapshot.count_in(ReadModel::Asserted, &pattern).at_least(),
                        )
                    })
                    .collect()
            });
        let mut sizes: Vec<(Option<nrese_rdf::NamedOrBlankNode>, u64)> = Vec::new();
        for (graph, count) in counts {
            if count == 0 {
                continue;
            }
            if graph == TermId::DEFAULT_GRAPH {
                if access.is_none_or(|access| access.patterns.default_graph) {
                    sizes.insert(0, (None, count));
                }
                continue;
            }
            let name = match snapshot.decode(graph) {
                Some(nrese_rdf::Term::NamedNode(node)) => {
                    if access.is_some_and(|access| !access.patterns.allows(node.as_str())) {
                        continue;
                    }
                    nrese_rdf::NamedOrBlankNode::NamedNode(node)
                }
                Some(nrese_rdf::Term::BlankNode(node)) if access.is_none() => {
                    nrese_rdf::NamedOrBlankNode::BlankNode(node)
                }
                _ => continue,
            };
            sizes.push((Some(name), count));
        }
        let named = usize::from(sizes.first().is_some_and(|(graph, _)| graph.is_none()));
        sizes[named..].sort_by_cached_key(|(graph, _)| graph.as_ref().map(ToString::to_string));
        sizes
    }

    /// The statements matching `pattern` (RDF4J's `GET /statements`) as `read` sees them.
    pub fn statements(
        &self,
        read: &crate::ReadContext<'_>,
        pattern: &crate::StatementPattern,
    ) -> StoreResult<Vec<nrese_rdf::Quad>> {
        self.on_data(crate::EntryPoint::Statements, read, |snapshot| {
            crate::statements::read_statements(snapshot, read.model(), pattern, &read.scope)
        })
    }

    /// [`Self::statements`] written to `out` in `format` as they are read (no list of them
    /// is kept: a whole repository streams in constant memory). Returns how many.
    pub fn write_statements(
        &self,
        read: &crate::ReadContext<'_>,
        pattern: &crate::StatementPattern,
        format: crate::GraphResultFormat,
        out: impl std::io::Write,
    ) -> StoreResult<u64> {
        self.on_data(crate::EntryPoint::Statements, read, |snapshot| {
            crate::statements::write_statements(
                snapshot,
                read.model(),
                pattern,
                &read.scope,
                format,
                &read.cancel,
                out,
            )
        })
    }

    /// How many statements match `pattern` (RDF4J's `/size`) as `read` sees them.
    pub fn count(
        &self,
        read: &crate::ReadContext<'_>,
        pattern: &crate::StatementPattern,
    ) -> StoreResult<u64> {
        self.on_data(crate::EntryPoint::Size, read, |snapshot| {
            Ok(crate::statements::count_statements(
                snapshot,
                read.model(),
                pattern,
                &read.scope,
            ))
        })
    }

    /// Runs `read` on the latest snapshot, or on the data as the context's pending changes
    /// would leave it, for `entry`: what it returns as its reader may be told it.
    fn on_data<T>(
        &self,
        entry: crate::EntryPoint,
        context: &crate::ReadContext<'_>,
        read: impl FnOnce(&nrese_engine::Snapshot) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let whole = match context.pending {
            None => self.read_snapshot_for(context).and_then(|view| read(&view)),
            Some(pending) => self.with_pending(
                self.engine.snapshot(),
                pending,
                &context.scope,
                &self.read_memory(context),
                &context.cancel,
                |(view, _)| read(view),
            ),
        };
        (context.scope).told(entry, || self.read_memory(context), whole)
    }

    /// Makes the directory `dir` for a file of this store's; below the store's own directory without
    /// that one ([`nrese_engine::place::create_last_levels`]).
    pub fn make_dir(&self, dir: &Path) -> std::io::Result<()> {
        let levels = match (self.config.mode, dir.strip_prefix(&self.config.data_dir)) {
            (StoreMode::OnDisk, Ok(below)) => below.components().count(),
            _ => usize::MAX,
        };
        nrese_engine::place::create_last_levels(dir, levels)
    }

    /// Writes an image backup of the latest snapshot into `dir` ([`crate::image_backup`]).
    pub fn backup_image(&self, dir: &std::path::Path) -> StoreResult<crate::ImageManifest> {
        crate::image_backup::backup_image(self, dir, false)
    }

    /// A read replica's start: [`Self::backup_image`], refused
    /// ([`crate::StoreError::CompactPrimary`]) where the version written is stored over
    /// representatives, which the image doesn't say.
    pub fn replication_image(&self, dir: &std::path::Path) -> StoreResult<crate::ImageManifest> {
        crate::image_backup::backup_image(self, dir, true)
    }

    /// A read replica's feed: the committed records after revision `after`, at most about
    /// `max_bytes` ([`nrese_engine::Engine::log_since`]). An error for a log that no
    /// longer holds them (`EngineError::LogTruncated`): the replica starts from an image.
    /// Refused ([`crate::StoreError::CompactPrimary`]) where the version served is stored
    /// over representatives: the records don't say so, and a replica would read them as
    /// they are. Where the log no longer holds them, the version served now answers: a
    /// replica started again from an image would be refused that image too.
    pub fn replication_log(
        &self,
        after: u64,
        max_bytes: usize,
    ) -> StoreResult<nrese_engine::LogBatch> {
        self.engine
            .log_since(after, max_bytes)
            .map_err(|error| match (error, self.engine.equality()) {
                (EngineError::LogTruncated { .. }, Some(_)) => crate::StoreError::CompactPrimary,
                (error, _) => crate::StoreError::Engine(error),
            })
            .and_then(|batch| match batch.equality {
                Some(_) => Err(crate::StoreError::CompactPrimary),
                None => Ok(batch),
            })
    }

    /// The latest revision and what that version holds: a replica checks it against its
    /// primary's at the same revision ([`nrese_engine::LogBatch::counts`]).
    pub fn replication_counts(&self) -> (u64, nrese_engine::LogCounts) {
        self.engine.log_counts()
    }

    /// Applies a primary's records on this store, a read replica: each becomes a commit
    /// with the primary's revision ([`nrese_engine::Engine::apply_log`]). Returns the
    /// revision reached. Support graph sets start afresh (the records don't say what they
    /// touched in the sets' terms); nothing is reasoned here, the records carry the
    /// inferences.
    ///
    /// The answer says what it carries (`expected`): one that doesn't hold exactly that is
    /// refused with nothing applied. `stop` ends it between records; what was published
    /// before stays ([`nrese_engine::Applied`]). Records before an error may be applied too:
    /// [`Self::current_revision`] says how far. On a store that isn't a read replica
    /// ([`crate::StoreConfig::replica`]) it is refused before anything changes, its marker
    /// included ([`crate::StoreError::NotAReplica`]).
    pub fn apply_replication_log(
        &self,
        frames: &[u8],
        expected: &nrese_engine::LogExpectation,
        stop: &StopSource,
    ) -> StoreResult<nrese_engine::Applied> {
        if !self.config.replica {
            return Err(crate::StoreError::NotAReplica);
        }
        // A marker left from a start as a primary would vouch, after a restart, for the
        // records applied here (nothing reasons on a replica to write one again).
        if self.marker.load(std::sync::atomic::Ordering::Acquire) {
            self.invalidate_reasoning()?;
        }
        let before = self.current_revision();
        let receipt = Self::REPLICA_RECEIPT;
        let applied = self
            .engine
            .apply_log_with_certificate(frames, expected, stop, || {
                #[cfg(test)]
                hooks::run(&hooks::REPLICA_RECORD);
                Some(self.unreasoned_basis(receipt))
            });
        #[cfg(test)]
        hooks::run(&hooks::AFTER_WRITE_PUBLICATION);
        let view = self.engine.snapshot();
        // Whatever was published, a whole answer or the records before a stop or a
        // failure, the support sets start afresh.
        if view.revision() != before {
            self.supports().forget();
        }
        self.refresh_kept_shapes(&view, stop);
        applied.map_err(crate::StoreError::Engine)
    }

    /// At most `limit` resources whose labels' or local names' words begin with the words
    /// of `typed`, best first ([`crate::autocomplete`]); for a scope that reads every graph.
    pub fn autocomplete(
        &self,
        scope: &crate::ReadScope,
        typed: &str,
        limit: usize,
        infer: bool,
    ) -> StoreResult<Vec<crate::autocomplete::Suggestion>> {
        scope.require_all("autocompletion")?;
        // A reader's corpora draw from the request's envelope, as a query's do.
        let search_scope = self.search_scope();
        let budget = (search_scope == crate::SearchScope::Reader)
            .then(|| std::sync::Arc::new(self.envelope(None).part()));
        Ok(crate::autocomplete::autocomplete(
            &self.engine.snapshot(),
            read_model(infer),
            typed,
            limit,
            search_scope,
            budget.as_ref(),
        )?)
    }

    /// The named graphs `scope` reads (RDF4J's `/contexts`).
    pub fn contexts(&self, scope: &crate::ReadScope) -> Vec<nrese_rdf::Term> {
        let mut graphs = crate::statements::contexts(&self.engine.snapshot());
        if let Some(access) = scope.access() {
            graphs.retain(|graph| match graph {
                nrese_rdf::Term::NamedNode(node) => access.patterns.allows(node.as_str()),
                _ => false,
            });
        }
        graphs
    }

    /// Installs who answers `SERVICE` calls (for every clone of this store); the first
    /// client installed stays. Without one, `SERVICE` is an error.
    pub fn set_service_client(&self, client: std::sync::Arc<dyn nrese_sparql::ServiceClient>) {
        let _ = self.settings.services.set(nrese_sparql::Services(client));
    }

    /// Who answers `SERVICE` calls, if a client is installed.
    pub fn services(&self) -> Option<nrese_sparql::Services> {
        self.settings.services.get().cloned()
    }

    /// Applies and commits `command` for `requester` without validation gates: only for a
    /// system or scratch store's writes ([`SystemStore`]) and the store's unit tests. Every
    /// other write goes through [`crate::MutationPipeline`].
    fn apply_ungated(
        &self,
        command: &MutationCommand,
        requester: &crate::Requester,
    ) -> StoreResult<MutationCommitReport> {
        let publication = RecordPublication::default();
        publication.told(self.apply_ungated_noted(command, requester, &publication))
    }

    fn apply_ungated_noted(
        &self,
        command: &MutationCommand,
        requester: &crate::Requester,
        publication: &RecordPublication,
    ) -> StoreResult<MutationCommitReport> {
        self.refuse_on_replica()?;
        let mut tx = self.engine.try_transaction()?;
        let receipt = self.ungated_receipt();
        let withheld = self.invalidate_held(
            tx.writer().expect("a transaction holds the writer slot"),
            receipt,
        )?;
        let cancellation = CancellationToken::new();
        let context = self.update_context(self.envelope(None), &cancellation);
        // No rules run with this write, so no inferred statement follows its operations.
        let report = command.apply(&mut tx, requester, &context, &mut |_, _, _| Ok(()))?;
        if let Some(withheld) = withheld {
            tx.vouch(withheld);
        }
        tx.tell(publication.cell(receipt));
        let summary = tx.commit()?;
        #[cfg(test)]
        hooks::run(&hooks::AFTER_WRITE_PUBLICATION);
        self.refresh_kept_shapes(&self.engine.snapshot(), &StopSource::none());
        Ok(report.committed(summary.revision))
    }

    // A system store's writes, every graph, no gates (see `apply`). Everything else goes
    // through the mutation pipeline, which has the same methods, gated.

    /// The store's unit tests write past the gates as a system store does.
    #[cfg(test)]
    pub(crate) fn update_ungated(
        &self,
        request: &SparqlUpdateRequest,
    ) -> StoreResult<UpdateExecutionReport> {
        self.update_past_gates(request)
    }

    fn update_past_gates(
        &self,
        request: &SparqlUpdateRequest,
    ) -> StoreResult<UpdateExecutionReport> {
        match self.apply_ungated(
            &MutationCommand::Update(request.clone()),
            &crate::Requester::all(),
        )? {
            MutationCommitReport::Applied { revision } => Ok(UpdateExecutionReport {
                applied: true,
                revision,
            }),
            other => unreachable!("update produced {other:?}"),
        }
    }

    #[cfg(test)]
    pub(crate) fn update_str_ungated(&self, update: &str) -> StoreResult<UpdateExecutionReport> {
        self.update_ungated(&SparqlUpdateRequest::new(update))
    }

    fn graph_write_past_gates(
        &self,
        request: &crate::GraphWriteRequest,
    ) -> StoreResult<crate::GraphWriteReport> {
        match self.apply_ungated(
            &MutationCommand::GraphWrite(request.clone()),
            &crate::Requester::all(),
        )? {
            MutationCommitReport::GraphWrite(report) => Ok(report),
            other => unreachable!("graph write produced {other:?}"),
        }
    }

    /// Loads RDF files through the engine's bulk path: parallel parsing and interning, one
    /// sort, one revision, no validation gates. For initial loads and full restores; use
    /// the mutation pipeline for regular writes.
    pub fn bulk_load(&self, request: &BulkLoadRequest) -> StoreResult<BulkLoadReport> {
        self.bulk_load_with(request, &crate::LoadProgress::default())
    }

    /// The import policy is fixed for the store's lifetime.
    pub fn check_bulk_load(&self) -> StoreResult<()> {
        self.config.check_bulk_load()
    }

    /// Refuses a local change of a read replica's content ([`StoreConfig::replica`]), asked
    /// first ([`EngineError::ReplicaWrite`]).
    pub(crate) fn refuse_on_replica(&self) -> StoreResult<()> {
        match self.config.replica {
            true => Err(crate::StoreError::Engine(EngineError::ReplicaWrite)),
            false => Ok(()),
        }
    }

    /// [`Self::bulk_load`], reporting to `progress` and stopping when it is cancelled.
    pub fn bulk_load_with(
        &self,
        request: &BulkLoadRequest,
        progress: &crate::LoadProgress,
    ) -> StoreResult<BulkLoadReport> {
        self.refuse_on_replica()?;
        let run = progress.begin();
        self.check_bulk_load()?;
        #[cfg(feature = "fault-points")]
        self.load_panic_point(LoadPanic::BeforeRead);
        let invalid = request.invalid.unwrap_or(self.config.invalid_statements);
        let receipt = self.import_receipt();
        let invalidate =
            |writer: nrese_engine::WriterHeld<'_>, receipt| self.invalidate_held(writer, receipt);
        let loaded = run.told(bulk_load(
            &self.engine,
            request,
            &run,
            invalid,
            &self.quarantine,
            receipt,
            &invalidate,
        ));
        #[cfg(test)]
        hooks::run(&hooks::AFTER_WRITE_PUBLICATION);
        // An error can follow a publication. Count the shapes that are served.
        self.refresh_kept_shapes(&self.engine.snapshot(), &progress.stop());
        #[cfg(feature = "fault-points")]
        if loaded.is_ok() {
            self.load_panic_point(LoadPanic::BeforeReturn);
        }
        loaded
    }

    /// Test hook: the next bulk load panics at `at`.
    #[cfg(feature = "fault-points")]
    pub fn panic_next_bulk_load(&self, at: LoadPanic) {
        *self
            .load_panic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// Panics if [`Self::panic_next_bulk_load`] armed `here`, once.
    #[cfg(feature = "fault-points")]
    pub fn load_panic_point(&self, here: LoadPanic) {
        let mut armed = self
            .load_panic
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *armed == Some(here) {
            *armed = None;
            drop(armed);
            panic!("simulated failure in a bulk load at {here:?}");
        }
    }

    /// Builds the query planner's statistics of the store as it is now and saves them
    /// beside its checkpoint ([`nrese_engine::Engine::prepare_statistics`]): the last step
    /// of a load, so that queries after a start neither wait for them nor share the
    /// machine with their build.
    pub fn prepare_statistics(&self) {
        self.engine.prepare_statistics();
    }

    /// Applies this store's consistency setting to the supplied rule program.
    pub(crate) fn program(
        &self,
        program: nrese_reasoner::RuleProgram,
    ) -> nrese_reasoner::RuleProgram {
        self.config.program(program)
    }

    /// Whether the inferred stack is current for the supplied program under this store's
    /// consistency setting. Replicas accept either OWL 2 QL fingerprint for the same rows.
    pub fn reasoning_is_current(&self, program: impl Into<nrese_reasoner::RuleProgram>) -> bool {
        let program = self.program(program.into());
        let snapshot = self.engine.snapshot();
        Self::reasoning_state_at(&snapshot)
            .is_some_and(|state| self.program_is_current_at(state, &program, &snapshot))
    }

    pub(crate) fn program_is_current_at(
        &self,
        state: &crate::ReasoningState,
        program: &nrese_reasoner::RuleProgram,
        snapshot: &Snapshot,
    ) -> bool {
        let current = |program| {
            state.is_current_with(
                program,
                self.config.hide_unnamed_classes,
                self.config.equality_compact,
                || crate::reasoning_state::nil_equated(snapshot),
            )
        };
        current(program)
            || (self.config.replica
                && program.base() == Some(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
                && current(&program.clone().with_closure_denials(false)))
    }

    /// Why the statement `subject predicate object` holds under `program`: a derivation of
    /// it from asserted statements, the statement first ([`crate::reasoning::explain_fact`]).
    /// `None` if it doesn't hold; [`StoreError::Incomplete`] if it holds and the search found
    /// no derivation within its limits.
    ///
    /// Requires a grant to read every graph.
    pub fn explain_statement(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        scope: &crate::ReadScope,
        subject: nrese_rdf::TermRef<'_>,
        predicate: nrese_rdf::TermRef<'_>,
        object: nrese_rdf::TermRef<'_>,
    ) -> StoreResult<Option<Vec<crate::reasoning::InferenceStep>>> {
        scope.require_explanation_access()?;
        let snapshot = self.explanation_snapshot();
        self.explain_statement_at(&snapshot, program.into(), [subject, predicate, object])
    }

    /// [`Self::explain_statement`] at `snapshot`, for a reader of every graph.
    pub(crate) fn explain_statement_at(
        &self,
        snapshot: &Snapshot,
        program: nrese_reasoner::RuleProgram,
        statement: [nrese_rdf::TermRef<'_>; 3],
    ) -> StoreResult<Option<Vec<crate::reasoning::InferenceStep>>> {
        let envelope = self.explanation_envelope();
        self.view_of(snapshot, None, || envelope.clone(), None)?;
        let regime = nrese_sparql::Regime::of_ruleset(&program.name());
        let program = self.bound_program(snapshot, self.program(program))?;
        let Some(fact) = Self::fact_of(snapshot, statement) else {
            return Ok(None);
        };
        let found = self.proof_within(|stop| {
            nrese_reasoner::engine::explain_fact_until(&program, snapshot, fact, None, stop)
        })?;
        (found.transpose())
            .map_err(|exhausted| self.unexplained(snapshot, regime, "rules", exhausted))
    }

    /// The answer for a statement that isn't explained nor told not to hold, and `why`, which
    /// `source` says: such as one the rules hold, whose search for a derivation or for
    /// justifications found none within its limits.
    pub(crate) fn unexplained(
        &self,
        snapshot: &Snapshot,
        regime: nrese_sparql::Regime,
        source: &'static str,
        why: impl fmt::Display,
    ) -> StoreError {
        let claim = self.assess(
            Revision::Committed(snapshot),
            Evidence::Unexplained {
                regime,
                source,
                why: why.to_string(),
            },
        );
        StoreError::Incomplete(Box::new(crate::IncompleteAnswer {
            status: claim,
            unresolved: Vec::new(),
        }))
    }

    /// The justifications of the statement `subject predicate object` under `program`:
    /// minimal sets of asserted statements it follows from, as `mode` asks
    /// ([`crate::reasoning::justify_fact`]). `None` if the rules don't hold it;
    /// [`StoreError::Incomplete`] if they do and the search found none within its limits. Under
    /// `owl2-dl` OWL 2 DL may have justifications the rules don't know: only [`One`] can be
    /// complete then, and `Core` and `Union` aren't sound; nor where a limit cut the search. Of a
    /// membership on the rules' route they know every one (`why_not_every_reason`). Whether
    /// OWL 2 DL entails the statement is [`Self::explain_held`]'s to say.
    /// Requires a grant to read every graph.
    ///
    /// [`One`]: crate::reasoning::JustificationMode::One
    pub fn justify_statement(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        scope: &crate::ReadScope,
        statement: [nrese_rdf::TermRef<'_>; 3],
        mode: crate::reasoning::JustificationMode,
    ) -> StoreResult<Option<StatementJustification>> {
        scope.require_explanation_access()?;
        let program = program.into();
        let dl = self.dl().mode_of(&program);
        let snapshot = self.explanation_snapshot();
        self.justify_statement_at(&snapshot, dl, program, statement, mode)
    }

    /// [`Self::justify_statement`] at `snapshot`, for a reader of every graph; whether the
    /// statement is asked under `owl2-dl`, and beside user rules.
    pub(crate) fn justify_statement_at(
        &self,
        snapshot: &Snapshot,
        (under_dl, user_rules): (bool, bool),
        program: nrese_reasoner::RuleProgram,
        statement: [nrese_rdf::TermRef<'_>; 3],
        mode: crate::reasoning::JustificationMode,
    ) -> StoreResult<Option<StatementJustification>> {
        use crate::dl::explain::{PART, stands_alone, why_not_every_reason};
        let envelope = self.explanation_envelope();
        self.view_of(snapshot, None, || envelope.clone(), None)?;
        let regime = nrese_sparql::Regime::of_ruleset(&program.name());
        let program = self.bound_program(snapshot, self.program(program))?;
        let Some(fact) = Self::fact_of(snapshot, statement) else {
            return Ok(None);
        };
        // `one` asks for no more than it gets.
        let of_all = under_dl && mode != crate::reasoning::JustificationMode::One;
        let beyond = of_all
            .then(|| why_not_every_reason(snapshot, user_rules, statement))
            .flatten();
        let found = self.proof_within(|stop| {
            let stands = |set: &[[u64; 3]]| stands_alone(snapshot, set, stop);
            let stands =
                (of_all && beyond.is_none()).then_some(&stands as &dyn Fn(&[[u64; 3]]) -> bool);
            nrese_reasoner::engine::justify_fact_until(
                &program, snapshot, fact, mode, None, stands, stop,
            )
        })?;
        let found = (found.transpose())
            .map_err(|exhausted| self.unexplained(snapshot, regime, "rules", exhausted))?;
        Ok(found.map(|answer| {
            let beyond = beyond.or_else(|| (!answer.stand).then(|| PART.to_owned()));
            let claim = self.assess(
                Revision::Committed(snapshot),
                Evidence::Justified {
                    regime,
                    mode,
                    cut: !answer.complete,
                    beyond,
                    open: Vec::new(),
                },
            );
            StatementJustification {
                mode: answer.mode,
                sets: answer.sets,
                complete: claim.complete,
                verified: answer.verified,
                claim,
            }
        }))
    }

    fn proof_within<T>(
        &self,
        read: impl FnOnce(nrese_reasoner::eval::Stop<'_>) -> Option<T>,
    ) -> StoreResult<Option<T>> {
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(ExplanationStage::Proof);
        let memory = self.memory_stop();
        let answer = read(&|| memory.exceeded());
        memory.error(Default::default()).map_or(Ok(answer), Err)
    }

    /// `program` with its constants by the snapshot's ids, without the writer: a constant
    /// the store doesn't hold gets an id no statement uses (its rules can't fire); or the
    /// refusal of a process past its memory limit ([`Self::interruption_refusal`]).
    fn bound_program(
        &self,
        snapshot: &nrese_engine::Snapshot,
        program: nrese_reasoner::RuleProgram,
    ) -> StoreResult<crate::reasoning::Program> {
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(ExplanationStage::Program);
        let unknown = std::cell::Cell::new(u64::MAX >> 1);
        let compiled = crate::reasoning::Program::compile(&program, &|term| {
            snapshot.lookup(term).unwrap_or_else(|| {
                unknown.set(unknown.get() - 1);
                nrese_engine::TermId::from_raw(unknown.get())
            })
        });
        #[cfg(test)]
        hooks::PROGRAM_COMPILED.set(Some(compiled.program.fingerprint()));
        compiled
            .hiding_unnamed_classes(self.config.hide_unnamed_classes)
            .map_err(|interrupted| self.interruption_refusal(interrupted))
    }

    pub(crate) fn explanation_snapshot(&self) -> Snapshot {
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(ExplanationStage::Snapshot);
        self.engine.snapshot()
    }

    pub(crate) fn explanation_envelope(&self) -> nrese_exec::Envelope {
        #[cfg(feature = "fault-points")]
        self.record_explanation_work(ExplanationStage::Envelope);
        self.envelope(None)
    }

    /// Counts, in order: explanation snapshots and envelopes, read view admissions,
    /// program bindings, explanation proof searches and DL explanation ontology lookups.
    #[cfg(feature = "fault-points")]
    pub fn explanation_work(&self) -> [usize; 6] {
        self.explanation_work.counts()
    }

    #[cfg(feature = "fault-points")]
    pub(crate) fn record_explanation_work(&self, stage: ExplanationStage) {
        self.explanation_work.record(stage);
    }

    /// Whether the closure of `version` leaves out a list axiom, asked once a version.
    pub(crate) fn lists_left_out(&self, version: &nrese_engine::Snapshot) -> bool {
        crate::reader_facts::ReaderFacts::of_every_graph(version).leaves_out_a_list(version)
    }

    /// The QL rewriting's report of `prepared`'s read of the data `at`, certified
    /// ([`crate::dl::query::certify_report`]) with this store's record of the lists its
    /// closure leaves out.
    fn certify_ql(
        &self,
        ql: Option<&mut nrese_sparql::ql::QlReport>,
        prepared: &PreparedQuery,
        at: Revision<'_>,
    ) {
        let Some(ql) = ql else { return };
        let snapshot = at.snapshot();
        let dl = Certificate::of(snapshot).is_some_and(|certificate| certificate.dl);
        if told_no_status(prepared, dl, true, self.config.equality_compact) {
            return;
        }
        crate::dl::query::certify_report(
            Some(&mut ql.completeness),
            prepared.reads(),
            Some((at.base(), snapshot)),
            self.canonical_spelling_read(prepared, snapshot),
            self,
            self.own(prepared, at).as_ref(),
        );
    }

    fn canonical_spelling_read(
        &self,
        prepared: &PreparedQuery,
        snapshot: &nrese_engine::Snapshot,
    ) -> bool {
        if !self.settings.equality_canonical
            || prepared.read_model() == ReadModel::Asserted
            || prepared.access().is_some()
        {
            return false;
        }
        let (query, reads) = prepared.reads();
        // Scoped inference has its own inferred layer and keeps the unchecked reason.
        reads.compares_objects(query)
            && (prepared.inference_scope.is_some()
                || prepared
                    .canonical_equality_in_scope(snapshot, self.settings.union_default_graph))
    }

    /// A statement by the snapshot's ids; `None` if a term isn't in the store.
    fn fact_of(
        snapshot: &nrese_engine::Snapshot,
        [s, p, o]: [nrese_rdf::TermRef<'_>; 3],
    ) -> Option<[u64; 3]> {
        Some([
            snapshot.lookup(s)?.raw(),
            snapshot.lookup(p)?.raw(),
            snapshot.lookup(o)?.raw(),
        ])
    }

    /// An operation's stop under this store's process-memory policy; zero disables it.
    /// Opening a store never changes the process owner's global safety fallback.
    /// The limit is found here, at the operation's start ([`Self::process_memory_bytes`]);
    /// where it can't be, the watch reads as unread: the operation has no room and stops
    /// ([`nrese_exec::memory::MemoryStopCause::Unread`]).
    pub(crate) fn memory_stop(&self) -> MemoryStop {
        #[cfg(test)]
        if let Some(watch) = ql_process_memory_tests::watch() {
            return watch;
        }
        #[cfg(test)]
        if let Some((limit, read)) = test_memory_watch::current() {
            return MemoryStop(Some(nrese_exec::memory::MemoryWatch::with_reader(
                limit, read,
            )));
        }
        MemoryStop::of(self.process_memory_bytes())
    }

    /// Watches an existing DL deadline, or starts the configured DL budget here.
    pub(crate) fn dl_stop(&self, deadline: Option<nrese_dl::limits::Deadline>) -> DlStop {
        DlStop {
            deadline: deadline
                .unwrap_or_else(|| nrese_dl::limits::Deadline::after(self.config.dl.timeout)),
            memory: self.memory_stop(),
        }
    }

    /// The refusal of an operation the process's memory `interrupted` before it reasoned (a
    /// program's compilation, [`crate::reasoning::Program::hiding_unnamed_classes`]), as
    /// [`MemoryStop::error`] names it; nothing of the operation is applied.
    pub(crate) fn interruption_refusal(
        &self,
        interrupted: nrese_reasoner::delta::Interrupted,
    ) -> crate::StoreError {
        let limit = nrese_exec::memory::process_limit().unwrap_or(0);
        let refusal = self.memory_stop().error(interrupted);
        refusal.unwrap_or(crate::StoreError::ProcessMemoryLimit { limit })
    }

    /// A part of the process's budget ([`crate::Runtime::memory`]) of its own, for what
    /// a store operation outside any request charges (a rematerialisation's consistency
    /// violations): a refusal marks this part only. Without a process budget it is
    /// unlimited by setting, bounded only by [`Self::memory_stop`].
    pub(crate) fn operation_memory(&self) -> std::sync::Arc<nrese_exec::Budget> {
        std::sync::Arc::new(nrese_exec::Budget::unlimited().within(self.runtime().memory()))
    }

    /// The closure's size with equality replicated and over representatives, for
    /// `program` on the asserted data, or an explicit diagnostic if stopped. A read replica
    /// doesn't compute it: the report is available on its primary.
    pub fn equality_report(&self, program: impl Into<nrese_reasoner::RuleProgram>) -> String {
        if self.config.replica {
            return "equality: not computed on a read replica; the report is available on its primary".to_owned();
        }
        let memory = self.memory_stop();
        let (stop, room) = (|| memory.exceeded(), || memory.room());
        let operation = nrese_reasoner::eval::OperationStop::new(&stop).within(&room);
        let tx = match self.engine.try_transaction() {
            Ok(tx) => tx,
            Err(error) => return format!("equality: {error}"),
        };
        let program = crate::reasoning::Program::compile(&self.program(program.into()), &|term| {
            tx.intern(term)
        });
        #[cfg(test)]
        hooks::PROGRAM_COMPILED.set(Some(program.program.fingerprint()));
        nrese_reasoner::engine::equality_report_with(&program, tx.base(), &operation)
            .unwrap_or_else(|interrupted| match memory.error(interrupted) {
                Some(unread @ crate::StoreError::MemoryUnreadable { .. }) => {
                    format!("equality: {unread}")
                }
                _ => "equality: stopped by the process memory limit".to_owned(),
            })
    }

    /// Brings the inferred stack in line with `reasoning` before the first read of whatever reads
    /// inferences ([`crate::MutationPipeline::open`], the server's start): rebuilt unless the
    /// recorded state says it is current (same rules and semantics), and without reasoning
    /// cleared, so that no read sees leftover inferences. A replica's come with its primary's
    /// records and stay. The `owl2-dl` mode follows `reasoning`, with the new inferences where
    /// there are any.
    ///
    /// An error before the new inferences are published changes nothing: the old ones, their
    /// mode, their record and the store's hold stay, and the next call tries again.
    /// [`Installed`](crate::StoreError::Installed) says that they are
    /// published, and right; the next open makes them again.
    pub fn settle_inferences(
        &self,
        reasoning: &nrese_reasoner::ReasonerConfig,
    ) -> StoreResult<SettledInferences> {
        let program = &reasoning.materialised_program();
        let current = |program| self.reasoning_is_current(program);
        let fit = || self.config.replica || program.as_ref().is_some_and(current);
        let fits = self.use_dl_where(reasoning.mode().is_dl(), reasoning.rules.is_some(), fit);
        Ok(match program {
            _ if self.config.replica => SettledInferences::Replica,
            Some(_) if fits => SettledInferences::Current,
            Some(program) => {
                // Why, as far as the record tells: none, or one that doesn't fit, whatever
                // part of the rules or their settings it is.
                let recorded = self.reasoning_state().map(|state| state.ruleset);
                let reason = match recorded {
                    None => "there is no usable record of the inferences",
                    Some(_) => "the recorded inferences don't fit these rules or their settings",
                };
                let on_disk = self.config.mode == StoreMode::OnDisk;
                let data_dir = on_disk.then(|| self.config.data_dir.display());
                tracing::info!(
                    data_dir = data_dir.map(tracing::field::display),
                    stated = self.engine.snapshot().len_in(nrese_engine::ReadModel::Asserted),
                    ruleset = %program.name(),
                    recorded = recorded.as_deref(),
                    "deriving the inferences, as {reason}; the store serves nothing until this is done"
                );
                self.rematerialise(program)?;
                SettledInferences::Rebuilt
            }
            None => SettledInferences::Cleared(self.clear_inferred()?),
        })
    }

    /// Replaces the inferred stack with `program`'s closure over the asserted data, as one
    /// revision (see [`crate::reasoning`]). For after bulk loads, at startup and after a
    /// change of rules; commits keep it current afterwards. Register `program` as well
    /// ([`Self::use_reasoning_rules`]; the mutation pipeline registers its own): while the
    /// rules in place aren't the ones the stack was made with, the new stack isn't certified
    /// and readers of some graphs who see inferred statements are refused
    /// until the store is rematerialised under the rules in place. A store used
    /// as a library that rematerialises with no reasoner registered (no pipeline) reads a
    /// later version without inferred statements or certificate as one no reasoning can
    /// leave answers out of: no status, not `not-certified`; a server registers its rules
    /// first. A program that names its mode ([`dl`](nrese_reasoner::RuleProgram::dl)) switches the
    /// `owl2-dl` mode with the publication of its closure.
    pub fn rematerialise(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
    ) -> StoreResult<crate::reasoning::MaterialisationReport> {
        self.rematerialise_until(program, nrese_reasoner::eval::NEVER)
    }

    /// [`Self::rematerialise`], stopped when `stop` fires: then nothing changes and
    /// [`StoreError::MaterialisationCancelled`](crate::StoreError) is returned. It also
    /// stops when the process passes its memory limit
    /// ([`crate::StoreConfig::process_memory_bytes`]), with
    /// [`StoreError::ProcessMemoryLimit`](crate::StoreError).
    pub fn rematerialise_until(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        stop: nrese_reasoner::eval::Stop<'_>,
    ) -> StoreResult<crate::reasoning::MaterialisationReport> {
        self.rematerialise_noted(program, stop, None)
    }

    pub fn rematerialise_recording(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        stop: nrese_reasoner::eval::Stop<'_>,
        publication: RecordPublication,
    ) -> StoreResult<crate::MaterialisationReport> {
        self.rematerialise_noted(program, stop, Some(&publication))
    }

    pub(crate) fn rematerialise_noted(
        &self,
        program: impl Into<nrese_reasoner::RuleProgram>,
        stop: nrese_reasoner::eval::Stop<'_>,
        publication: Option<&RecordPublication>,
    ) -> StoreResult<crate::reasoning::MaterialisationReport> {
        self.refuse_on_replica()?;
        let rules = &self.program(program.into());
        let started = std::time::Instant::now();
        let rematerialisation = self.engine.try_rematerialisation()?;
        let asserted = rematerialisation
            .base()
            .len_in(nrese_engine::ReadModel::Asserted);
        let program =
            crate::reasoning::Program::compile(rules, &|term| rematerialisation.intern(term))
                .hiding_unnamed_classes(self.config.hide_unnamed_classes)
                .map_err(|interrupted| self.interruption_refusal(interrupted))?
                .by_representatives(self.config.equality_by_representatives)
                .storing_representatives(self.config.equality_compact);
        let memory = self.memory_stop();
        let caller = stop;
        let stop = || caller() || memory.exceeded();
        let room = || memory.room();
        let stopped = |interrupted| {
            memory
                .error(interrupted)
                .unwrap_or(crate::StoreError::MaterialisationCancelled)
        };
        let operation = nrese_reasoner::eval::OperationStop::new(&stop).within(&room);
        let closure = crate::reasoning::materialise_with(
            &program,
            rematerialisation.base(),
            &operation,
            &self.operation_memory(),
        )
        .map_err(stopped)?;
        // 0 exactly when consistent; a lower bound where the list stopped at its budget.
        let violations = closure.violations.at_least();
        let violations_at_least = !closure.violations.complete();
        let inferred = closure.inferred.len() as u64;
        let base = rematerialisation.base();
        let reported = crate::reasoning::MaterialisationReport::default()
            .with_diagnostics(&closure.diagnostics, &|id| {
                crate::reasoning::decoded(base.decode(nrese_engine::TermId::from_raw(id)), id)
            });
        crate::reasoning::log_diagnostics(
            &reported.diagnostics,
            reported.diagnostics_total,
            "materialisation skipped an ontology axiom",
        );
        // The mode the closure is made for: in its record, and the store's once it is published.
        // Under `owl2-dl`, whether it decides the violations (`ReasoningState::undecided`).
        let mode = self.dl.mode_of(rules);
        let undecided = (violations > 0 && mode.0)
            .then(|| {
                let task = self.dl_stop(None);
                self.dl.undecided(base, &self.config.dl.treatments, &|| {
                    stop() || task.reached()
                })
            })
            .flatten();
        let ruleset = rules.name();
        let ql = if self.assesses_ql(&ruleset) {
            let previous = PublicationBasis::of(base).and_then(|basis| {
                Some((
                    basis.ql.as_ref()?,
                    basis.ql_identity?,
                    &basis.certificate.as_ref()?.state.ruleset,
                ))
            });
            let reused = match previous {
                Some((ql, identity, previous_ruleset)) => ql.reuse_at(
                    identity,
                    base,
                    &self.engine.snapshot(),
                    previous_ruleset,
                    &ruleset,
                )?,
                None => None,
            };
            if reused.is_some() {
                reused
            } else {
                self.ql_assessment(
                    base,
                    &ruleset,
                    &self.operation_memory(),
                    AssessmentStop::new(caller, &|| memory.exceeded(), memory.watch()),
                    None,
                    std::sync::Arc::clone(&self.ql_kept),
                )?
            }
        } else {
            None
        };
        // QL scratch is gone. The outer operation takes its own fresh reading.
        if caller() {
            return Err(StoreError::MaterialisationCancelled);
        }
        if ql.as_ref().is_some_and(|ql| ql.stopped_for_memory()) {
            nrese_engine::memory::release_between_rounds();
            #[cfg(test)]
            hooks::run(&hooks::AFTER_QL_MEMORY_RELEASE);
            let current_memory = self.memory_stop();
            if current_memory.exceeded()
                && let Some(error) =
                    current_memory.error(nrese_reasoner::delta::Interrupted::default())
            {
                return Err(error);
            }
        } else if stop() {
            return Err(stopped(nrese_reasoner::delta::Interrupted::default()));
        }
        // The marker of the closure about to be replaced goes first, durably: a stop or a
        // failed marker write between the publication and the new marker must not leave the
        // old one describing the new closure after a start.
        self.forget_marker(rematerialisation.writer())?;
        // Where asked, what the reasoner freed goes back before the inferred stack, the
        // heap's peak, is built (as between the reasoner's rounds).
        nrese_engine::memory::release_between_rounds();
        nrese_exec::heap::phase("store: inferred stack");
        #[cfg(test)]
        hooks::run(&hooks::BEFORE_PUBLICATION);
        // Published with the writer slot still held: certified before any other write. The
        // new stack comes with its reading, as its program keeps it (expanded by the id it is
        // kept over, or as stored), in one install: until then readers read the old stack in
        // its own reading, uncertified (`invalidate_held` above), and with its certificate. A
        // publication that fails installs nothing, so there is nothing to put back.
        let state = crate::ReasoningState {
            undecided,
            literals_clear: !closure.literal_equality,
            ..crate::ReasoningState::of_with(
                rules,
                self.config.hide_unnamed_classes,
                self.config.equality_compact,
                violations,
            )
        };
        let literal = match closure.literal_equality {
            true => Literal::Set,
            false => Literal::Clear,
        };
        // The whole closure assessed: the hold set by a clash, cleared by none; the rules' word
        // where the rules registered (or, with none, this rebuild's) made it.
        let hide = self.config.hide_unnamed_classes;
        let checked = self
            .supports
            .rules()
            .is_none_or(|p| state.made_by(&p, hide));
        let facts = Facts {
            literal,
            held: violations > 0,
            assessed: true,
            checked,
            rebuilt_here: true,
        };
        let reading = program.stored_equality();
        let generation = self.supports.generation();
        // A new stack starts the rewriting anew.
        let certificate = self.certificate(state.clone(), facts, &generation, None, mode);
        let ql = ql.map(|ql| (ql, base.asserted_identity()));
        let receipt = self.rebuild_receipt();
        let record = self.read_basis(Some(certificate), generation, ql, None, receipt);
        let record = record.under(mode);
        let own = RecordPublication::default();
        let publication = publication.unwrap_or(&own);
        let finished = (rematerialisation.prepare(closure.inferred, reading, Some(record.clone())))
            .and_then(|prepared| prepared.adopt(Some(record), Some(publication.cell(receipt))));
        let finished = publication.told(finished.map_err(StoreError::from))?;
        self.dl.set_active(mode.0, mode.1);
        let summary = finished.summary();
        let published = self.engine.snapshot();
        let consistency = self
            .assess(Revision::Committed(&published), Evidence::Publication(None))
            .consistency_report();
        nrese_exec::heap::phase("store: done");
        nrese_engine::memory::release_all();
        #[cfg(test)]
        hooks::run(&hooks::AFTER_PUBLICATION);
        // From here the new inferences are published: a failure says so.
        self.record_reasoning(finished.writer(), &state)
            .map_err(|error| {
                let why = format!("the inferences couldn't be recorded: {error}");
                StoreError::installed(summary.revision, std::io::Error::other(why).into())
            })?;
        self.engine.notify_publication();
        drop(finished);
        #[cfg(test)]
        hooks::run(&hooks::AFTER_REBUILD);
        // Of what this rebuild published. As `quarantined_at` has it once the rules are
        // registered, which a change of them does only after its rebuild.
        let by_ql = PublicationBasis::ql_at(&published).map(|ql| self.ql_quarantines(ql.status()));
        let by_rules = violations > 0 && (by_ql.is_none() || rules.user().is_some());
        if self.role == crate::StoreRole::Repository && (by_rules || by_ql == Some(true)) {
            // The first contradiction of what decided the quarantine: the rules' where they
            // do, else the OWL 2 QL assessment's denial and individuals, as it holds them. The
            // rules' explanation gets a stop that has fired, so that it never derives a list
            // premise, a search over the whole store; the clash and its premises remain.
            let rules_clash = by_rules.then(|| closure.violations.first()).flatten();
            let first = rules_clash.map(|violation| {
                let fired = &|| true;
                nrese_reasoner::engine::explain_violation_until(
                    &program, &violation, &published, None, None, fired,
                )
                .summary
            });
            let first = first.or_else(|| {
                let ql = PublicationBasis::ql_at(&published).filter(|_| by_ql == Some(true));
                ql?.clash_line()
            });
            let first =
                first.map(|clash| crate::error::on_a_log_line(&clash, LOGGED_CONTRADICTION_BYTES));
            self.tell_quarantine(
                &published,
                None,
                Some(violations_at_least),
                first.as_deref(),
            );
        }
        drop(published);
        tracing::info!(
            ruleset = %rules.name(),
            revision = summary.revision,
            asserted,
            inferred,
            inferred_inserted = summary.inferred_inserted,
            inferred_deleted = summary.inferred_deleted,
            violations,
            violations_at_least,
            rounds = closure.rounds,
            ms = started.elapsed().as_millis() as u64,
            "inferred stack rematerialised"
        );
        let report = crate::reasoning::MaterialisationReport {
            ruleset: rules.name(),
            revision: summary.revision,
            asserted,
            inferred,
            inferred_inserted: summary.inferred_inserted,
            inferred_deleted: summary.inferred_deleted,
            consistency,
            violations,
            violations_at_least,
            rounds: closure.rounds,
            elapsed: started.elapsed(),
            phases: closure.phases,
            ..reported
        };
        *self
            .last_materialisation
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(report.clone());
        // A rematerialisation isn't reported to the sets as commits are: readers that
        // use them would wait for a computation.
        if self.supports.in_use() {
            self.prepare_support_sets();
        }
        Ok(report)
    }

    /// The latest full materialisation's report, if one ran since the store opened.
    pub fn last_materialisation(&self) -> Option<crate::reasoning::MaterialisationReport> {
        self.last_materialisation
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// `work` in a Rayon pool of its own, `width` threads wide, whose threads have
/// [`nrese_sparql_syntax::QUERY_STACK`]; it ends before this returns, and its panic is
/// resumed here. `work`'s parallel work (a parallel sort) runs in that pool, never in the
/// caller's. The pool is entered from a plain thread: entered from a worker of another
/// pool, Rayon would wait by running that pool's queued jobs, which may need what the
/// caller holds.
fn on_stack<T: Send>(width: usize, work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(width)
        .stack_size(nrese_sparql_syntax::QUERY_STACK)
        .thread_name(|_| "nrese-open".to_owned())
        .build()
        .map_err(std::io::Error::other)?;
    #[cfg(test)]
    hooks::OPEN_POOL_WIDTH.set(Some(pool.current_num_threads()));
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("nrese-open-wait".to_owned())
            .spawn_scoped(scope, move || pool.install(work))?;
        Ok(thread
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

/// Gives `engine`'s corpora of reader-scoped searches ([`crate::SearchScope::Reader`]) a
/// budget of `bytes` within the memory the queries draw on, and `tuning`.
fn start_reader_corpora(
    engine: &Engine,
    runtime: &crate::Runtime,
    bytes: usize,
    tuning: nrese_engine::CorpusTuning,
) {
    engine.set_text_corpus_budget(std::sync::Arc::new(
        nrese_exec::Budget::new(bytes).within(runtime.query_memory()),
    ));
    engine.set_corpus_tuning(tuning);
}

/// The read model of RDF4J's `infer` parameter.
fn read_model(infer: bool) -> crate::ReadModel {
    match infer {
        true => crate::ReadModel::Materialised,
        false => crate::ReadModel::Asserted,
    }
}

/// Whether `prepared`'s reader is told `not-certified` and no more, whatever is known: a
/// reader of some graphs who sees every inference (`inferred = "visible"`) is told
/// `not-certified` wherever the OWL 2 QL rewriting ran: its assessment reads the schema of
/// every graph. Whether the rewriting runs depends on the query and the configuration, not
/// on the schema, so the token tells nothing of hidden data. So is every reader of some
/// graphs told it for a status under `owl2-dl`: whether OWL 2 DL reads the data
/// otherwise than the rules is a question of every graph's axioms
/// ([`crate::dl::query::mark`]), and the regime is the configuration's. Under compact
/// equality (`compact`) that reader reads the publication, whose closure isn't its own: it
/// is told `not-certified` for every status, the data and its assessment the publication's.
fn told_no_status(prepared: &PreparedQuery, dl: bool, rewritten: bool, compact: bool) -> bool {
    (withholds_certification(prepared) && (rewritten || compact))
        || (dl && prepared.access().is_some())
}

/// The status of its answers that `prepared`'s reader is told ([`told_no_status`]).
fn status_for_its_reader(
    prepared: &PreparedQuery,
    status: Option<nrese_sparql::Completeness>,
    rewritten: bool,
    compact: bool,
) -> Option<nrese_sparql::Completeness> {
    let dl = status.as_ref().and_then(|s| s.regime) == Some(nrese_sparql::Regime::Owl2Dl);
    match told_no_status(prepared, dl, rewritten, compact && status.is_some()) {
        true => Some(nrese_sparql::Completeness::not_certified()),
        false => status,
    }
}

fn ql_claim(
    report: nrese_sparql::ql::QlReport,
    claim: &Claim,
) -> nrese_sparql::ql::QlReport<Claim> {
    nrese_sparql::ql::QlReport {
        patterns: report.patterns,
        gathered: report.gathered,
        realised: report.realised,
        checks: report.checks,
        witnesses: report.witnesses,
        branches: report.branches,
        atoms: report.atoms,
        limits: report.limits,
        completeness: claim.clone(),
    }
}

/// Whether `prepared`'s reader, told `told`, is shown no report of the rewriting: where its
/// assessment is withheld ([`withholds_certification`]), and where its status is. Rows a
/// withheld view's rewriting gives stand; its report, a claim, doesn't.
fn withholds_report(prepared: &PreparedQuery, told: &Claim) -> bool {
    withholds_certification(prepared) || told.certification_withheld
}

/// Whether `prepared`'s reader is told no assessment of the rewriting, neither its status
/// nor its report ([`status_for_its_reader`]).
fn withholds_certification(prepared: &PreparedQuery) -> bool {
    prepared
        .access()
        .is_some_and(|access| access.inferred && !access.inferred_by_support)
}

/// Whether `op` only adds statements: an Add, or an update of `INSERT DATA` alone as it
/// parses without the store's prefixes (one that needs them counts as one that may delete).
/// Parsed charged in the room its replay parses it in (`apply_sparql_update`), so that it is
/// refused as the replay would refuse it: an envelope of its own limit within `shared`, the
/// budget the requests share, or without one a part of `memory`, the reading query's
/// envelope; released when it returns.
fn adds_only(
    op: &crate::StatementOp,
    shared: Option<std::sync::Arc<nrese_exec::SharedBudget>>,
    memory: &nrese_exec::Envelope,
    scope: &crate::ReadScope,
) -> StoreResult<bool> {
    use nrese_sparql_syntax::GraphUpdateOperation as Op;
    let request = match op {
        crate::StatementOp::Add { .. } | crate::StatementOp::AddAsWritten { .. } => {
            return Ok(true);
        }
        crate::StatementOp::Update(request) => request,
        _ => return Ok(false),
    };
    let insert = |op: &Op| matches!(op, Op::InsertData { .. });
    let own = request.memory_limit;
    let own = own.map(|limit| nrese_exec::Envelope::exact(Some(limit), shared));
    let own = own.as_ref().unwrap_or(memory);
    let charge = crate::query_executor::ParseCharge::on(own);
    // Read as its run reads it (`nrese_sparql::compat`), the charge held until the update
    // is freed.
    let parsed = nrese_sparql::compat::parse_update_charged(
        &request.update,
        std::iter::empty(),
        charge.clone(),
    );
    match parsed {
        Ok(parsed) => Ok(parsed.operations.iter().all(insert)),
        // Told as the read's refusal is, with the limit that refused it.
        Err(error) if error.memory_refusal().is_some() => {
            Err(scope.told_refusal(parse_error(error), own))
        }
        Err(_) => Ok(false),
    }
}

/// The result cache's context of an answer under `owl2-dl` in `mode`: a tag no other
/// context starts with, the mode, then the status, every field of it.
fn dl_context(mode: crate::DlAnswers, status: &nrese_sparql::Completeness) -> Vec<u8> {
    use crate::DlAnswers::{CertainWhereComplete, Exact, Sound};
    let mode = match mode {
        CertainWhereComplete => 0,
        Sound => 1,
        Exact => 2,
    };
    let mut context = vec![b'D', mode];
    status.write_cache_context(&mut context);
    context
}

/// The result cache's context of an answer outside the DL bounds: its whole status, or
/// none, each with a tag of its own, after a byte for whether the QL rewriting ran (what
/// a reader is told depends on it: [`status_for_its_reader`]).
fn context_outside_dl(status: Option<&nrese_sparql::Completeness>, rewritten: bool) -> Vec<u8> {
    let Some(status) = status else {
        let mut context = Vec::with_capacity(3);
        context.extend_from_slice(&[u8::from(rewritten), b'N']);
        return context;
    };
    let mut context = Vec::with_capacity(3);
    context.extend_from_slice(&[u8::from(rewritten), b'S']);
    status.write_cache_context(&mut context);
    context
}

/// A run or an EXPLAIN of `prepared` as its reader may be told it. A
/// reader of every graph is told everything. Another is told only what comes from its query
/// and its answer: `redact` takes an EXPLAIN's operators (their estimates, the order and the
/// operators those chose, their rows, the dictionary work they report, their times) and its
/// rewrites (an estimate decides some, as eager aggregation), all read from statistics and
/// scans of every graph, and its QL rewriting's status and report where they would read
/// the schema of every graph; a memory refusal goes
/// through the scope's boundary ([`crate::ReadScope::told`]) as `entry`'s.
fn for_its_reader<T>(
    prepared: &PreparedQuery,
    entry: crate::EntryPoint,
    memory: &nrese_exec::Envelope,
    whole: StoreResult<T>,
    redact: impl FnOnce(&mut T),
) -> StoreResult<T> {
    let scope = crate::ReadScope::of(prepared.access().cloned());
    let mut whole = scope.told(entry, || memory.clone(), whole)?;
    if !scope.reads_everything() || prepared.inference_scope.is_some() {
        redact(&mut whole);
    }
    Ok(whole)
}

#[cfg(test)]
pub(crate) mod test_memory_watch {
    use std::cell::Cell;

    use nrese_exec::memory::Reading;

    type Override = (u64, fn() -> Reading);

    thread_local! {
        static OVERRIDE: Cell<Option<Override>> = const { Cell::new(None) };
        static ONCE: Cell<bool> = const { Cell::new(false) };
        static MADE: Cell<usize> = const { Cell::new(0) };
    }

    /// The override for a watch being made now; it counts the watch ([`made`]).
    pub(super) fn current() -> Option<Override> {
        let current = if ONCE.get() {
            ONCE.set(false);
            OVERRIDE.take()
        } else {
            OVERRIDE.get()
        };
        if current.is_some() {
            MADE.set(MADE.get() + 1);
        }
        current
    }

    /// The watches made on this thread under the override since [`with`] last installed it.
    pub(crate) fn made() -> usize {
        MADE.get()
    }

    /// `run` in a process just within its limit: no poll fires, and an allocation of a
    /// megabyte has no room.
    pub(crate) fn with_little_room<T>(run: impl FnOnce() -> T) -> T {
        const LIMIT: u64 = 1 << 30;
        with(LIMIT, || Ok(LIMIT - (1 << 20) + 1), run)
    }

    /// A valid literal of a megabyte, `rdf:JSON`, in SPARQL's syntax and on its own: an object
    /// whose members each have a name of their own. Reading it takes a list of a megabyte.
    pub(crate) fn long_json() -> (String, nrese_rdf::Literal) {
        let members: Vec<String> = (0..65_000).map(|n| format!("\"n{n:06}\":{n}")).collect();
        let text = format!("{{{}}}", members.join(","));
        let json = nrese_rdf::vocab::rdf::JSON;
        let written = format!("'{text}'^^<{}>", json.as_str());
        let literal = nrese_rdf::Literal::new_typed_literal(text, json);
        (written, literal)
    }

    /// Installs `read` under `limit` for watches created on this thread while `run` executes.
    pub(crate) fn with<T>(limit: u64, read: fn() -> Reading, run: impl FnOnce() -> T) -> T {
        struct Guard(Option<Override>, bool);
        impl Drop for Guard {
            fn drop(&mut self) {
                OVERRIDE.set(self.0);
                ONCE.set(self.1);
            }
        }
        let previous = OVERRIDE.replace(Some((limit, read)));
        let previous_once = ONCE.replace(false);
        MADE.set(0);
        let _guard = Guard(previous, previous_once);
        run()
    }

    /// Installs `read` under `limit` for the next watch created on this thread while `run`
    /// executes; later watches use the store's own memory setting.
    pub(crate) fn with_once<T>(limit: u64, read: fn() -> Reading, run: impl FnOnce() -> T) -> T {
        struct Guard(Option<Override>, bool);
        impl Drop for Guard {
            fn drop(&mut self) {
                OVERRIDE.set(self.0);
                ONCE.set(self.1);
            }
        }
        let previous = OVERRIDE.replace(Some((limit, read)));
        let previous_once = ONCE.replace(true);
        MADE.set(0);
        let _guard = Guard(previous, previous_once);
        run()
    }
}

#[cfg(test)]
#[path = "ql_consistency/process_memory_tests.rs"]
pub(crate) mod ql_process_memory_tests;

#[cfg(test)]
#[path = "service/ql_setting_tests.rs"]
mod ql_setting_tests;

#[cfg(test)]
#[path = "service/ql_probe_lifetime_tests.rs"]
mod ql_probe_lifetime_tests;

/// Test seams in the reasoning certificate's lifecycle: each runs a test's closure once, on the
/// thread that reaches it.
#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;
    use std::thread::LocalKey;

    pub(crate) type Hook = RefCell<Option<Box<dyn FnOnce()>>>;
    type QueryView = Box<dyn FnOnce(&nrese_engine::Snapshot) -> nrese_engine::Snapshot>;

    thread_local! {
        pub(crate) static PROGRAM_COMPILED: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
        /// The width of the query-stack pool an open built for its kept shapes and pinned
        /// queries, as the built pool reports it.
        pub(crate) static OPEN_POOL_WIDTH: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
        /// Supply a withheld view for a test after the committed base has been pinned.
        pub(crate) static QUERY_VIEW: RefCell<Option<QueryView>> = const { RefCell::new(None) };
        /// An open has converted the store and closed it, and is about to open it again.
        pub(crate) static BETWEEN_OPENS: Hook = const { RefCell::new(None) };
        /// An open has made the names of its ontology file's nodes and is about to read the file
        /// again.
        pub(crate) static BETWEEN_READINGS: Hook = const { RefCell::new(None) };
        /// A bulk load holds the writer slot and is about to read its files.
        pub(crate) static BEFORE_LOAD_READS: Hook = const { RefCell::new(None) };
        /// A bulk load has cleared the reasoning certificate and is about to publish.
        pub(crate) static AFTER_INVALIDATION: Hook = const { RefCell::new(None) };
        /// The next bulk load's publication is refused, as the engine refuses one: its prepared
        /// load is dropped, and the writer's place is free.
        pub(crate) static REFUSE_PUBLICATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// A bulk load's publication has answered, and the load is about to release its memory.
        pub(crate) static BEFORE_MEMORY_RELEASE: Hook = const { RefCell::new(None) };
        /// A bulk load's publication has answered, and the records of what it left out, waiting
        /// for its revision, are about to follow it.
        pub(crate) static BEFORE_QUARANTINE_COMMIT: Hook = const { RefCell::new(None) };
        /// A rematerialisation has dropped the old certificate and computed its inferences, and
        /// is about to publish them.
        pub(crate) static BEFORE_PUBLICATION: Hook = const { RefCell::new(None) };
        /// QL scratch was released and the writer is about to sample process memory again.
        pub(crate) static AFTER_QL_MEMORY_RELEASE: Hook = const { RefCell::new(None) };
        /// A rematerialisation has published its inferences and is about to certify them.
        pub(crate) static AFTER_PUBLICATION: Hook = const { RefCell::new(None) };
        /// A rematerialisation has let the writer slot go and is about to say what it found.
        pub(crate) static AFTER_REBUILD: Hook = const { RefCell::new(None) };
        /// A write has published and is about to return or refresh its shapes count.
        pub(crate) static AFTER_WRITE_PUBLICATION: Hook = const { RefCell::new(None) };
        /// A replica's log apply has passed a record's stop check and is about to publish it.
        pub(crate) static REPLICA_RECORD: Hook = const { RefCell::new(None) };
        /// A change of the QL rewriting setting has read the certificate and is about to
        /// install the rewriting it calls for.
        pub(crate) static AFTER_QL_READ: Hook = const { RefCell::new(None) };
        /// A pipeline write has passed its preflight certificate check and is about to take
        /// its transaction.
        pub(crate) static AFTER_PREFLIGHT: Hook = const { RefCell::new(None) };
        /// A version's whole ontology has been read, and nothing has been done with it.
        pub(crate) static AFTER_ONTOLOGY: Hook = const { RefCell::new(None) };
        /// A DL commit gate has proved consistency and is about to search for an ill-typed
        /// literal witness.
        pub(crate) static BEFORE_ILL_TYPED_SEARCH: Hook = const { RefCell::new(None) };
        /// A pipeline write's commit has failed, its writer slot released, and the write is
        /// about to return its error.
        pub(crate) static AFTER_FAILED_COMMIT: Hook = const { RefCell::new(None) };
        /// An entailment check has its answer, its snapshot let go, and is about to validate it.
        pub(crate) static AFTER_ENTAILMENT_READS: Hook = const { RefCell::new(None) };
        /// An entailment check has read its mode and is about to read the closure.
        pub(crate) static AFTER_MODE_READ: Hook = const { RefCell::new(None) };
        /// An entailment check has found the certificate current and is about to read the
        /// closure.
        pub(crate) static AFTER_CERTIFIED: Hook = const { RefCell::new(None) };
        /// An entailment check has read the closure for the positive statements and is about
        /// to refute the negative ones.
        pub(crate) static BETWEEN_ENTAILMENT_HALVES: Hook = const { RefCell::new(None) };
        /// An `owl2-dl` entailment check's engines have checked the premise, whose literals are
        /// about to be judged.
        pub(crate) static BEFORE_DL_JUDGED: Hook = const { RefCell::new(None) };
        /// An `owl2-dl` entailment check has checked the premise and is about to test the
        /// conclusion.
        pub(crate) static AFTER_DL_PREMISE: Hook = const { RefCell::new(None) };
        /// An `owl2-dl` entailment check's work has returned, its locals dropped, and its
        /// watcher is still to be stopped.
        pub(crate) static AFTER_DL_WORK: Hook = const { RefCell::new(None) };
        /// A cancellable check has ended, its watcher told to stop, and is about to join it.
        pub(crate) static BEFORE_WATCHER_JOIN: Hook = const { RefCell::new(None) };
        /// Invalidation is about to remove the marker. The old record is still published.
        pub(crate) static INSIDE_INVALIDATION: Hook = const { RefCell::new(None) };
        /// What a read reads is fixed and its status is still to come: an `owl2-dl` query has
        /// decided its answers, or another read has taken its snapshot.
        pub(crate) static AFTER_DECIDED: Hook = const { RefCell::new(None) };
        /// An `owl2-dl` query told `complete` is about to pose U1's element for every element.
        pub(crate) static BEFORE_STAND_IN: Hook = const { RefCell::new(None) };
        /// A clear of the inferred stack has invalidated the certificate and is about to
        /// publish the empty stack.
        pub(crate) static BEFORE_CLEAR_PUBLICATION: Hook = const { RefCell::new(None) };
        /// A reasoning commit in quarantine has published and is about to revalidate.
        pub(crate) static BEFORE_REVALIDATION: Hook = const { RefCell::new(None) };
        /// A registration has prepared a new rule generation and is about to publish it.
        pub(crate) static AFTER_RULES_REGISTERED: Hook = const { RefCell::new(None) };
        pub(crate) static AFTER_SHACL_PENDING: Hook = const { RefCell::new(None) };
    }

    pub(crate) fn run(hook: &'static LocalKey<Hook>) {
        if let Some(hook) = hook.with_borrow_mut(Option::take) {
            hook();
        }
    }
}

/// The reasoning certificate says what the inferred stack is exact for (`reasoning_state`,
/// `reasoning_is_current`, `consistency`). It must never claim a ruleset current for data that
/// ruleset's closure wasn't computed over: queries and the pipeline rely on it (the pipeline
/// then skips its rematerialisation, `MutationPipeline::apply`). Each witness races a bulk load
/// that adds `C subClassOf D` against an RDFS rematerialisation over `a a C`, at one point of
/// the race, and then asks: if RDFS is certified current, `a a D` must hold. Where the writer
/// slot is free at that point the other operation completes there; where it is held, it waits
/// for the slot (the test waits for it up to `WAIT`, then lets the first one go on), and every
/// order then reaches the same answer.
#[cfg(test)]
mod certificate_tests {
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use super::{StoreService, hooks};
    use crate::StoreConfig;

    const WAIT: std::time::Duration = std::time::Duration::from_secs(2);
    const A_C: &str = "<http://example.com/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
                       <http://example.com/C> .\n";
    const C_D: &str = "<http://example.com/C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
                       <http://example.com/D> .\n";

    // An ungated write publishes its statements with the existing hold and no rules verdict.
    #[test]
    fn ungated_publication_preserves_quarantine() {
        use super::certificate_lifecycle_tests::certificate_record_tests::quarantined;
        use crate::{ConsistencyStatus, SparqlQueryRequest};

        const EX: &str = "PREFIX ex: <http://example.org/>";
        let (store, _) = quarantined(StoreConfig::in_memory());
        let before = store.current_revision();
        store
            .update_str_ungated(&format!("{EX} INSERT DATA {{ ex:s ex:p ex:o }}"))
            .expect("setup: ungated update committed");
        assert!(
            store.current_revision() > before,
            "setup: new revision published"
        );
        assert!(store.is_quarantined(), "readiness after ungated write");
        assert_eq!(store.consistency(), ConsistencyStatus::Unknown);
        let ask = SparqlQueryRequest::all(format!("{EX} ASK {{ ex:s ex:p ex:o }}"));
        let result = store.execute_query(&ask).expect("query answered");
        let json: serde_json::Value = serde_json::from_slice(&result.payload).expect("ASK result");
        assert_eq!(json["boolean"], true);
    }

    fn rdfs() -> nrese_reasoner::RuleProgram {
        nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Rdfs)
            .materialised_program()
            .expect("RDFS reasons")
    }

    fn load(store: &StoreService, file: &std::path::Path) {
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![file.to_path_buf()],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
    }

    /// Makes `hook` run `other` on a thread of its own, waiting for it up to `WAIT`; the
    /// returned slot holds that thread, to be joined once the operation that reached the hook
    /// is done.
    fn interleave(
        hook: &'static std::thread::LocalKey<hooks::Hook>,
        other: impl FnOnce() + Send + 'static,
    ) -> Arc<Mutex<Option<JoinHandle<()>>>> {
        let joined = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&joined);
        hook.set(Some(Box::new(move || {
            let (done, finished) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                other();
                let _ = done.send(());
            });
            let _ = finished.recv_timeout(WAIT);
            *slot.lock().unwrap() = Some(thread);
        })));
        joined
    }

    fn join(joined: &Mutex<Option<JoinHandle<()>>>) {
        let thread = joined.lock().unwrap().take().expect("the hook ran");
        thread.join().expect("the interleaved operation succeeds");
    }

    /// What is wrong with the certificate: RDFS claimed current without `a a D`.
    fn stale(store: &StoreService, when: &str, wrong: &mut Vec<String>) {
        let answer = store
            .execute_query_str("ASK { <http://example.com/a> a <http://example.com/D> }")
            .unwrap();
        let derived = String::from_utf8_lossy(&answer.payload).contains("true");
        let current = store.reasoning_is_current(rdfs());
        eprintln!("{when}: RDFS certified current {current}, a a D {derived}");
        if current && !derived {
            wrong.push(format!(
                "{when}: RDFS certified current over data it wasn't computed for"
            ));
        }
    }

    fn files(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let (a, b) = (dir.join("a.nt"), dir.join("b.nt"));
        std::fs::write(&a, A_C).unwrap();
        std::fs::write(&b, C_D).unwrap();
        (a, b)
    }

    /// C1: a rematerialisation between a bulk load's clearing of the certificate and its
    /// publication.
    /// Before the fix the load cleared the certificate before it took the writer slot: the
    /// rematerialisation then certified RDFS, and the load committed `C subClassOf D` under it.
    #[test]
    fn a_bulk_load_raced_by_a_rematerialisation_leaves_no_stale_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = files(dir.path());
        let store_dir = dir.path().join("store");
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        load(&store, &a);
        let racer = store.clone();
        let joined = interleave(&hooks::AFTER_INVALIDATION, move || {
            racer.rematerialise(rdfs()).unwrap();
        });
        load(&store, &b);
        join(&joined);
        let mut wrong = Vec::new();
        stale(&store, "in process", &mut wrong);
        drop(store);
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        stale(&store, "after a reopen", &mut wrong);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A bulk load clears the certificate before it publishes, never after, and a load whose
    /// clearing fails (the marker can't be removed) changes nothing: it publishes nothing, and
    /// the certificate stays whole, the QL rewriting it switches on included, so every answer
    /// stays, in the process and after a reopen. Published first, the load's data would be
    /// served and on disk under the old marker; the rewriting dropped first, the existential's
    /// answer would go while the marker still certifies the data.
    #[test]
    fn a_load_that_cannot_clear_the_certificate_publishes_nothing() {
        const EX: &str = "http://example.com/";
        let dir = tempfile::tempdir().unwrap();
        // `:a :p ?o` holds only through the rewriting of the existential, which the
        // certificate switches on.
        let ontology = dir.path().join("ontology.ttl");
        std::fs::write(
            &ontology,
            format!(
                "@prefix : <{EX}> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\n\
                 @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n\
                 :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
                 owl:someValuesFrom owl:Thing ] .\n:a a :A .\n"
            ),
        )
        .unwrap();
        let more = dir.path().join("more.nt");
        std::fs::write(&more, format!("<{EX}b> <{EX}q> <{EX}c> .\n")).unwrap();
        let store_dir = dir.path().join("store");
        let config = || StoreConfig {
            ql_rewriting: crate::QlRewritingMode::On,
            ..StoreConfig::on_disk(&store_dir).with_ql_consistency(crate::QlConsistency::On)
        };
        let marker = || std::fs::read(store_dir.join(super::REASONING_MARKER)).ok();
        let ask = |store: &StoreService, query: &str| {
            let answer = store.execute_query_str(query).unwrap();
            String::from_utf8_lossy(&answer.payload).contains("true")
        };
        let store = StoreService::new(config()).unwrap();
        load(&store, &ontology);
        store
            .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
            .unwrap();
        let existential = format!("ASK {{ <{EX}a> <{EX}p> ?o }}");
        assert!(ask(&store, &existential), "the rewriting answers it");
        let recorded = |store: &StoreService| store.reasoning_state().map(|s| s.to_text());
        let state = recorded(&store);
        let saved = marker();
        let consistency = store.consistency();
        assert!(state.is_some() && saved.is_some(), "setup: certified");
        assert_eq!(consistency, crate::ConsistencyStatus::Consistent);
        crate::metadata::tests::FAIL_REMOVE.set(true);
        let failed = store.bulk_load(&crate::BulkLoadRequest {
            files: vec![more],
            replace: false,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: None,
        });
        crate::metadata::tests::FAIL_REMOVE.set(false);
        let mut wrong = Vec::new();
        if failed.is_ok() {
            wrong.push("the load succeeded without clearing the certificate".to_owned());
        }
        let mut unchanged = |store: &StoreService, when: &str| {
            let seen = [
                (ask(store, &existential), "the existential's answer"),
                (
                    !ask(store, &format!("ASK {{ <{EX}b> <{EX}q> <{EX}c> }}")),
                    "nothing published",
                ),
                (
                    recorded(store) == state
                        && store.consistency() == consistency
                        && marker() == saved,
                    "the certificate and its marker",
                ),
            ];
            for (held, what) in seen {
                if !held {
                    wrong.push(format!("{when}: {what} changed"));
                }
            }
        };
        unchanged(&store, "in process");
        drop(store);
        let store = StoreService::new(config()).unwrap();
        unchanged(&store, "after a reopen");
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The QL schema is part of the certificate: a bulk load between a QL
    /// setting's read of the certificate and its installing the rewriting. The rewriting
    /// relies on the `owl2-rl` closure; once the load leaves no certificate, none may be
    /// installed. Before the fix the setter read the certificate without the writer slot,
    /// the load cleared it and committed, and the setter installed the rewriting after.
    #[test]
    fn a_ql_setting_raced_by_a_bulk_load_installs_no_rewriting_without_a_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = files(dir.path());
        let store = StoreService::new(StoreConfig::on_disk(dir.path().join("store"))).unwrap();
        load(&store, &a);
        let rl = nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl)
            .materialised_program()
            .expect("OWL 2 RL reasons");
        store.rematerialise(rl).unwrap();
        let racer = store.clone();
        let joined = interleave(&hooks::AFTER_QL_READ, move || load(&racer, &b));
        store.set_ql_rewriting(crate::QlRewritingMode::On);
        join(&joined);
        let current = store.engine().snapshot();
        let rewriting = super::Certificate::of(&current).is_some_and(|c| c.ql.is_some());
        let certified = store.reasoning_state().is_some();
        eprintln!("QL rewriting {rewriting}, certificate {certified}");
        assert!(
            !rewriting || certified,
            "QL rewriting installed over data no certificate covers"
        );
    }

    fn rl() -> nrese_reasoner::RuleProgram {
        nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl)
            .materialised_program()
            .expect("OWL 2 RL reasons")
    }

    fn holds(store: &StoreService, pattern: &str) -> bool {
        let answer = store
            .execute_query_str(&format!("ASK {{ {pattern} }}"))
            .unwrap();
        String::from_utf8_lossy(&answer.payload).contains("true")
    }

    /// A reasoning write leaves the closure of the data it commits over: a bulk
    /// load between a write's preflight check of the certificate and its transaction commits
    /// `C subClassOf D` and clears the certificate. The write (`a a C` again, which adds
    /// nothing) must not maintain from the stale closure: afterwards `a a D` holds. Before the
    /// fix the pipeline trusted its preflight check, committed over the load, and `a a D` was
    /// missing under its RDFS reasoning.
    #[test]
    fn a_reasoning_write_raced_by_a_bulk_load_commits_over_a_complete_closure() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = files(dir.path());
        let store = StoreService::new(StoreConfig::on_disk(dir.path().join("store"))).unwrap();
        load(&store, &a);
        let pipeline = crate::MutationPipeline::new(
            Arc::new(store.clone()),
            Arc::new(nrese_reasoner::ReasonerService::new(
                nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Rdfs),
            )),
        );
        let write = "INSERT DATA { <http://example.com/a> \
                     <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/C> }";
        pipeline.execute_update_str(write).unwrap();
        let racer = store.clone();
        let joined = interleave(&hooks::AFTER_PREFLIGHT, move || load(&racer, &b));
        pipeline.execute_update_str(write).unwrap();
        join(&joined);
        let derived = holds(&store, "<http://example.com/a> a <http://example.com/D>");
        eprintln!("after the write: a a D {derived}");
        assert!(
            derived,
            "the write committed over a closure the load made stale"
        );
    }

    /// An entailment answers from one certified closure (the read side): a bulk
    /// replace with the same statements (it clears the inferred stack and the certificate)
    /// between the check of the certificate and the read of the closure. The data entails
    /// `a a D` before and after; the answer must not be `NotEntailed` (refusing as not current
    /// is right). Before the fix the check passed and the read found the cleared stack.
    #[test]
    fn an_entailment_raced_by_a_bulk_replace_answers_from_a_certified_closure() {
        let dir = tempfile::tempdir().unwrap();
        let both = dir.path().join("both.nt");
        std::fs::write(&both, format!("{A_C}{C_D}")).unwrap();
        let store = StoreService::new(StoreConfig::on_disk(dir.path().join("store"))).unwrap();
        load(&store, &both);
        store.rematerialise(rdfs()).unwrap();
        let racer = store.clone();
        let joined = interleave(&hooks::AFTER_CERTIFIED, move || {
            racer
                .bulk_load(&crate::BulkLoadRequest {
                    files: vec![both],
                    replace: true,
                    graph: crate::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .unwrap();
        });
        let node =
            |name: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{name}"));
        let conclusion = [nrese_rdf::Triple::new(
            node("a"),
            nrese_rdf::NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            node("D"),
        )];
        let answer = store.entails(rdfs(), &conclusion);
        join(&joined);
        eprintln!("the answer: {answer:?}");
        assert!(
            !matches!(answer, Ok(crate::Entailment::NotEntailed)),
            "NotEntailed for a conclusion the data entails"
        );
    }

    /// An entailment that starts inside an invalidation answers from a certified closure:
    /// a bulk replace with the same statements has
    /// begun clearing the certificate, the old one still in place, when an entailment starts
    /// and finds it current; the replace then clears it, commits an empty inferred stack, and
    /// only then does the entailment read the closure. The data entails `a a D` before and
    /// after; the answer must not be `NotEntailed`. Before the fix the reader's epoch was taken
    /// after the invalidation's one increment, so it was the same after its reads, and the
    /// answer from the cleared stack stood.
    #[test]
    fn an_entailment_started_inside_an_invalidation_answers_from_a_certified_closure() {
        use std::sync::mpsc;
        let dir = tempfile::tempdir().unwrap();
        let both = dir.path().join("both.nt");
        std::fs::write(&both, format!("{A_C}{C_D}")).unwrap();
        let store = StoreService::new(StoreConfig::on_disk(dir.path().join("store"))).unwrap();
        load(&store, &both);
        store.rematerialise(rdfs()).unwrap();
        let (certified, has_certified) = mpsc::channel();
        let (go, gone) = mpsc::channel::<()>();
        let reader = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&reader);
        let racer = store.clone();
        hooks::INSIDE_INVALIDATION.set(Some(Box::new(move || {
            let thread = std::thread::spawn(move || {
                hooks::AFTER_CERTIFIED.set(Some(Box::new(move || {
                    let _ = certified.send(());
                    let _ = gone.recv_timeout(WAIT);
                })));
                let node = |name: &str| {
                    nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{name}"))
                };
                racer.entails(
                    rdfs(),
                    &[nrese_rdf::Triple::new(
                        node("a"),
                        nrese_rdf::NamedNode::new_unchecked(
                            "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
                        ),
                        node("D"),
                    )],
                )
            });
            let _ = has_certified.recv_timeout(WAIT);
            *slot.lock().unwrap() = Some(thread);
        })));
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![both],
                replace: true,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let _ = go.send(());
        let thread = reader
            .lock()
            .unwrap()
            .take()
            .expect("the invalidation ran its hook");
        let answer = thread.join().expect("the entailment returns");
        eprintln!("the answer: {answer:?}");
        assert!(
            !matches!(answer, Ok(crate::Entailment::NotEntailed)),
            "NotEntailed for a conclusion the data entails"
        );
    }

    /// An entailment started during invalidation still answers the published RDFS closure.
    #[test]
    fn an_entailment_takes_the_published_record_during_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let both = dir.path().join("both.nt");
        std::fs::write(&both, format!("{A_C}{C_D}")).unwrap();
        let store = StoreService::new(StoreConfig::on_disk(dir.path().join("store"))).unwrap();
        load(&store, &both);
        store.rematerialise(rdfs()).unwrap();
        let conclusion = [nrese_rdf::Triple::new(
            nrese_rdf::NamedNode::new_unchecked("http://example.com/a"),
            nrese_rdf::vocab::rdf::TYPE.into_owned(),
            nrese_rdf::NamedNode::new_unchecked("http://example.com/D"),
        )];
        let racer = store.clone();
        let during = conclusion.clone();
        hooks::INSIDE_INVALIDATION.set(Some(Box::new(move || {
            assert_eq!(
                racer.entails(rdfs(), &during).unwrap(),
                crate::Entailment::Entailed
            );
        })));
        store.invalidate_reasoning().unwrap();
        store.rematerialise(rdfs()).unwrap();
        assert_eq!(
            store.entails(rdfs(), &conclusion).unwrap(),
            crate::Entailment::Entailed
        );
    }

    /// A positive entailment reads its pinned closure across another rebuild at the same revision.
    #[test]
    fn an_entailment_keeps_its_closure_across_a_same_revision_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let both = dir.path().join("both.nt");
        std::fs::write(&both, format!("{A_C}{C_D}")).unwrap();
        let store = StoreService::new(StoreConfig::on_disk(dir.path().join("store"))).unwrap();
        load(&store, &both);
        store.rematerialise(rdfs()).unwrap();
        let racer = store.clone();
        hooks::AFTER_CERTIFIED.set(Some(Box::new(move || {
            racer.invalidate_reasoning().unwrap();
            racer.rematerialise(rdfs()).unwrap();
        })));
        let conclusion = [nrese_rdf::Triple::new(
            nrese_rdf::NamedNode::new_unchecked("http://example.com/a"),
            nrese_rdf::vocab::rdf::TYPE.into_owned(),
            nrese_rdf::NamedNode::new_unchecked("http://example.com/D"),
        )];
        assert_eq!(
            store.entails(rdfs(), &conclusion).unwrap(),
            crate::Entailment::Entailed
        );
        assert_eq!(
            store.entails(rdfs(), &conclusion).unwrap(),
            crate::Entailment::Entailed
        );
    }

    const INVERSE: &str = "<http://example.com/p> <http://www.w3.org/2002/07/owl#inverseOf> \
                           <http://example.com/q> .\n<http://example.com/a> <http://example.com/p> \
                           <http://example.com/b> .\n";
    const B_Q_A: &str = "<http://example.com/b> <http://example.com/q> <http://example.com/a>";

    /// An on-disk store in `dir` whose closure and certificate are OWL 2 RL's over `INVERSE`
    /// (`b q a` inferred).
    fn rl_certified(dir: &std::path::Path) -> std::path::PathBuf {
        let data = dir.join("inverse.nt");
        std::fs::write(&data, INVERSE).unwrap();
        let store_dir = dir.join("store");
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        load(&store, &data);
        store.rematerialise(rl()).unwrap();
        assert!(holds(&store, B_Q_A), "OWL 2 RL infers b q a");
        store_dir
    }

    /// What is wrong after a start: OWL 2 RL certified over a closure without `b q a`.
    fn rl_certified_wrongly(store_dir: &std::path::Path, row: &str, wrong: &mut Vec<String>) {
        let store = StoreService::new(StoreConfig::on_disk(store_dir)).unwrap();
        let current = store.reasoning_is_current(rl());
        let inferred = holds(&store, B_Q_A);
        eprintln!("row {row}: OWL 2 RL certified current {current}, b q a {inferred}");
        if current && !inferred {
            wrong.push(format!("{row}: OWL 2 RL certified over the RDFS closure"));
        }
    }

    const F3_CHILD: &str = "NRESE_Q06_F3_CHILD";

    /// A replacement closure never reopens under the certificate of the one it replaced:
    /// over an OWL 2 RL closure and certificate, an RDFS rematerialisation
    /// publishes and the process stops before its certificate (a child process of this test
    /// binary exits at the seam, unwinding nothing); in the other row the new certificate's
    /// write fails before its rename. After a start the store must not certify OWL 2 RL over
    /// the RDFS closure. Before the fix the old certificate stayed in place until the new one
    /// replaced it, and the start took it.
    #[test]
    fn a_replacement_closure_never_reopens_under_the_old_certificate() {
        if let Ok(store_dir) = std::env::var(F3_CHILD) {
            let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
            hooks::AFTER_PUBLICATION.set(Some(Box::new(|| {
                std::process::exit(86);
            })));
            let _ = store.rematerialise(rdfs());
            return;
        }
        let mut wrong = Vec::new();
        let dir = tempfile::tempdir().unwrap();
        let store_dir = rl_certified(dir.path());
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "service::certificate_tests::a_replacement_closure_never_reopens_under_the_old_certificate",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(F3_CHILD, &store_dir)
            .status()
            .unwrap();
        eprintln!("row stopped after publication: the child {status}");
        if status.code() != Some(86) {
            wrong.push(format!(
                "stopped after publication: the child didn't stop there: {status}"
            ));
        }
        rl_certified_wrongly(&store_dir, "stopped after publication", &mut wrong);
        let dir = tempfile::tempdir().unwrap();
        let store_dir = rl_certified(dir.path());
        {
            let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
            crate::metadata::tests::FAIL_NAMING_OF.set(Some(store_dir.clone()));
            let rematerialised = store.rematerialise(rdfs());
            crate::metadata::tests::FAIL_NAMING_OF.set(None);
            eprintln!(
                "row certificate write fails: {:?}",
                rematerialised.as_ref().err()
            );
        }
        rl_certified_wrongly(&store_dir, "certificate write fails", &mut wrong);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// C2: a bulk load between a rematerialisation's publication and its certificate. Before
    /// the fix the rematerialisation released the writer slot when it published: the load then
    /// committed `C subClassOf D`, and the certificate came after it.
    #[test]
    fn a_rematerialisation_raced_by_a_bulk_load_leaves_no_stale_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = files(dir.path());
        let store_dir = dir.path().join("store");
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        load(&store, &a);
        let racer = store.clone();
        let joined = interleave(&hooks::AFTER_PUBLICATION, move || load(&racer, &b));
        store.rematerialise(rdfs()).unwrap();
        join(&joined);
        let mut wrong = Vec::new();
        stale(&store, "in process", &mut wrong);
        drop(store);
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        stale(&store, "after a reopen", &mut wrong);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}

#[cfg(test)]
mod marker_tests {
    use super::StoreService;
    use crate::StoreConfig;
    // The reasoning marker is written as the store's metadata: its directory sync, after the
    // rename, fails through metadata's fault (`metadata::tests::FAIL_DIR_SYNC`).
    use crate::metadata::tests::FAIL_DIR_SYNC as FAIL_MARKER_SYNC;

    /// A recertification that changes the equality reading is an unchecked rebuild
    /// even when it installs at the same revision.
    #[test]
    fn shacl_receipt_changing_the_reading_marks_a_same_revision_install() {
        let store = StoreService::new(StoreConfig {
            shacl_gate: crate::ShaclGate::Report,
            ..StoreConfig::in_memory()
        })
        .unwrap();
        store
            .update_str_ungated(
                "INSERT DATA { <urn:a> <http://www.w3.org/2002/07/owl#sameAs> <urn:a> }",
            )
            .unwrap();
        let program =
            nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl)
                .materialised_program()
                .unwrap();
        store.rematerialise(&program).unwrap();
        store.use_reasoning_rules(Some(program));
        crate::shacl::gate_state_tests::assert_receipt(&store, "NotAWrite");
        let before = store.current_revision();
        let tx = store.engine().transaction_for_marker().unwrap();
        assert!(tx.base().equality_classes().is_none());
        store.recertify(
            &tx,
            store.supports.generation(),
            |state| state.compact_equality = true,
            None,
        );
        drop(tx);
        assert_eq!(store.current_revision(), before);
        assert!(store.engine().snapshot().equality_classes().is_some());
        crate::shacl::gate_state_tests::assert_receipt(&store, "Marked(Rebuild)");
    }

    /// The marker alone cannot rule out an equality. The registered RDFS program
    /// can, once the store checks that its fingerprint matches the closure.
    #[test]
    fn an_rdfs_marker_needs_its_own_program_to_clear_reopen_uncertainty() {
        use nrese_reasoner::{RuleProgram, rulesets::Ruleset};

        let dir = tempfile::tempdir().unwrap();
        let config = || StoreConfig::on_disk(dir.path());
        let program = RuleProgram::builtin(Ruleset::Rdfs);
        {
            let store = StoreService::new(config()).unwrap();
            store.rematerialise(&program).unwrap();
        }
        let store = StoreService::new(config()).unwrap();
        let literal = || super::Certificate::of(&store.engine().snapshot()).map(|c| c.literal);
        let unknown = literal();
        assert_eq!(store.consistency(), crate::ConsistencyStatus::Unknown);
        store.use_reasoning_rules(Some(program.clone().with_named_keys(true)));
        let mismatch = literal();
        store.use_reasoning_rules(Some(program));
        assert_eq!(literal(), Some(super::Literal::Clear));
        assert_eq!(store.consistency(), crate::ConsistencyStatus::Consistent);
        assert_eq!(unknown, Some(super::Literal::Unknown));
        assert_eq!(
            mismatch, None,
            "vouches rejects a certificate for a different fingerprint"
        );
        store.use_reasoning_rules(None);
        assert_eq!(literal(), None);
        assert_eq!(store.consistency(), crate::ConsistencyStatus::Unknown);
    }

    /// A reasoning marker whose publication failed after its rename is still cleared by the
    /// next clear of the inferences. A rematerialisation under RDFS
    /// of `a a C . C subClassOf D` publishes its inferences, renames its marker into place, and
    /// the marker's directory sync then fails: `Installed`. The inferences are
    /// cleared; the store must no longer claim them current, then or after a reopen, and a later
    /// RDFS rematerialisation derives `a a D`. Before the fix the marker stayed while the store
    /// took it for gone, so the clear left it: after it, the store claimed RDFS current with no
    /// inferences (a wrong `NotEntailed` for `a a D`).
    #[test]
    fn a_marker_whose_placement_failed_is_still_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data.nt");
        std::fs::write(
            &data,
            "<http://example.com/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.com/C> .\n<http://example.com/C> \
             <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.com/D> .\n",
        )
        .unwrap();
        let store_dir = dir.path().join("store");
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        // A bulk load invalidates the reasoning: the store takes no marker to be in place.
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![data],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        let program = nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Rdfs)
            .materialised_program()
            .expect("RDFS reasons");
        FAIL_MARKER_SYNC.set(true);
        let refused = store.rematerialise(&program);
        FAIL_MARKER_SYNC.set(false);
        assert!(
            matches!(refused, Err(crate::StoreError::Installed { .. })),
            "{refused:?}"
        );
        store.clear_inferred().unwrap();
        let mut wrong = Vec::new();
        if store.reasoning_state().is_some() {
            wrong.push("after the clear, the inferences are claimed current");
        }
        drop(store);
        let store = StoreService::new(StoreConfig::on_disk(&store_dir)).unwrap();
        if store.reasoning_state().is_some() {
            wrong.push("after a reopen, the inferences are claimed current");
        }
        store.rematerialise(&program).unwrap();
        let answer = store
            .execute_query_str("ASK { <http://example.com/a> a <http://example.com/D> }")
            .unwrap();
        if !String::from_utf8_lossy(&answer.payload).contains("true") {
            wrong.push("a later RDFS rematerialisation doesn't derive a a D");
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (docs/spec/reasoning-semantics.md, freshness): a reopened OWL 2 RL store knows from its
    /// marker that its rules derived no literal equality, once the rules that made the closure
    /// are registered, and under those alone. A literal read is complete after a rebuild and
    /// after a reopen. A marker that doesn't say so, as an earlier version wrote it, leaves it
    /// unknown: the read is sound-only.
    #[test]
    fn a_marker_says_that_no_literals_were_equated_under_its_own_rules() {
        use nrese_reasoner::rulesets::Ruleset;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data.nt");
        std::fs::write(
            &data,
            "<http://example.com/a> <http://example.com/p> \"Rex\" .\n",
        )
        .unwrap();
        let config = StoreConfig {
            ql_rewriting: crate::QlRewritingMode::On,
            ..StoreConfig::on_disk(dir.path().join("store"))
        };
        let store = StoreService::new(config.clone()).unwrap();
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![data],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .unwrap();
        store.rematerialise(Ruleset::Owl2Rl).unwrap();
        store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
        // The read's word and its reasons' texts ("none" without a status).
        let word = |store: &StoreService| {
            let read = "SELECT ?o { <http://example.com/a> <http://example.com/p> ?o }";
            let status = store.execute_query_str(read).unwrap().completeness;
            status.map_or(("none".to_owned(), Vec::new()), |s| {
                let reasons = s.reasons.iter().map(|r| r.text.clone()).collect();
                (s.as_str().to_owned(), reasons)
            })
        };
        let (rebuilt, reasons) = word(&store);
        assert_eq!(rebuilt, "complete", "the setup, rebuilt: {reasons:?}");
        drop(store);
        let literal = |store: &StoreService| {
            super::Certificate::of(&store.engine().snapshot()).map(|c| c.literal)
        };
        let rules = nrese_reasoner::RuleProgram::builtin(Ruleset::Owl2Rl);
        let store = StoreService::new(config.clone()).unwrap();
        assert_eq!(
            literal(&store),
            Some(super::Literal::Unknown),
            "no rules yet"
        );
        store.use_reasoning_rules(Some(rules.clone().with_named_keys(true)));
        assert_eq!(literal(&store), None, "other rules");
        store.use_reasoning_rules(Some(rules.clone()));
        let (kept, reasons) = word(&store);
        assert_eq!(kept, "complete", "after the reopen: {reasons:?}");
        assert_eq!(literal(&store), Some(super::Literal::Clear));
        drop(store);
        let marker = config.data_dir.join(super::REASONING_MARKER);
        let text = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(text.matches(" literals-clear\n").count(), 1, "{text}");
        std::fs::write(&marker, text.replace(" literals-clear", "")).unwrap();
        let store = StoreService::new(config).unwrap();
        store.use_reasoning_rules(Some(rules));
        // Certified, so `sound-only` (the closure alone), not `not-certified` or none.
        let (certified, reasons) = word(&store);
        assert_eq!(
            certified, "sound-only",
            "under the certificate made from the marker: {reasons:?}"
        );
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("opened without a rebuild")),
            "under the certificate made from the marker, the reason: {reasons:?}"
        );
    }
}

#[cfg(test)]
mod memory_stop_tests {
    use super::MemoryStop;
    use crate::StoreError;
    use nrese_exec::memory::{MemoryStopCause, MemoryWatch, Reading, Unread};
    use nrese_reasoner::delta::Interrupted;

    fn failed() -> Reading {
        Err(Unread::Failed)
    }

    /// DC-07: an operation whose store watch can't read the process's memory stops, and its
    /// error says the memory was unreadable, with the limit it couldn't enforce.
    #[test]
    fn a_store_watch_that_cant_read_stops_as_memory_unreadable() {
        let stop = MemoryStop(Some(MemoryWatch::with_reader(u64::MAX, failed)));
        assert!(stop.exceeded());
        assert!(matches!(
            stop.error(Interrupted::default()),
            Some(StoreError::MemoryUnreadable { limit: u64::MAX })
        ));
    }

    /// DC-07: an operation the process limit stopped is named by the cause
    /// it kept when it stopped, not by a later reading: unread, or past the limit; one its
    /// caller stopped is no memory error.
    #[test]
    fn a_process_limit_stop_is_named_by_the_operations_cause() {
        let unwatched = MemoryStop(None);
        let error = |memory| unwatched.error(Interrupted { memory });
        assert!(matches!(
            error(Some(MemoryStopCause::Unread)),
            Some(StoreError::MemoryUnreadable { .. })
        ));
        assert!(matches!(
            error(Some(MemoryStopCause::OverLimit)),
            Some(StoreError::ProcessMemoryLimit { .. })
        ));
        assert!(error(None).is_none());
    }

    /// D2, A-902: a process limit that couldn't be found (its memory unread at the limit's
    /// first need) leaves the operation no room and stops it as unread, never as "no
    /// limit"; none (0) watches nothing.
    #[test]
    fn a_limit_that_couldnt_be_found_stops_the_operation() {
        let stop = MemoryStop::of(Err(Unread::Failed));
        assert_eq!(stop.room(), Err(Unread::Failed));
        assert!(stop.exceeded());
        assert!(matches!(
            stop.error(Interrupted::default()),
            Some(StoreError::MemoryUnreadable { .. })
        ));
        let none = MemoryStop::of(Ok(0));
        assert!(!none.exceeded());
        assert_eq!(none.room(), Ok(u64::MAX));
    }
}

#[cfg(test)]
mod context_tests {
    use super::{context_outside_dl, dl_context};
    use crate::DlAnswers;
    use nrese_sparql::{Completeness, Regime};

    /// One status keys apart under `owl2-dl` and outside it, apart in each DL answers mode,
    /// apart from no status at all, and apart where the QL rewriting ran and where it didn't:
    /// a cached answer of one is never another's.
    #[test]
    fn the_cache_contexts_of_one_status_never_meet() {
        let status = Completeness::under(Regime::Owl2Dl);
        let contexts = [
            context_outside_dl(None, false),
            context_outside_dl(None, true),
            context_outside_dl(Some(&status), false),
            context_outside_dl(Some(&status), true),
            dl_context(DlAnswers::CertainWhereComplete, &status),
            dl_context(DlAnswers::Sound, &status),
            dl_context(DlAnswers::Exact, &status),
        ];
        for (i, a) in contexts.iter().enumerate() {
            for b in &contexts[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    /// Running with the result cache off skips building the cache context without changing
    /// either the reported claim or the bytes written; with the cache on, the context fits
    /// the trailing consistency tag without reallocating.
    #[test]
    fn skipping_cache_context_when_cache_is_off_preserves_claim_and_answers() {
        use super::{StoreConfig, StoreService};
        use crate::{BulkLoadRequest, CancellationToken, GraphTarget, SparqlQueryRequest};

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("data.nt");
        std::fs::write(
            &file,
            "<http://example.org/s> <http://example.org/p> <http://example.org/o> .\n",
        )
        .expect("write");
        let load = || BulkLoadRequest {
            files: vec![file.clone()],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: None,
        };
        let request = SparqlQueryRequest::all(
            "SELECT ?o WHERE { <http://example.org/s> <http://example.org/p> ?o }",
        );

        let uncached = StoreService::new(StoreConfig {
            query_cache_bytes: 0,
            ..StoreConfig::in_memory()
        })
        .expect("store");
        uncached.bulk_load(&load()).expect("load");
        let prepared_off = uncached.prepare_query(&request).expect("valid query");

        let cached = StoreService::new(StoreConfig {
            query_cache_bytes: 1024 * 1024,
            ..StoreConfig::in_memory()
        })
        .expect("store");
        cached.bulk_load(&load()).expect("load");
        let prepared_on = cached.prepare_query(&request).expect("valid query");

        let mut out_off = Vec::new();
        let mut claim_off = None;
        uncached
            .run_query_reporting(
                &prepared_off,
                &CancellationToken::new(),
                &mut out_off,
                |c, _| {
                    claim_off = c;
                    None
                },
            )
            .expect("run uncached");

        let mut out_on = Vec::new();
        let mut claim_on = None;
        cached
            .run_query_reporting(
                &prepared_on,
                &CancellationToken::new(),
                &mut out_on,
                |c, _| {
                    claim_on = c;
                    None
                },
            )
            .expect("run cached");

        let mut out_hit = Vec::new();
        let mut claim_hit = None;
        cached
            .run_query_reporting(
                &prepared_on,
                &CancellationToken::new(),
                &mut out_hit,
                |c, _| {
                    claim_hit = c;
                    None
                },
            )
            .expect("run cached hit");

        assert_eq!(out_off, out_on);
        assert_eq!(out_on, out_hit);
        assert_eq!(claim_off, claim_on);
        assert_eq!(claim_on, claim_hit);
        assert!(context_outside_dl(None, false).capacity() >= 3);
    }

    #[test]
    fn bare_query_claim_matches_full_assess_across_real_publications() {
        use super::StoreService;
        use crate::dl::query::Revision;
        use crate::{
            CancellationToken, QlRewritingMode, ReadModel, SparqlQueryRequest, StoreConfig,
            StoreError,
        };
        use nrese_engine::{EncodedTriple, InferredMask};
        use nrese_reasoner::rulesets::Ruleset;
        use nrese_sparql::{GraphAccess, GraphPatterns, QueryEvaluationError};
        use std::sync::Arc;

        let prefixes = "PREFIX : <http://example.org/> \
            PREFIX owl: <http://www.w3.org/2002/07/owl#> \
            PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";
        let seed_data = format!(
            "{prefixes} INSERT DATA {{ \
                :Dog rdfs:subClassOf :Animal . \
                :rex a :Dog . \
                GRAPH <urn:g1> {{ :cat a :Dog . :ann :worksFor :acme . }} \
                GRAPH <urn:g2> {{ :bird a :Dog . }} \
            }}"
        );
        let ql_data = format!(
            "{prefixes} INSERT DATA {{ \
                :Employee rdfs:subClassOf [ a owl:Restriction ; \
                    owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] . \
                :ann a :Employee . \
                GRAPH <urn:g1> {{ :bob a :Employee . }} \
            }}"
        );

        let budget = Arc::new(nrese_exec::Budget::unlimited());
        let envelope = nrese_exec::Envelope::unlimited();
        let cancel = CancellationToken::new();

        let make_bare = |populate: bool| {
            let store = StoreService::new(StoreConfig::in_memory()).expect("bare store");
            if populate {
                store.update_str_ungated(&seed_data).expect("seed");
            }
            store
        };

        // Real store across a full rules-change lifecycle: bare -> OWL 2 RL -> rules cleared.
        let rules_lifecycle = make_bare(true);

        // Real quarantined store (disjointness clash under OWL 2 RL).
        let (quarantined_store, _pipeline) =
            super::certificate_lifecycle_tests::certificate_record_tests::quarantined(
                StoreConfig::in_memory(),
            );
        assert!(quarantined_store.is_quarantined());

        // Real OWL 2 QL rewriting store producing real QlReport transitions.
        let ql_store = StoreService::new(StoreConfig {
            ql_rewriting: QlRewritingMode::On,
            ..StoreConfig::in_memory()
        })
        .expect("ql store");
        ql_store.update_str_ungated(&ql_data).expect("ql seed");
        ql_store
            .rematerialise(Ruleset::Owl2Rl)
            .expect("ql rematerialise");
        ql_store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
        let ql_snap = ql_store.engine.snapshot();
        let ql_opts = nrese_sparql::QueryOptions {
            ql: super::Certificate::for_rows(&ql_snap).and_then(|c| c.ql.clone()),
            ..Default::default()
        };
        let ql_rewrite_prepared = ql_store
            .prepare_query(&SparqlQueryRequest::all(format!(
                "{prefixes} SELECT ?x WHERE {{ ?x :worksFor ?y }}"
            )))
            .expect("ql rewrite query parses");
        let (ql_rewritten_query, ql_rewrite_report) =
            nrese_sparql::prepare_ql_query(&ql_snap, ql_rewrite_prepared.query(), &ql_opts)
                .expect("ql rewrite prepare");
        let ql_rewrite_report = ql_rewrite_report.expect("real QL report");
        assert!(
            matches!(ql_rewritten_query, std::borrow::Cow::Owned(_))
                && ql_rewrite_report.patterns > 0,
            "setup: QL query must trigger a real rewrite transition"
        );
        let ql_plain_prepared = ql_store
            .prepare_query(&SparqlQueryRequest::all(format!(
                "{prefixes} SELECT ?x WHERE {{ ?x a :Employee }}"
            )))
            .expect("ql plain query parses");
        let (_, ql_plain_report) =
            nrese_sparql::prepare_ql_query(&ql_snap, ql_plain_prepared.query(), &ql_opts)
                .expect("ql plain prepare");
        let ql_plain_report = ql_plain_report.expect("real QL plain report");
        assert_eq!(ql_plain_report.patterns, 0);

        // Real DL-mode store.
        let dl_store = make_bare(true);
        dl_store.use_dl(true, false);

        let bare_empty = make_bare(false);
        let bare_populated = make_bare(true);

        let accesses: Vec<(&str, Option<GraphAccess>)> = vec![
            ("unrestricted", None),
            (
                "g1-no-inf",
                Some(GraphAccess {
                    patterns: GraphPatterns {
                        graphs: vec!["urn:g1".to_owned()],
                        prefixes: Vec::new(),
                        default_graph: false,
                        excluded: Vec::new(),
                        excluded_prefixes: Vec::new(),
                    },
                    inferred: false,
                    inferred_by_support: false,
                    service: false,
                }),
            ),
            (
                "g1-with-inf",
                Some(GraphAccess {
                    patterns: GraphPatterns {
                        graphs: vec!["urn:g1".to_owned()],
                        prefixes: Vec::new(),
                        default_graph: true,
                        excluded: Vec::new(),
                        excluded_prefixes: Vec::new(),
                    },
                    inferred: true,
                    inferred_by_support: false,
                    service: false,
                }),
            ),
            (
                "g1-by-support",
                Some(GraphAccess {
                    patterns: GraphPatterns {
                        graphs: vec!["urn:g1".to_owned()],
                        prefixes: Vec::new(),
                        default_graph: false,
                        excluded: Vec::new(),
                        excluded_prefixes: Vec::new(),
                    },
                    inferred: true,
                    inferred_by_support: true,
                    service: false,
                }),
            ),
        ];

        let models: [Option<ReadModel>; 4] = [
            None,
            Some(ReadModel::Materialised),
            Some(ReadModel::Asserted),
            Some(ReadModel::Inferred),
        ];

        let queries: [(&str, &str, bool); 4] = [
            (
                "monotone",
                "SELECT ?x WHERE { ?x a <http://example.org/Animal> }",
                false,
            ),
            (
                "negated",
                "SELECT ?x WHERE { ?x a <http://example.org/Dog> FILTER NOT EXISTS { ?x a <http://example.org/Pet> } }",
                false,
            ),
            (
                "scoped-from-g1",
                "SELECT ?x FROM <urn:g1> WHERE { ?x a <http://example.org/Dog> }",
                true,
            ),
            (
                "ql-existential",
                "SELECT ?x WHERE { ?x <http://example.org/worksFor> ?y }",
                false,
            ),
        ];

        let mut total_checked = 0usize;
        let mut fast_hits = 0usize;
        let mut fast_bypasses = 0usize;
        let mut scoped_refusals = 0usize;
        let mut not_rematerialised_refusals = 0usize;
        let mut support_restricted_views = 0usize;

        let mut check_publication =
            |pub_name: &str,
             store: &StoreService,
             base: &nrese_engine::Snapshot,
             bare_committed: bool,
             ql_reports: &[Option<&nrese_sparql::ql::QlReport>]| {
                // Build real derived/withheld/masked/addition/pending snapshots for this publication.
                let withheld = base
                    .with_inferred_only(&[], false, &budget)
                    .expect("withheld view");
                let restricted_vouched = base
                    .with_inferred_only(&[], true, &budget)
                    .expect("restricted vouched view");
                let mask = InferredMask::hiding(base, &[], &budget).expect("mask");
                let masked_withheld = base
                    .with_inferred_mask(&mask, false, &budget)
                    .expect("masked view")
                    .expect("matching layout");
                let (pending, added) = {
                    let mut tx = store.engine.transaction();
                    let s_node =
                        nrese_rdf::NamedNodeRef::new_unchecked("http://example.org/added_s");
                    let p_node =
                        nrese_rdf::NamedNodeRef::new_unchecked("http://example.org/added_p");
                    let o_node =
                        nrese_rdf::NamedNodeRef::new_unchecked("http://example.org/added_o");
                    let s = tx.intern(s_node.into());
                    let p = tx.intern(p_node.into());
                    let o = tx.intern(o_node.into());
                    tx.insert(nrese_rdf::QuadRef::new(
                        s_node,
                        p_node,
                        o_node,
                        nrese_rdf::GraphNameRef::DefaultGraph,
                    ));
                    let extra = EncodedTriple {
                        subject: s,
                        predicate: p,
                        object: o,
                    }
                    .in_default_graph();
                    let pending = tx.pending_snapshot();
                    drop(tx);
                    (pending, base.with_inferred_added(&[extra]))
                };

                for (q_name, q_text, scoped) in queries {
                    let valid_models: &[Option<ReadModel>] = if scoped {
                        &[None, Some(ReadModel::Materialised)]
                    } else {
                        &models
                    };
                    for &model in valid_models {
                        for (acc_name, access) in &accesses {
                            let mut req = SparqlQueryRequest::all(q_text);
                            req.read_model = model;
                            req.scope = crate::ReadScope::of(access.clone().map(Arc::new));
                            req.inference_scope_dataset = scoped;
                            let prepared = store
                                .prepare_query(&req)
                                .expect("every matrix query parses");

                            // Real view through `StoreService::query_view` (support-restricted / scoped).
                            let real_view = match store
                                .query_view(base, &prepared, &envelope, &cancel)
                            {
                                Ok((v, _)) => {
                                    if !v.same_version(base) {
                                        support_restricted_views += 1;
                                    }
                                    Some(v)
                                }
                                Err(StoreError::SparqlEvaluation(
                                    QueryEvaluationError::ScopedInferenceUnavailable(_),
                                )) => {
                                    scoped_refusals += 1;
                                    None
                                }
                                Err(StoreError::NotRematerialised { .. }) => {
                                    not_rematerialised_refusals += 1;
                                    None
                                }
                                Err(other) => {
                                    panic!(
                                        "{pub_name}/{q_name}/{model:?}/{acc_name}: unexpected query_view error: {other:?}"
                                    );
                                }
                            };

                            let mut revisions: Vec<(&str, Revision<'_>, bool)> = vec![
                                ("committed", Revision::Committed(base), bare_committed),
                                (
                                    "withheld",
                                    Revision::View {
                                        base,
                                        snapshot: &withheld,
                                        facts: None,
                                        memory: None,
                                    },
                                    false,
                                ),
                                (
                                    "restricted-vouched",
                                    Revision::View {
                                        base,
                                        snapshot: &restricted_vouched,
                                        facts: None,
                                        memory: None,
                                    },
                                    bare_committed,
                                ),
                                (
                                    "masked-withheld",
                                    Revision::View {
                                        base,
                                        snapshot: &masked_withheld,
                                        facts: None,
                                        memory: None,
                                    },
                                    false,
                                ),
                                (
                                    "addition",
                                    Revision::View {
                                        base,
                                        snapshot: &added,
                                        facts: None,
                                        memory: None,
                                    },
                                    false,
                                ),
                                (
                                    "pending-no-del",
                                    Revision::Pending {
                                        base,
                                        snapshot: &pending,
                                        deletes: false,
                                        cancel: &cancel,
                                        facts: None,
                                        memory: None,
                                    },
                                    false,
                                ),
                                (
                                    "pending-del",
                                    Revision::Pending {
                                        base,
                                        snapshot: &pending,
                                        deletes: true,
                                        cancel: &cancel,
                                        facts: None,
                                        memory: None,
                                    },
                                    false,
                                ),
                            ];
                            if let Some(ref view) = real_view {
                                revisions.push((
                                    "query-view",
                                    Revision::View {
                                        base,
                                        snapshot: view,
                                        facts: None,
                                        memory: None,
                                    },
                                    bare_committed && view.same_version(base),
                                ));
                            }

                            for (rev_name, rev, expect_fast_when_no_ql) in revisions {
                                for &ql in ql_reports {
                                    let label = format!(
                                        "{pub_name}/{q_name}/{model:?}/{acc_name}/{rev_name}/ql={}",
                                        ql.is_some()
                                    );

                                    // Cache ON: compare Claim, into_report(), and cache context bytes.
                                    let mut ctx_fast = Vec::new();
                                    let mut ctx_full = Vec::new();
                                    let claim_fast = store.status_outside_dl(
                                        &prepared,
                                        ql,
                                        rev,
                                        Some(&mut ctx_fast),
                                    );
                                    let claim_full = store.status_outside_dl_full(
                                        &prepared,
                                        ql,
                                        rev,
                                        Some(&mut ctx_full),
                                    );
                                    assert_eq!(claim_fast, claim_full, "claim mismatch: {label}");
                                    assert_eq!(
                                        claim_fast.clone().into_report(),
                                        claim_full.clone().into_report(),
                                        "report mismatch: {label}"
                                    );
                                    assert_eq!(
                                        ctx_fast, ctx_full,
                                        "cache context mismatch: {label}"
                                    );

                                    // Cache OFF: compare Claim and into_report().
                                    let off_fast =
                                        store.status_outside_dl(&prepared, ql, rev, None);
                                    let off_full =
                                        store.status_outside_dl_full(&prepared, ql, rev, None);
                                    assert_eq!(
                                        off_fast, off_full,
                                        "cache-off claim mismatch: {label}"
                                    );
                                    assert_eq!(
                                        off_fast.into_report(),
                                        off_full.into_report(),
                                        "cache-off report mismatch: {label}"
                                    );

                                    // Verify fast path actually fires on bare publications and bypasses otherwise.
                                    let mut probe_ctx = None;
                                    let hit = ql.is_none()
                                        && store.bare_query_claim(rev, &mut probe_ctx).is_some();
                                    let expect_hit = ql.is_none() && expect_fast_when_no_ql;
                                    assert_eq!(
                                        hit, expect_hit,
                                        "fast-path dispatch mismatch: {label}"
                                    );
                                    if hit {
                                        fast_hits += 1;
                                    } else {
                                        fast_bypasses += 1;
                                    }
                                    total_checked += 1;
                                }
                            }
                        }
                    }
                }
            };

        check_publication(
            "bare-empty",
            &bare_empty,
            &bare_empty.engine.snapshot(),
            true,
            &[None],
        );
        check_publication(
            "bare-populated",
            &bare_populated,
            &bare_populated.engine.snapshot(),
            true,
            &[None],
        );

        // Live rules-change transitions on one store: bare -> active OWL 2 RL -> rules cleared.
        check_publication(
            "rules-before",
            &rules_lifecycle,
            &rules_lifecycle.engine.snapshot(),
            true,
            &[None],
        );
        rules_lifecycle.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
        rules_lifecycle
            .rematerialise(Ruleset::Owl2Rl)
            .expect("rematerialise RL");
        check_publication(
            "rules-active",
            &rules_lifecycle,
            &rules_lifecycle.engine.snapshot(),
            false,
            &[None],
        );
        rules_lifecycle.use_reasoning_rules(None);
        check_publication(
            "rules-cleared",
            &rules_lifecycle,
            &rules_lifecycle.engine.snapshot(),
            false,
            &[None],
        );

        check_publication(
            "quarantined",
            &quarantined_store,
            &quarantined_store.engine.snapshot(),
            false,
            &[None],
        );
        check_publication(
            "ql-rewriting",
            &ql_store,
            &ql_store.engine.snapshot(),
            false,
            &[None, Some(&ql_plain_report), Some(&ql_rewrite_report)],
        );
        check_publication(
            "dl-mode",
            &dl_store,
            &dl_store.engine.snapshot(),
            true,
            &[None],
        );

        assert!(
            total_checked > 1500,
            "expected >1500 generated cases, got {total_checked}"
        );
        assert!(
            fast_hits > 100,
            "expected bare fast-path hits, got {fast_hits}"
        );
        assert!(
            fast_bypasses > 1000,
            "expected bare fast-path bypasses, got {fast_bypasses}"
        );
        assert!(
            support_restricted_views > 0,
            "expected real support-restricted views from query_view"
        );
        assert!(
            scoped_refusals > 0 || not_rematerialised_refusals > 0,
            "expected scoped/unrematerialised refusals after clearing rules"
        );
    }
}

#[cfg(test)]
#[path = "certificate_lifecycle_tests.rs"]
mod certificate_lifecycle_tests;

#[cfg(test)]
#[path = "retired_rules_tests.rs"]
mod retired_rules_tests;

#[cfg(test)]
#[path = "stored_rules_tests.rs"]
mod stored_rules_tests;

#[cfg(test)]
#[path = "open_stack_tests.rs"]
mod open_stack_tests;

#[cfg(test)]
#[path = "read_basis_tests.rs"]
mod read_basis_tests;

#[cfg(test)]
#[path = "run_envelope_tests.rs"]
mod run_envelope_tests;

#[cfg(test)]
#[path = "record_stop_tests.rs"]
mod record_stop_tests;

#[cfg(test)]
#[path = "replica_apply_tests.rs"]
mod replica_apply_tests;

/// A rematerialisation under `reasoner.equality = "compact"` is read as it will be certified
/// from the moment its stack is published: a reader between the publication and the
/// certificate (`hooks::AFTER_PUBLICATION`) answers as a reader after both, its rows and their
/// count. Over an `owl:sameAs`, from a closure that closes no equality (RDFS: every copy
/// stored, nothing expanded) to one kept over representatives (RDFS-Plus), and back.
#[cfg(test)]
mod equality_publication_tests {
    use std::sync::{Arc, Mutex};

    use super::{StoreService, hooks};
    use crate::StoreConfig;
    use nrese_reasoner::ReasoningMode;

    const DATA: &str = "<http://example.com/a> <http://www.w3.org/2002/07/owl#sameAs> \
                        <http://example.com/b> .\n\
                        <http://example.com/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
                        <http://example.com/Dog> .\n\
                        <http://example.com/Dog> <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
                        <http://example.com/Animal> .\n";
    const READS: [&str; 2] = [
        "SELECT ?x WHERE { ?x a <http://example.com/Animal> } ORDER BY ?x",
        "SELECT (COUNT(*) AS ?n) WHERE { ?x a <http://example.com/Animal> }",
    ];

    fn answers(store: &StoreService) -> Vec<String> {
        READS
            .iter()
            .map(|read| {
                let result = store.execute_query_str(read).expect("query");
                String::from_utf8(result.payload).expect("utf-8")
            })
            .collect()
    }

    #[test]
    fn a_compact_stack_is_read_expanded_from_its_publication() {
        let program = |mode| {
            nrese_reasoner::ReasonerConfig::for_mode(mode)
                .materialised_program()
                .expect("it reasons")
        };
        let mut wrong = Vec::new();
        // The Animals `to` entails over DATA: `a, b` under RDFS-Plus, `a` alone under RDFS.
        for (from, to, entailed) in [
            (ReasoningMode::Rdfs, ReasoningMode::RdfsPlus, 2),
            (ReasoningMode::RdfsPlus, ReasoningMode::Rdfs, 1),
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let file = dir.path().join("data.nt");
            std::fs::write(&file, DATA).expect("data");
            let store = Arc::new(
                StoreService::new(StoreConfig {
                    equality_by_representatives: true,
                    equality_compact: true,
                    ..StoreConfig::on_disk(dir.path().join("store"))
                })
                .expect("store"),
            );
            store
                .bulk_load(&crate::BulkLoadRequest {
                    files: vec![file],
                    replace: false,
                    graph: crate::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .expect("load");
            store
                .rematerialise(program(from))
                .expect("the first closure");
            let between = Arc::new(Mutex::new(Vec::new()));
            let (reader, seen) = (Arc::clone(&store), Arc::clone(&between));
            hooks::AFTER_PUBLICATION.set(Some(Box::new(move || {
                *seen.lock().unwrap() = answers(&reader);
            })));
            store
                .rematerialise(program(to))
                .expect("the second closure");
            let (between, after) = (between.lock().unwrap().clone(), answers(&store));
            let case = format!("{from:?} to {to:?}");
            // Written in: a fresh store goes through the same `finish_held` and would be as wrong.
            if !after[1].contains(&format!("\"value\":\"{entailed}\"")) {
                println!(
                    "CASE {case}: WRONG count {} where {to:?} entails {entailed}",
                    after[1]
                );
                wrong.push(case);
            } else if between == after {
                println!("CASE {case}: right {after:?}");
            } else {
                println!("CASE {case}: WRONG between {between:?} | after {after:?}");
                wrong.push(case);
            }
        }
        assert!(wrong.is_empty(), "wrong: {wrong:?}");
    }

    /// A certified compact store reopened to store its closure expanded, then rematerialised
    /// under the same program, answers as that program entails: over DATA, RDFS-Plus makes
    /// `b` an Animal. The expanded closure reads as the compact stack did; it is stored
    /// otherwise, and its own rows go in.
    #[test]
    fn a_compact_store_rematerialised_expanded_answers_as_its_program_entails() {
        let program = || {
            nrese_reasoner::ReasonerConfig::for_mode(ReasoningMode::RdfsPlus)
                .materialised_program()
                .expect("it reasons")
        };
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("data.nt");
        std::fs::write(&file, DATA).expect("data");
        let config = |compact| StoreConfig {
            equality_by_representatives: true,
            equality_compact: compact,
            ..StoreConfig::on_disk(dir.path().join("store"))
        };
        let store = StoreService::new(config(true)).expect("store");
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![file],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .expect("load");
        store.rematerialise(program()).expect("the compact closure");
        assert!(store.reasoning_state().is_some(), "not certified");
        drop(store);
        let store = StoreService::new(config(false)).expect("the reopened store");
        store
            .rematerialise(program())
            .expect("the expanded closure");
        let animals = answers(&store);
        assert!(
            animals[0].contains("http://example.com/b"),
            "b is no Animal: {animals:?}"
        );
    }

    /// Before a rebuild publishes its compact stack, readers still see the old RDFS-Plus
    /// record and rows. The RDFS record and rows appear together afterward. Over
    /// `a sameAs b . b a Dog . Dog subClassOf Animal`, `a` loaded first so that it has the
    /// smaller id and represents the class: RDFS-Plus's stack keeps `a a Animal` over it and
    /// is read expanded (`a`, `b`); RDFS entails only `b a Animal`. `a` alone is neither.
    #[test]
    fn a_store_read_while_its_reasoning_changes_answers_as_one_program() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("data.nt");
        std::fs::write(
            &file,
            "<http://example.com/a> <http://www.w3.org/2002/07/owl#sameAs> \
             <http://example.com/b> .\n\
             <http://example.com/b> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.com/Dog> .\n\
             <http://example.com/Dog> <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
             <http://example.com/Animal> .\n",
        )
        .expect("data");
        let store = Arc::new(
            StoreService::new(StoreConfig {
                equality_by_representatives: true,
                equality_compact: true,
                ..StoreConfig::on_disk(dir.path().join("store"))
            })
            .expect("store"),
        );
        store
            .bulk_load(&crate::BulkLoadRequest {
                files: vec![file],
                replace: false,
                graph: crate::GraphTarget::DefaultGraph,
                invalid: None,
            })
            .expect("load");
        let program = |mode| {
            nrese_reasoner::ReasonerConfig::for_mode(mode)
                .materialised_program()
                .expect("it reasons")
        };
        store
            .rematerialise(program(ReasoningMode::RdfsPlus))
            .expect("RDFS-Plus");
        let before = answers(&store);
        let window = Arc::new(Mutex::new(None));
        let (reader, seen) = (Arc::clone(&store), Arc::clone(&window));
        hooks::BEFORE_PUBLICATION.set(Some(Box::new(move || {
            *seen.lock().unwrap() = Some((
                answers(&reader),
                reader.reasoning_state().map(|state| state.ruleset),
            ));
        })));
        store
            .rematerialise(program(ReasoningMode::Rdfs))
            .expect("RDFS");
        let after = answers(&store);
        let (between, ruleset) = window.lock().unwrap().take().expect("the hook ran");
        println!(
            "CASE RdfsPlus to Rdfs: before {before:?} | between {between:?} | after {after:?}"
        );
        assert_ne!(
            before, after,
            "the two programs answer alike: the case shows nothing"
        );
        assert_eq!(between, before, "rows before publication");
        assert_eq!(
            ruleset.as_deref(),
            Some("rdfs-plus"),
            "record before publication"
        );
        assert_eq!(
            store
                .reasoning_state()
                .map(|state| state.ruleset)
                .as_deref(),
            Some("rdfs"),
            "record after publication"
        );
    }
}
