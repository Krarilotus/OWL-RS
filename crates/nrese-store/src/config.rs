use std::path::PathBuf;

use crate::error::{StoreError, StoreResult};
use nrese_reasoner::{ReasonerConfig, RuleProgram};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreMode {
    #[default]
    InMemory,
    OnDisk,
}

/// Typed store configuration. Parsing from env/files lives in `nrese-server/src/config/`.
/// Default data directory for an on-disk store (`store.data_dir`).
pub const DEFAULT_DATA_DIR: &str = "./data";
/// Support graph sets kept per inferred statement by default ([`StoreConfig::support_sets`]).
pub const DEFAULT_SUPPORT_SETS: usize = 16;
/// Minimum allowed support graph sets (`reasoner.support_sets`).
pub const MIN_SUPPORT_SETS: usize = 1;
pub const DEFAULT_QL_HUB_DEGREE: usize = 256;
/// Minimum allowed QL hub degree (`reasoner.ql_hub_degree`).
pub const MIN_QL_HUB_DEGREE: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreConfig {
    pub mode: StoreMode,
    pub data_dir: PathBuf,
    /// Ontology file loaded at startup. `None` means no preload; there are no implicit
    /// fallback locations.
    pub ontology_path: Option<PathBuf>,
    /// Bytes of query part results kept for repeated queries and shared sub-patterns on an
    /// unchanged store (`nrese_sparql::cache`); 0 disables the cache.
    pub query_cache_bytes: usize,
    /// SPARQL query files whose results are pinned in the result cache at startup, each
    /// under its file name without the extension.
    pub pinned_queries: Vec<PathBuf>,
    /// The graph that holds the repository's SHACL shapes.
    pub shapes_graph: String,
    /// The default graph of queries and update `WHERE` clauses that name no dataset is
    /// the merge of all graphs, not only the default graph.
    pub union_default_graph: bool,
    /// GeoSPARQL relations in triple patterns read only the statements that assert them,
    /// without the query-rewrite extension computing them from geometries.
    pub geosparql_stated_only: bool,
    /// What full-text relevance, IRI search and vector selection are computed over
    /// (`store.search_scope`, a repository's `search_scope`):
    /// [`global`](nrese_sparql::SearchScope::Global), the default, ranks over the
    /// dictionary's whole indexes and selects vectors through the shared graph (returned
    /// data respects graph access, scores and approximate selection may depend on data
    /// outside the reader's graphs); [`reader`](nrese_sparql::SearchScope::Reader) ranks
    /// and selects among what the reader's snapshot, read model and active graphs show
    /// alone, at the cost of a corpus per scope and an exact scan of the visible vectors.
    pub search_scope: nrese_sparql::SearchScope,
    /// Bytes the corpora a `reader` search scope keeps, and their lineage, may take within
    /// the memory the queries draw on (`store.reader_corpus_bytes`, a repository's
    /// `reader_corpus_bytes`; default [`nrese_engine::DEFAULT_READER_CORPUS_BYTES`], whose doc
    /// gives the measured reason). The least recently used go first; a corpus that doesn't
    /// fit serves its own search alone.
    pub reader_corpus_bytes: usize,
    /// How a `reader` search scope builds its corpora (`store.reader_walk_slice`; default
    /// [`nrese_engine::CorpusTuning::DEFAULT`]).
    pub reader_corpus_tuning: nrese_engine::CorpusTuning,
    /// Bytes of intermediate results all running queries may hold together; 0 is
    /// unlimited. A query that asks for more than is left fails with
    /// [`StoreError::is_server_memory_limit`](crate::StoreError::is_server_memory_limit).
    pub total_query_memory_bytes: usize,
    /// How large a regular expression in a query, an update or a shapes graph may be
    /// (`budgets.pattern_text`, `budgets.pattern_work`).
    pub pattern_limits: nrese_sparql::value::PatternLimits,
    /// The memory the process may hold before a long operation (a materialisation, the
    /// reasoning of a commit) stops with [`StoreError::ProcessMemoryLimit`]
    /// instead of taking the machine; 0 is no limit. By default three quarters of what the
    /// process may use ([`ProcessMemory::Default`]); a limit set by hand is never more than
    /// that capacity. The capacity is read once per process, at the limit's first need,
    /// never when a store opens ([`nrese_exec::memory::capacity`]); where it can't be read,
    /// a limit set by hand stands and what needed the default is refused; where this target
    /// can't read memory a limit is refused when the store opens
    /// ([`ProcessMemory::supported`]).
    /// It is also the limit of the process's budget ([`Runtime::memory`](crate::Runtime::memory)),
    /// which what queries and maintenance charge draws on, the queries' budget within it.
    /// This is the store's watch policy, not a write to the global process limit.
    /// The server installs its process-wide fallback separately at startup. Disabling
    /// this watch does not bypass a fallback explicitly installed by the process owner.
    pub process_memory_bytes: ProcessMemory,
    /// When transparent huge pages may back the process's memory (Linux;
    /// [`HugePages`](nrese_exec::memory::HugePages)): faster work over large heaps
    /// (materialisation, loads), more memory held while serving many small requests;
    /// `Bulk` has them only while a bulk load or a materialisation runs.
    pub huge_pages: nrese_exec::memory::HugePages,
    /// Whether a materialisation gives back between its rounds what the last one freed
    /// (`nrese_engine::memory::set_release_between_rounds`): a lower, steadier peak for
    /// more reasoning time.
    pub reasoning_release: bool,
    /// Which remote endpoints `SERVICE` may call.
    pub federation: FederationConfig,
    /// Reasoning leaves out memberships in unnamed union classes that nothing consumes
    /// (`reasoner.unnamed_classes = "skip"`; work package W7).
    pub hide_unnamed_classes: bool,
    /// OWL 2 QL answers through existentials by tree-witness rewriting
    /// (`reasoner.ql_rewriting`, docs/design/ql-rewriting.md §4); a repository's settings
    /// may choose another.
    pub ql_rewriting: QlRewritingMode,
    /// Full OWL 2 QL consistency assessment, selected when the store opens.
    pub ql_consistency: QlConsistency,
    /// Retain an OWL 2 QL source record above this incident-statement count.
    pub ql_hub_degree: usize,
    /// Full materialisations with equality rules compute the closure over representatives
    /// of the `owl:sameAs` classes and expand it (`reasoner.equality = "representatives"`,
    /// the default) instead of copying every fact to every identity while computing it
    /// (`"replicate"`). The same closure either way.
    pub equality_by_representatives: bool,
    /// With [`Self::equality_by_representatives`]: the inferred stack keeps the closure
    /// over representatives, and reads expand it to every identity
    /// (`reasoner.equality = "compact"`; W4 stage B): storage and commits shrink by the
    /// replication factor, reads of facts about identities pay the expansion.
    pub equality_compact: bool,
    /// With [`Self::equality_compact`]: queries answer with one identity per class, its
    /// representative (`reasoner.equality_answers = "canonical"`, stage C): for analytics,
    /// where the identities are one thing. Off (`"strict"`): every identity, as if replicated.
    pub equality_canonical_answers: bool,
    /// With [`Self::equality_compact`]: queries expand the classes at every read (stage
    /// B, `reasoner.equality_expansion = "early"`) instead of after the joins where the answer
    /// can't tell (stage C, `"late"`, the default). The same answers.
    pub equality_early_expansion: bool,
    /// Support graph sets kept per inferred statement for `inferred = "supported"` in the
    /// access policy (`reasoner.support_sets`, at least 1): the smallest first. A bound on
    /// memory and work, not on what readers see: a reader none of a statement's kept sets
    /// fits, where the cap left some out, is decided by the closure of its graphs.
    pub support_sets: usize,
    /// How deep triple terms may nest in what the store is asked to write
    /// (`rdf.max_triple_term_depth`): a write past it is refused, nothing of it applied. It
    /// may only lower the ceiling [`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`], the default, which
    /// every part of the store handles safely; lowering it makes no stored term unsafe.
    pub max_triple_term_depth: usize,
    /// On disk: check the whole checkpoint when opening (see
    /// `nrese_engine::DurabilityConfig::verify_on_open`). Off: the checkpoint is used in
    /// place and opening reads only its structure.
    pub verify_on_open: bool,
    /// On disk: serve the data from each checkpoint once written, freeing its copies in
    /// memory (see `nrese_engine::DurabilityConfig::map_checkpoints`).
    pub map_checkpoints: bool,
    /// On disk: a checkpoint is written in the background once the write-ahead log has
    /// grown by this many bytes since the last (see
    /// `nrese_engine::DurabilityConfig::checkpoint_after_wal_bytes`): what a restart
    /// replays, against the work of writing checkpoints.
    pub checkpoint_after_wal_bytes: u64,
    /// On disk: memory for a bulk load's quads, in bytes (`0`: no limit); past it they are
    /// sorted in chunks spilled to the data directory (see
    /// `nrese_engine::DurabilityConfig::bulk_load_memory`).
    pub bulk_load_memory_bytes: u64,
    /// What a merge of index runs may hold beside the run it builds, in bytes (`0`: no
    /// limit; `budgets.compaction_memory`, see
    /// `nrese_engine::EngineConfig::compaction_memory`).
    pub compaction_memory_bytes: u64,
    /// What a bulk load does with a statement it can't read (`store.invalid_statements`):
    /// quarantine it and load the rest, or stop ([`crate::quarantine`]). A load may ask
    /// for either ([`crate::BulkLoadRequest::invalid`]).
    pub invalid_statements: crate::quarantine::InvalidStatements,
    /// The most the contexts (prefixes, an `@context`) of one load's quarantined statements
    /// take together, in bytes (`store.quarantine_context_bytes`; `0`: none is kept): each has
    /// its own copy, so a file's errors would otherwise multiply its context without end. Past
    /// it a statement is kept without its context, and says so
    /// ([`crate::QuarantinedStatement::truncated`]).
    pub quarantine_context_bytes: u64,
    /// The longest text kept of one quarantined statement, and the longest RDF/XML or JSON-LD
    /// context, in bytes (`store.quarantine_text_bytes`). Of a longer text the start is kept, a
    /// longer context is left out; the record says so.
    pub quarantine_text_bytes: u64,
    /// On disk: the format the open writes the store in from then on. `Raised`, the default, makes
    /// the language strings without a language that an earlier version stored plain strings
    /// first, once in a store's life; earlier versions can't open it after that. The inferences
    /// are derived again after such an open, as after the ontology's preload, by
    /// [`crate::MutationPipeline::open`]: until then reads see the old ones, not certified. A command that only reads takes `AsFound`; a replica always has `Earlier`.
    pub format: nrese_engine::StoreFormat,
    /// The rules it has name such a string: `AsFound` then, whatever `format` says. The open
    /// can't know rules that are registered later, and they don't match what it converts: a program
    /// that embeds the store sets this first, from [`ReasonerConfig::names_untagged`].
    pub rules_name_untagged: bool,
    /// On disk: keep the WAL segments checkpoints cover in `wal-archive/` of the data
    /// directory (point-in-time restore; see `nrese_engine::DurabilityConfig::wal_archive`).
    pub wal_archive: bool,
    /// On disk: what opening does with damage in the newest WAL segment that a crash
    /// mid-append doesn't leave (`store.wal_damage`): refuse to open (the default), or open
    /// with the log up to it, the rest copied aside (see `nrese_engine::WalDamage`).
    pub wal_damage: nrese_engine::WalDamage,
    /// How index blocks are encoded when built (`store.index_encoding`): `Fast`, or
    /// `Compact` (palettes: a smaller store, scans up to a tenth slower). The process's, set
    /// once ([`crate::apply_process_settings`]); see
    /// `nrese_engine::IndexEncoding`.
    pub index_encoding: nrese_engine::IndexEncoding,
    /// How checkpoints store the dictionary's keys (`store.vocabulary`): `Plain`, or `Fsst`
    /// (compressed to about half; a key costs a decode when read).
    pub vocabulary: nrese_engine::VocabularyEncoding,
    /// How to handle a write whose consistency cannot be decided.
    pub gates_undecided: crate::UndecidedPolicy,
    /// SHACL as a commit gate (design `docs/design/shacl.md` §7): what a commit's changes
    /// may introduce against the shapes graph.
    pub shacl_gate: ShaclGate,
    /// How many results and how many validation failures a refusal lists. Ten fits
    /// form-sized writes and keeps large batch refusals short. None or zero removes
    /// the count limit. The write's memory budget still applies.
    pub shacl_reject_results: Option<usize>,
    /// The `owl2-dl` mode's settings (`dl.*`), used when the reasoner runs that mode.
    pub dl: crate::dl::DlConfig,
    /// Opened as a read replica (`replication.mode = "replica"`), set before the open: its
    /// reasoned reads carry no certificate, from the open on, whatever marker the data
    /// directory holds; its primary's records carry no certificate either (until v1.6).
    /// Its content comes only from its primary's log: a local write, bulk load,
    /// rematerialisation or clearing of the inferences is refused (`EngineError::ReplicaWrite`),
    /// a repository created, changed or removed too (`CatalogError::Conflict`), and its
    /// ontology file isn't loaded.
    pub replica: bool,
}

/// Whether an OWL 2 QL primary runs the consistency assessment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QlConsistency {
    /// Keep the closure's consistency rules and skip the full assessment.
    #[default]
    Off,
    /// Run the OWL 2 QL consistency assessment.
    On,
}

/// The assessment this store can run for the configured ruleset and role.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QlAssessmentMode {
    /// The setting is off or this ruleset does not use the assessment.
    Off,
    /// The setting is on and this OWL 2 QL primary runs the assessment.
    On,
    /// The setting is on and this store is a replica, so the assessment runs only on its primary.
    PrimaryOnly,
}

/// When queries get the OWL 2 QL answers through existentials (`reasoner.ql_rewriting`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QlRewritingMode {
    /// Under `owl2-ql`, the profile that names them; not under `owl2-rl`, whose users chose
    /// its standard semantics (and answer counts equal to other systems' `owl2-rl`).
    #[default]
    Auto,
    /// Under `owl2-ql` and `owl2-rl`.
    On,
    Off,
}

impl QlRewritingMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    /// The mode named `name` (`auto`, `on`, `off`).
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Auto, Self::On, Self::Off]
            .into_iter()
            .find(|mode| mode.name() == name)
    }

    /// Whether queries over a closure of `ruleset` are rewritten.
    pub fn applies_to(self, ruleset: &str) -> bool {
        match (self, ruleset) {
            (Self::Off, _) => false,
            (_, "owl2-ql") => true,
            (Self::On, "owl2-rl") => true,
            _ => false,
        }
    }
}

/// The SHACL commit gate's policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaclGate {
    /// Commits aren't validated (the default: validation is a request, as in GraphDB
    /// without a SHACL repository).
    #[default]
    Off,
    /// Commits are validated and what they introduce is logged; nothing is rejected.
    Report,
    /// A commit that introduces a result at or above this severity is rejected and
    /// changes nothing.
    Enforce(GateSeverity),
}

impl ShaclGate {
    /// The policy as `shacl.gate` names it: `off`, `report` or `enforce`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Report => "report",
            Self::Enforce(_) => "enforce",
        }
    }

    /// Under `enforce`, the least severity it rejects for.
    pub fn severity(self) -> Option<GateSeverity> {
        match self {
            Self::Enforce(severity) => Some(severity),
            Self::Off | Self::Report => None,
        }
    }
}

/// The least severity the enforcing gate rejects for. A shape's own severity IRI counts
/// as a violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum GateSeverity {
    Info,
    Warning,
    Violation,
}

impl GateSeverity {
    /// The severity as `shacl.gate_severity` names it: `info`, `warning` or `violation`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Violation => "violation",
        }
    }
}

/// SPARQL 1.1 Federated Query: the endpoints `SERVICE` may call, and how long and how much
/// it may read from them. Off (no endpoint allowed) by default: a query could otherwise
/// make the server fetch any URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FederationConfig {
    /// Endpoint IRIs, or prefixes of them, `SERVICE` may call; `*` allows any.
    pub allow: Vec<String>,
    /// Per request to an endpoint.
    pub timeout_ms: u64,
    /// Rows one request may return.
    pub max_rows: usize,
}

/// Default per-request timeout for federated `SERVICE` calls (`federation.timeout`).
pub const DEFAULT_FEDERATION_TIMEOUT_MS: u64 = 30_000;
/// Default row cap for one federated `SERVICE` call (`federation.max_rows`).
pub const DEFAULT_FEDERATION_MAX_ROWS: usize = 1_000_000;

impl Default for FederationConfig {
    fn default() -> Self {
        Self {
            allow: Vec::new(),
            timeout_ms: DEFAULT_FEDERATION_TIMEOUT_MS,
            max_rows: DEFAULT_FEDERATION_MAX_ROWS,
        }
    }
}

impl FederationConfig {
    pub fn enabled(&self) -> bool {
        !self.allow.is_empty()
    }

    /// Whether `endpoint` is allowed.
    pub fn allows(&self, endpoint: &str) -> bool {
        self.allow
            .iter()
            .any(|allowed| allowed == "*" || endpoint.starts_with(allowed.as_str()))
    }
}

/// When transparent huge pages may back the process's memory by default: always, as
/// before the setting (LUBM 100 takes 26 % longer to materialise without them; serving holds less
/// without them: docs/ops/server-setup.md, "Memory over time").
pub const DEFAULT_HUGE_PAGES: nrese_exec::memory::HugePages = nrese_exec::memory::HugePages::On;

/// Whether a materialisation releases between its rounds by default: no, reasoning speed
/// leads (LUBM 100 5.6 % slower with it, its peak 14 % lower: nrese_engine::memory).
pub const DEFAULT_REASONING_RELEASE: bool = false;

/// The write-ahead log's growth after which a checkpoint is written: 256 MiB.
pub const DEFAULT_CHECKPOINT_AFTER_WAL_BYTES: u64 = 256 << 20;

/// The contexts one load's quarantined statements keep together: 256 MiB.
pub const DEFAULT_QUARANTINE_CONTEXT_BYTES: u64 = 256 << 20;

/// The longest text kept of one quarantined statement: 1 MiB.
pub const DEFAULT_QUARANTINE_TEXT_BYTES: u64 = 1 << 20;

/// Default query result cache: 64 MiB.
pub const DEFAULT_QUERY_CACHE_BYTES: usize = 64 << 20;

/// The default shapes graph: the one RDF4J and GraphDB use, so their clients and
/// documentation apply unchanged.
pub const DEFAULT_SHAPES_GRAPH: &str = "http://rdf4j.org/schema/rdf4j#SHACLShapeGraph";

pub const DEFAULT_SHACL_REJECT_RESULTS: usize = 10;

impl Default for StoreConfig {
    fn default() -> Self {
        Self::in_memory()
    }
}

/// [`StoreConfig::process_memory_bytes`]: the default, or a number of bytes (0: no limit);
/// either found at its first need ([`Self::bytes_with`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessMemory {
    /// Three quarters of the memory the process may use (the container's limit, else the
    /// machine's: [`nrese_exec::memory::available_bytes`]).
    Default,
    /// This many bytes, never more than the memory the process may use; 0 is no limit.
    Bytes(u64),
}

impl ProcessMemory {
    /// The limit in bytes (0: none) now, read where not yet ([`nrese_exec::memory::capacity`]),
    /// refused where it can't be enforced: a limit where this target doesn't read memory
    /// ([`Self::supported`]), or where the memory the process may use can't be read. For a
    /// process's owner at its start (the server); a store asks at the limit's first need.
    pub fn resolve(self) -> StoreResult<u64> {
        self.resolve_with(
            nrese_exec::memory::READS_MEMORY,
            nrese_exec::memory::capacity,
        )
    }

    /// [`Self::resolve`] on a target that reads memory or not, `capacity` reading the memory
    /// the process may use: the resolution itself, for a caller that must show what it does
    /// where memory isn't read.
    pub fn resolve_with(
        self,
        reads_memory: bool,
        capacity: impl FnOnce() -> nrese_exec::memory::Reading,
    ) -> StoreResult<u64> {
        self.supported(reads_memory)?;
        self.bytes_with(capacity).map_err(|unread| {
            StoreError::Configuration(format!(
                "process_memory_bytes: its default, three quarters of the memory the \
                 process may use, needs that memory read ({unread}); set it by hand, in \
                 bytes, or 0 to run without a limit"
            ))
        })
    }

    /// Refuses, reading nothing, a limit this target can't enforce: any but none (0) where
    /// it doesn't read memory ([`nrese_exec::memory::READS_MEMORY`]).
    pub fn supported(self, reads_memory: bool) -> StoreResult<()> {
        if reads_memory || self == Self::Bytes(0) {
            return Ok(());
        }
        Err(StoreError::Configuration(
            "process_memory_bytes: this platform doesn't read the process's memory, so the \
             limit can't be enforced; set it to 0 to run without one"
                .to_owned(),
        ))
    }

    /// The limit in bytes (0: none, read nothing), of the memory `capacity` reads the
    /// process may use ([`nrese_exec::memory::limit_within`]): a limit set by hand stands
    /// where that can't be read; the default is then unread.
    pub fn bytes_with(
        self,
        capacity: impl FnOnce() -> nrese_exec::memory::Reading,
    ) -> nrese_exec::memory::Reading {
        let explicit = match self {
            Self::Bytes(0) => return Ok(0),
            Self::Bytes(bytes) => Some(bytes),
            Self::Default => None,
        };
        nrese_exec::memory::limit_within(explicit, capacity())
    }
}

impl StoreConfig {
    pub fn in_memory() -> Self {
        Self {
            mode: StoreMode::InMemory,
            data_dir: PathBuf::from(DEFAULT_DATA_DIR),
            ontology_path: None,
            query_cache_bytes: DEFAULT_QUERY_CACHE_BYTES,
            pinned_queries: Vec::new(),
            shapes_graph: DEFAULT_SHAPES_GRAPH.to_owned(),
            union_default_graph: false,
            geosparql_stated_only: false,
            search_scope: nrese_sparql::SearchScope::Global,
            reader_corpus_bytes: nrese_engine::DEFAULT_READER_CORPUS_BYTES,
            reader_corpus_tuning: nrese_engine::CorpusTuning::DEFAULT,
            total_query_memory_bytes: 0,
            pattern_limits: nrese_sparql::value::PatternLimits::DEFAULT,
            process_memory_bytes: ProcessMemory::Default,
            huge_pages: DEFAULT_HUGE_PAGES,
            reasoning_release: DEFAULT_REASONING_RELEASE,
            federation: FederationConfig::default(),
            hide_unnamed_classes: false,
            ql_rewriting: QlRewritingMode::Auto,
            ql_consistency: QlConsistency::Off,
            ql_hub_degree: DEFAULT_QL_HUB_DEGREE,
            equality_by_representatives: true,
            equality_compact: false,
            equality_canonical_answers: false,
            equality_early_expansion: false,
            support_sets: DEFAULT_SUPPORT_SETS,
            max_triple_term_depth: nrese_rdf::MAX_TRIPLE_TERM_DEPTH,
            verify_on_open: false,
            map_checkpoints: true,
            checkpoint_after_wal_bytes: DEFAULT_CHECKPOINT_AFTER_WAL_BYTES,
            bulk_load_memory_bytes: 0,
            compaction_memory_bytes: 0,
            invalid_statements: crate::quarantine::InvalidStatements::Quarantine,
            quarantine_context_bytes: DEFAULT_QUARANTINE_CONTEXT_BYTES,
            quarantine_text_bytes: DEFAULT_QUARANTINE_TEXT_BYTES,
            format: nrese_engine::StoreFormat::Raised,
            rules_name_untagged: false,
            wal_archive: false,
            wal_damage: nrese_engine::WalDamage::Refuse,
            index_encoding: nrese_engine::IndexEncoding::Fast,
            vocabulary: nrese_engine::VocabularyEncoding::Plain,
            gates_undecided: crate::UndecidedPolicy::Mark,
            shacl_gate: ShaclGate::Off,
            shacl_reject_results: Some(DEFAULT_SHACL_REJECT_RESULTS),
            dl: crate::dl::DlConfig::default(),
            replica: false,
        }
    }

    pub fn on_disk(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            mode: StoreMode::OnDisk,
            data_dir: data_dir.into(),
            ..Self::in_memory()
        }
    }

    /// [`Self::compaction_memory_bytes`] as the engine takes it: `None` for no limit.
    pub fn compaction_memory(&self) -> Option<u64> {
        (self.compaction_memory_bytes > 0).then_some(self.compaction_memory_bytes)
    }

    #[must_use]
    pub fn with_ontology(mut self, path: impl Into<PathBuf>) -> Self {
        self.ontology_path = Some(path.into());
        self
    }

    /// Selects the OWL 2 QL consistency setting before the store opens.
    pub fn with_ql_consistency(mut self, setting: QlConsistency) -> Self {
        self.ql_consistency = setting;
        self
    }

    /// Whether this ruleset uses the assessment here or needs a primary to run it.
    pub(crate) fn ql_assessment_mode(&self, ruleset: &str) -> QlAssessmentMode {
        if self.ql_consistency == QlConsistency::Off
            || crate::ql_consistency::QlAssessment::ruleset(ruleset).is_none()
        {
            QlAssessmentMode::Off
        } else if self.replica {
            QlAssessmentMode::PrimaryOnly
        } else {
            QlAssessmentMode::On
        }
    }

    /// The closure's denial rules stay on with the assessment on too: the closure reads an
    /// annotation property's domain, range and sub-properties, and the assessment, which
    /// doesn't, would let a declaration in a graph a writer can't read decide its write.
    pub(crate) fn program(&self, program: RuleProgram) -> RuleProgram {
        program.with_closure_denials(true)
    }

    /// The reasoning identity a primary writes to its marker with this configuration.
    pub fn reasoning_semantics(&self, reasoner: &ReasonerConfig) -> Option<String> {
        let program = self.program(reasoner.materialised_program()?);
        let fingerprint = crate::reasoning_state::fingerprint(
            &program,
            self.hide_unnamed_classes,
            self.equality_compact,
        );
        Some(program.describe_semantics(fingerprint))
    }

    pub fn validate(&self) -> StoreResult<()> {
        if self.equality_compact && !self.equality_by_representatives {
            return Err(crate::StoreError::Configuration(
                "compact equality storage computes over representatives; it needs \
                 equality_by_representatives"
                    .to_owned(),
            ));
        }
        if self.dl.max_candidates == Some(0) || self.dl.timeout.is_some_and(|t| t.is_zero()) {
            return Err(StoreError::Configuration(
                "dl.max_candidates and dl.timeout must be above 0; unset is unlimited".to_owned(),
            ));
        }
        if self.support_sets < MIN_SUPPORT_SETS {
            return Err(StoreError::Configuration(format!(
                "support_sets must be at least {MIN_SUPPORT_SETS}"
            )));
        }
        if self.ql_hub_degree < MIN_QL_HUB_DEGREE {
            return Err(StoreError::Configuration(format!(
                "ql_hub_degree must be at least {MIN_QL_HUB_DEGREE}"
            )));
        }
        if self.max_triple_term_depth > nrese_rdf::MAX_TRIPLE_TERM_DEPTH {
            return Err(StoreError::Configuration(format!(
                "max_triple_term_depth may only lower the ceiling of {}, not raise it to {}",
                nrese_rdf::MAX_TRIPLE_TERM_DEPTH,
                self.max_triple_term_depth
            )));
        }
        if matches!(self.mode, StoreMode::OnDisk) && self.data_dir.as_os_str().is_empty() {
            return Err(StoreError::Configuration(
                "data_dir must not be empty in on-disk mode".to_owned(),
            ));
        }
        if nrese_rdf::NamedNode::new(self.shapes_graph.as_str()).is_err() {
            return Err(StoreError::Configuration(format!(
                "shapes_graph must be an IRI, not '{}'",
                self.shapes_graph
            )));
        }
        if let Some(why) = crate::shacl::no_shapes_graph(&self.shapes_graph) {
            return Err(StoreError::Configuration(format!(
                "shacl.shapes_graph can't be {why}; set a named graph's IRI, or nothing for \
                 {DEFAULT_SHAPES_GRAPH}"
            )));
        }
        if matches!(self.ontology_path.as_ref(), Some(path) if path.as_os_str().is_empty()) {
            return Err(StoreError::Configuration(
                "ontology_path must not be empty if set".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ProcessMemory;
    use nrese_exec::memory::{Reading, Unread};

    const G: u64 = 1 << 30;

    fn unused() -> Reading {
        panic!("a limit set by hand reads nothing")
    }

    /// The message of a refusal: a configuration error that names the setting.
    fn refusal(resolved: crate::StoreResult<u64>) -> String {
        match resolved {
            Err(crate::StoreError::Configuration(message)) => {
                assert!(message.contains("process_memory_bytes"), "{message}");
                message
            }
            other => panic!("refused, not {other:?}"),
        }
    }

    /// DC-07: where memory isn't read, a limit (set by hand or the default) can't be enforced
    /// and is refused without reading, naming the setting and the way out; no limit (0)
    /// stays allowed and never reads.
    #[test]
    fn a_limit_is_refused_where_memory_isnt_read() {
        for limit in [ProcessMemory::Bytes(G), ProcessMemory::Default] {
            let message = refusal(limit.resolve_with(false, unused));
            assert!(message.contains('0'), "says 0 runs without one: {message}");
        }
        assert_eq!(
            ProcessMemory::Bytes(0).resolve_with(false, unused).ok(),
            Some(0)
        );
        assert_eq!(ProcessMemory::Bytes(0).bytes_with(unused), Ok(0));
    }

    /// DC-07, D2: the default is three quarters of what the process may use; a limit set by
    /// hand is never more than that memory. Where it can't be read the default is refused
    /// (never "no limit"), naming the setting to set by hand; a limit set by hand stands,
    /// the operator's fallback.
    #[test]
    fn a_limit_is_found_within_the_memory_the_process_may_use() {
        let capacity = || Ok(4 * G);
        let unread = || Err(Unread::Failed);
        let default = ProcessMemory::Default;
        assert_eq!(default.resolve_with(true, capacity).ok(), Some(3 * G));
        assert_eq!(ProcessMemory::Bytes(G).bytes_with(capacity), Ok(G));
        assert_eq!(ProcessMemory::Bytes(8 * G).bytes_with(capacity), Ok(4 * G));
        assert_eq!(default.bytes_with(unread), Err(Unread::Failed));
        refusal(default.resolve_with(true, unread));
        assert_eq!(ProcessMemory::Bytes(8 * G).bytes_with(unread), Ok(8 * G));
        assert_eq!(
            ProcessMemory::Bytes(8 * G).resolve_with(true, unread).ok(),
            Some(8 * G)
        );
    }
}
