//! Query execution: parse once ([`PreparedQuery`]), evaluate on a read view (L2), and
//! serialise the results into any writer as they are produced.
//!
//! Streaming: results are written row by row, so memory stays bounded by the evaluator's
//! own needs (sorting, grouping), not by the result size. A transport that forwards the
//! writer's output as it arrives streams end to end.
//!
//! Cancellation: the token is checked by the executor before every operator, in scans and
//! in its chunked join and grouping loops, and here on every result row.

use std::io::Write;
use std::sync::{Arc, OnceLock};

use nrese_engine::ReadModel;
use nrese_exec::Envelope;

use nrese_rdf::{GraphName, NamedNode, NamedOrBlankNode};
use nrese_rdf_io::RdfSerializer;
use nrese_sparql::{
    CachedOutput, CancellationToken, Explanation, PlannedQuery, QueryDatasetSpecification,
    QueryOptions, QueryResults, ReadView, ResultsFormat, WriteResultsError, evaluate_query,
    explain_query, plan_query, write_results,
};
use nrese_sparql_results::{QueryResultsFormat, QueryResultsSerializer};
use nrese_sparql_syntax::Query;
use nrese_sparql_syntax::algebra::QueryDataset;

use crate::error::{Output, StoreError, StoreResult};
use crate::query::{GraphResultFormat, QueryResultKind, SolutionsResultFormat, SparqlQueryRequest};

#[cfg(test)]
#[path = "query_executor_tests.rs"]
mod tests;

impl SolutionsResultFormat {
    fn results_format(self) -> QueryResultsFormat {
        match self {
            Self::Json => QueryResultsFormat::Json,
            Self::Xml => QueryResultsFormat::Xml,
            Self::Csv => QueryResultsFormat::Csv,
            Self::Tsv => QueryResultsFormat::Tsv,
        }
    }
}

/// What the store adds to every query it runs.
#[derive(Debug, Clone)]
pub(crate) struct StoreSettings {
    /// [`StoreConfig::union_default_graph`](crate::StoreConfig).
    pub union_default_graph: bool,
    /// [`StoreConfig::geosparql_stated_only`](crate::StoreConfig).
    pub geosparql_stated_only: bool,
    /// [`StoreConfig::pattern_limits`](crate::StoreConfig).
    pub pattern_limits: nrese_sparql::value::PatternLimits,
    /// Physical workers and capacity shared across the catalog's repositories.
    pub runtime: std::sync::Arc<crate::Runtime>,
    /// Who answers `SERVICE` calls, once the application installs a client
    /// ([`StoreService::set_service_client`](crate::StoreService::set_service_client)).
    pub services: std::sync::Arc<std::sync::OnceLock<nrese_sparql::Services>>,
    /// [`StoreConfig::equality_canonical_answers`](crate::StoreConfig).
    pub equality_canonical: bool,
    /// [`StoreConfig::equality_early_expansion`](crate::StoreConfig).
    pub equality_early_expansion: bool,
    /// The results of query parts, shared by every query on a committed snapshot
    /// ([`StoreConfig::query_cache_bytes`](crate::StoreConfig)).
    pub result_cache: Option<std::sync::Arc<nrese_sparql::ResultCache>>,
    /// [`StoreConfig::search_scope`](crate::StoreConfig), or the repository's: read once
    /// per query and update, so a change applies to the next one.
    pub search_scope: std::sync::Arc<std::sync::RwLock<nrese_sparql::SearchScope>>,
    /// [`StoreConfig::reader_corpus_bytes`](crate::StoreConfig), or the repository's.
    pub reader_corpus_bytes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl StoreSettings {
    /// A request's memory envelope: `limit` bytes (`None`: none of its own) within the
    /// catalog's budget. Everything the request holds draws from it: its evaluations and
    /// retained results, and its DL work (compilation scratch, the engines' capacity).
    pub(crate) fn envelope(&self, limit: Option<usize>) -> nrese_exec::Envelope {
        nrese_exec::Envelope::new(limit, self.runtime.query_memory())
    }

    /// The envelope of one run of a query, opened for it: its memory limit within this
    /// catalog's budget. Runs of one prepared query, at once or one after another, share
    /// neither a limit nor a refusal ([`crate::service::QueryRun`]); the first takes the
    /// envelope its parse is charged to, so that parse and run are within one limit.
    pub(crate) fn query_envelope(&self, prepared: &PreparedQuery) -> nrese_exec::Envelope {
        let parsed_in = prepared.take_envelope(&self.runtime);
        parsed_in.unwrap_or_else(|| self.envelope(prepared.memory_limit))
    }

    pub(crate) fn search_scope(&self) -> nrese_sparql::SearchScope {
        *self.search_scope.read().unwrap_or_else(|p| p.into_inner())
    }
}

/// A parsed query with its protocol dataset and output format. Preparing is cheap and
/// reports syntax errors before any result is produced, so a transport can still choose
/// the response status.
#[derive(Debug, Clone)]
pub struct PreparedQuery {
    /// Shared by its clones and runs, with its parse's charge.
    parsed: std::sync::Arc<Parsed>,
    /// The request's query text, as sent (the cache key: parsing names aggregate variables
    /// randomly, so the parsed form differs between parses of the same text).
    text: String,
    dataset: Option<QueryDatasetSpecification>,
    pub(crate) inference_scope: Option<std::sync::Arc<nrese_sparql::GraphAccess>>,
    read_model: ReadModel,
    memory_limit: Option<usize>,
    as_written: bool,
    solutions_format: SolutionsResultFormat,
    graph_format: GraphResultFormat,
    access: Option<std::sync::Arc<nrese_sparql::GraphAccess>>,
    /// Who sent it, for the list of running queries.
    origin: Option<String>,
    /// The name its result is pinned under in the result cache ([`Self::pin_as`]).
    pin: Option<nrese_sparql::PinRequest>,
    /// Whether the results may use RDF 1.2 (triple terms): then they announce
    /// `version=1.2` ([`Self::announce_rdf12`]).
    rdf12: bool,
    /// Whether what its reader reads holds a triple term ([`Self::announce_on`]): for a
    /// reader of every graph decided at preparation, for a reader of some graphs by the first
    /// run of the query or any of its clones, on that run's reader's view; later runs read
    /// that decision.
    holds_rdf12: std::sync::Arc<OnceLock<bool>>,
    /// Under `owl2-dl`: which answers this query asks for (`None`: `dl.answers`).
    dl_answers: Option<crate::DlAnswers>,
    /// Under `owl2-dl`: when the request's time is up (`None`: `dl.timeout` alone).
    deadline: Option<std::time::Instant>,
    /// Told when the query is handed to the executor ([`Self::on_evaluation`]).
    on_evaluation: Option<OnEvaluation>,
    /// What the status's composition reads of the query, found once ([`Self::reads`]).
    reads: crate::dl::query::Reads,
}

/// A parsed query, and what its parse holds charged to the request's envelope: released
/// when the last prepared query and run that share it drops.
#[derive(Debug)]
struct Parsed {
    query: Query,
    _charge: Option<nrese_exec::Reservation>,
    /// The envelope it is charged to and its runtime, until a run there takes it
    /// ([`PreparedQuery::take_envelope`]).
    memory: std::sync::Mutex<Option<(Arc<crate::Runtime>, Envelope)>>,
}

/// A request's parse, charged to its envelope: `nrese-rdf`'s charge over `nrese-exec`'s
/// budget, which `nrese-rdf` doesn't know. While it parses, its copies draw on a grant
/// ([`nrese_exec::Grant`], one worker): a copy within the grant's spare is one subtraction,
/// and the envelope's levels are charged only at a refill, at most once per grant cap of
/// bytes. The spare is the budget's declared resolution (`docs/architecture/contracts.md`,
/// Memory). Once the parse is done, [`Self::settle`] makes what the parse holds an exact
/// reservation and gives the spare and the envelope's credit back. Dropped, it releases
/// everything.
#[derive(Debug)]
pub(crate) struct ParseCharge {
    held: std::sync::Mutex<Held>,
    envelope: nrese_exec::Envelope,
}

/// What a [`ParseCharge`] holds: its parse's grant until it is settled, and then an exact
/// reservation of the same budget.
#[derive(Debug)]
struct Held {
    parsing: Option<nrese_exec::Grant>,
    settled: nrese_exec::Reservation,
}

impl ParseCharge {
    /// A charge on a part of `memory` of its own, released when it is dropped.
    pub(crate) fn on(memory: &nrese_exec::Envelope) -> std::sync::Arc<Self> {
        let part = std::sync::Arc::new(memory.part());
        let held = Held {
            parsing: Some(nrese_exec::Grant::with_workers(
                std::sync::Arc::clone(&part),
                1,
            )),
            settled: nrese_exec::Reservation::new(part),
        };
        std::sync::Arc::new(Self {
            held: std::sync::Mutex::new(held),
            envelope: memory.clone(),
        })
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The parse is done: what it holds becomes an exact reservation, and its spare and its
    /// envelope's credit go back to the server, which then holds no more for it than the
    /// parse's copies. A later charge is exact.
    pub(crate) fn settle(&self) {
        {
            let mut guard = self.held();
            let held = &mut *guard;
            if let Some(grant) = held.parsing.take() {
                held.settled.absorb(grant.into_reservation());
            }
        }
        self.envelope.return_credit();
    }

    /// [`Self::settle`]d, what it holds.
    pub(crate) fn into_reservation(self) -> nrese_exec::Reservation {
        self.settle();
        self.held
            .into_inner()
            .unwrap_or_else(|p| p.into_inner())
            .settled
    }
}

impl nrese_rdf::charge::Charge for ParseCharge {
    fn take(&self, bytes: usize) -> Result<(), nrese_rdf::charge::Refused> {
        let mut guard = self.held();
        let held = &mut *guard;
        let taken = match &mut held.parsing {
            Some(grant) => grant.take(bytes),
            None => held.settled.charge(bytes),
        };
        // The copy's own size, as an exact charge reports it: the grant's names what its
        // spare lacked.
        taken.map_err(|exceeded| {
            let exceeded = nrese_exec::BudgetExceeded {
                requested: bytes,
                ..exceeded
            };
            nrese_rdf::charge::Refused(std::sync::Arc::new(exceeded))
        })
    }

    fn release(&self, bytes: usize) {
        let mut guard = self.held();
        let held = &mut *guard;
        match &mut held.parsing {
            Some(grant) => grant.give_back(bytes),
            None => held.settled.release(bytes),
        }
    }
}

/// A parse's error: its charge's refusal is the request's memory refusal, never a syntax
/// error.
pub(crate) fn parse_error(error: nrese_sparql_syntax::SparqlSyntaxError) -> StoreError {
    let refused = error.memory_refusal();
    match refused.and_then(|r| r.0.downcast_ref::<nrese_exec::BudgetExceeded>()) {
        Some(exceeded) => (*exceeded).into(),
        None => error.into(),
    }
}

/// What [`PreparedQuery::on_evaluation`] calls.
#[derive(Clone)]
struct OnEvaluation(std::sync::Arc<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for OnEvaluation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnEvaluation")
    }
}

impl PreparedQuery {
    pub fn parse(request: &SparqlQueryRequest) -> StoreResult<Self> {
        #[allow(clippy::disallowed_methods)] // the caller's own text, as `parse`'s
        Self::parse_with(request, None)
    }

    /// [`Self::parse`], where a prefix the query uses without declaring it means what
    /// `namespaces` bind it to (GraphDB's and RDF4J's repository namespaces; the query's own
    /// declarations win). A query that parses without them doesn't depend on them.
    pub fn parse_with(
        request: &SparqlQueryRequest,
        namespaces: Option<&crate::NamespaceMap>,
    ) -> StoreResult<Self> {
        Self::parse_in(request, namespaces, None)
    }

    /// [`Self::parse_with`], what the parse holds charged to `memory`, the request's
    /// envelope, until the prepared query and its runs drop. A refusal is the request's
    /// memory refusal, at either parse, never a syntax error; a refusal of a `HAVING`'s
    /// aliases ([`nrese_sparql_syntax::SparqlSyntaxError::is_aliases_nested`]) is its own,
    /// at either parse, never the other parse's error.
    pub(crate) fn parse_in(
        request: &SparqlQueryRequest,
        namespaces: Option<&crate::NamespaceMap>,
        memory: Option<&nrese_exec::Envelope>,
    ) -> StoreResult<Self> {
        // Each attempt is charged on its own: a failed one's charge drops with what it held.
        let parse = |namespaces| {
            let charge = memory.map(ParseCharge::on);
            let query = match &charge {
                Some(charge) => {
                    let charge = std::sync::Arc::clone(charge);
                    nrese_sparql::compat::parse_query_charged(&request.query, namespaces, charge)
                }
                #[allow(clippy::disallowed_methods)] // a caller's own text: `Self::parse_with`
                None => nrese_sparql::compat::parse_query(&request.query, namespaces),
            };
            query.map(|query| (query, charge))
        };
        // Either attempt's refusal for its memory or for its HAVING's aliases is returned at
        // once.
        let refused = |error: &nrese_sparql_syntax::SparqlSyntaxError| {
            error.memory_refusal().is_some() || error.is_aliases_nested()
        };
        let parsed = match parse(None) {
            Ok(query) => query,
            Err(error) if refused(&error) => return Err(parse_error(error)),
            Err(error) => match namespaces.filter(|namespaces| !namespaces.is_empty()) {
                None => return Err(parse_error(error)),
                Some(namespaces) => match parse(Some(namespaces)) {
                    Ok(query) => query,
                    Err(again) if refused(&again) => return Err(parse_error(again)),
                    // A mistake of its own: the error without the namespaces.
                    Err(_) => return Err(parse_error(error)),
                },
            },
        };
        // Settled, and bound before the query it covers: on every return it drops after it.
        let charge = (parsed.1)
            .and_then(std::sync::Arc::into_inner)
            .map(ParseCharge::into_reservation);
        let mut query = parsed.0;
        let (dataset, model, inference_scope) = if request.inference_scope_dataset {
            let (dataset, scope) = scoped_dataset(request, &mut query)?;
            (Some(dataset), None, Some(std::sync::Arc::new(scope)))
        } else {
            let mut defaults = request.default_graphs.clone();
            let from_protocol = pseudo_graph_strings(&mut defaults);
            let own = query_dataset(&mut query);
            let from_query = own.as_mut().and_then(pseudo_graph_iris);
            // Pseudo-graphs alone select a model over the store's default dataset.
            if own.as_ref().is_some_and(|dataset| {
                dataset.default.is_empty() && dataset.named.as_ref().is_none_or(Vec::is_empty)
            }) {
                *own = None;
            }
            (
                protocol_dataset(&defaults, &request.named_graphs)?,
                from_protocol.or(from_query),
                None,
            )
        };
        let read_model = match request.scope.model() {
            // Without the inferred statements: what was asserted, whatever was asked.
            ReadModel::Asserted => ReadModel::Asserted,
            _ => request.read_model.or(model).unwrap_or_default(),
        };
        Ok(Self {
            parsed: std::sync::Arc::new(Parsed {
                query,
                _charge: charge,
                memory: std::sync::Mutex::default(),
            }),
            text: request.query.clone(),
            dataset,
            inference_scope,
            read_model,
            memory_limit: request.memory_limit,
            as_written: request.as_written,
            solutions_format: request.solutions_format,
            graph_format: request.graph_format,
            access: request.scope.access().cloned(),
            origin: None,
            pin: None,
            rdf12: false,
            holds_rdf12: Default::default(),
            dl_answers: request.dl_answers,
            deadline: request.deadline,
            on_evaluation: None,
            reads: crate::dl::query::Reads::new(request.scope.access().cloned(), read_model),
        })
    }

    /// Calls `entered` whenever the store hands this query to the executor, past the
    /// store's own last cancellation check: a cancellation after that is the executor's to
    /// observe. For tests that cancel a query in the executor's work (a cancellation
    /// timed by a sleep can land before it, in the store); unset, it costs one branch per
    /// run.
    #[doc(hidden)]
    pub fn on_evaluation(&mut self, entered: impl Fn() + Send + Sync + 'static) {
        self.on_evaluation = Some(OnEvaluation(std::sync::Arc::new(entered)));
    }

    /// Whether `query` itself makes or matches RDF 1.2 terms: a triple term or a literal with
    /// a base direction (in its pattern, template or `VALUES`), `TRIPLE(…)` or `STRLANGDIR(…)`.
    pub(crate) fn uses_rdf12(query: &Query) -> bool {
        use nrese_sparql_syntax::algebra::{Expression, Function, GraphPattern};
        use nrese_sparql_syntax::term::TermPattern;
        use nrese_sparql_syntax::visit::Node;
        let term = |t: &TermPattern| match t {
            TermPattern::Literal(l) => l.direction().is_some(),
            TermPattern::Triple(_) => true,
            TermPattern::NamedNode(_) | TermPattern::BlankNode(_) | TermPattern::Variable(_) => {
                false
            }
        };
        let triple =
            |t: &nrese_sparql_syntax::term::TriplePattern| term(&t.subject) || term(&t.object);
        let (pattern, template) = match query {
            Query::Select { pattern, .. }
            | Query::Ask { pattern, .. }
            | Query::Describe { pattern, .. } => (pattern, &[][..]),
            Query::Construct {
                pattern, template, ..
            } => (pattern, template.as_slice()),
        };
        template.iter().any(triple)
            || pattern.find(&mut |node| match node {
                Node::Pattern(GraphPattern::Bgp { patterns }) => patterns.iter().any(triple),
                Node::Pattern(GraphPattern::Path {
                    subject, object, ..
                }) => term(subject) || term(object),
                Node::Pattern(GraphPattern::Values { bindings, .. }) => {
                    (bindings.iter().flatten().flatten()).any(|v| term(&v.clone().into()))
                }
                Node::Expression(Expression::FunctionCall(
                    Function::Triple | Function::StrLangDir,
                    _,
                )) => true,
                Node::Expression(Expression::Literal(literal)) => literal.direction().is_some(),
                _ => false,
            })
    }

    /// Announces RDF 1.2 in the results: the media type's `version` parameter, the
    /// `version` member of JSON results, and `VERSION "1.2"` in Turtle, TriG, N-Triples and
    /// N-Quads (RDF 1.2 Concepts §2.1; SPARQL 1.2 Query Results JSON §3.1.3).
    pub fn announce_rdf12(&mut self) {
        self.rdf12 = true;
    }

    /// Decides the data's half of the announcement on `view`, the snapshot the run reads
    /// as its reader reads it: a triple term in a graph the reader reads. Only the first call
    /// decides (the preparation's for a reader of every graph, else the first run's of the
    /// query or any of its clones); later ones keep that decision. `own`: the graphs of a reader
    /// of some.
    pub(crate) fn announce_on(
        &self,
        view: &nrese_engine::Snapshot,
        own: Option<&crate::dl::query::Own<'_>>,
    ) {
        debug_assert_eq!(self.access.is_some(), own.is_some());
        let holds = || crate::dl::query::holds_triple_term(view, self.read_model, own);
        self.holds_rdf12.get_or_init(holds);
    }

    /// Whether the results announce RDF 1.2: the query uses it, or what its reader reads
    /// holds a triple term, as [`Self::announce_on`] decided it.
    fn announced(&self) -> bool {
        self.rdf12 || self.holds_rdf12.get() == Some(&true)
    }

    /// Pins the query's result in the result cache under `name` when it runs: kept while
    /// the store doesn't change, and pinned again when it runs after a change.
    pub fn pin_as(&mut self, name: impl Into<String>) {
        self.pin = Some(nrese_sparql::PinRequest {
            name: name.into(),
            query: self.text.clone(),
        });
    }

    /// The query's text, as sent.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Names who sent the query (shown in the list of running queries).
    pub fn set_origin(&mut self, origin: impl Into<String>) {
        self.origin = Some(origin.into());
    }

    /// The parsed query.
    pub(crate) fn query(&self) -> &Query {
        &self.parsed.query
    }

    /// Leaves `memory`, which the parse is charged to, for the first run on `runtime`.
    pub(crate) fn hand_over(&self, runtime: &Arc<crate::Runtime>, memory: Envelope) {
        let mut held = self.parsed.memory.lock().unwrap_or_else(|p| p.into_inner());
        *held = Some((Arc::clone(runtime), memory));
    }

    /// The envelope the parse is charged to, for the first run alone, on its runtime alone.
    pub(crate) fn take_envelope(&self, runtime: &Arc<crate::Runtime>) -> Option<Envelope> {
        let mut held = self.parsed.memory.lock().unwrap_or_else(|p| p.into_inner());
        let (of, memory) = held.take()?;
        Arc::ptr_eq(&of, runtime).then_some(memory)
    }

    /// The query with what the status's composition reads of it, which depends on the
    /// query alone: found on its first run and kept for every later one.
    pub(crate) fn reads(&self) -> (&Query, &crate::dl::query::Reads) {
        (&self.parsed.query, &self.reads)
    }

    /// Whether the query names its dataset (`FROM`, or the protocol's graphs).
    pub(crate) fn has_dataset(&self) -> bool {
        self.dataset.is_some() || self.parsed.query.dataset().is_some()
    }

    /// Whether the dataset this query reads by leaves out the store's default graph, where
    /// the inferred statements are kept: the evaluator's own rule, on the same protocol
    /// dataset and query dataset it resolves ([`nrese_sparql::dataset::omits_store_default_graph`];
    /// a dataset of scoped inference, `inference-scope=dataset`, has its own inferred layer).
    pub(crate) fn omits_default_graph(&self) -> bool {
        nrese_sparql::dataset::omits_store_default_graph(
            self.dataset.as_ref(),
            self.parsed.query.dataset(),
        )
    }

    /// The named graphs `GRAPH` may read where the dataset this query reads by lists them,
    /// as the evaluator resolves it ([`nrese_sparql::dataset::effective`]); `None`: every
    /// named graph of the store.
    pub(crate) fn named_graphs(&self) -> Option<Vec<nrese_rdf::NamedOrBlankNode>> {
        nrese_sparql::dataset::effective(self.dataset.as_ref(), self.parsed.query.dataset())?
            .available_named_graphs()
            .map(<[_]>::to_vec)
    }

    pub(crate) fn canonical_equality_in_scope(
        &self,
        snapshot: &nrese_engine::Snapshot,
        union_default_graph: bool,
    ) -> bool {
        nrese_sparql::dataset::canonical_equality_in_scope(
            snapshot,
            union_default_graph,
            self.dataset.as_ref(),
            self.parsed.query.dataset(),
        )
    }

    /// Explanation when the query's dataset omits the store's default graph from its default
    /// graph, tailored to the read model so compatibility `GRAPH` aliases and inferred-only
    /// reads are never misdescribed as asserted-only answers.
    pub(crate) fn dataset_omission_reason(&self) -> Option<&'static str> {
        if !self.omits_default_graph() {
            return None;
        }
        match self.read_model() {
            ReadModel::Asserted => None,
            ReadModel::Materialised => Some(
                "this read's dataset leaves out the store's default graph from its default \
                 graph, where inferred statements are stored; default-graph patterns see only \
                 the selected graphs' asserted statements",
            ),
            ReadModel::Inferred => Some(
                "this read's dataset leaves out the store's default graph from its default \
                 graph, where inferred statements are stored; default-graph patterns read no \
                 inferred statements",
            ),
        }
    }

    /// Explanation under `owl2-dl` when the query names an explicit dataset (`has_dataset`).
    pub(crate) fn dl_dataset_reason(&self) -> &'static str {
        self.dataset_omission_reason().unwrap_or(
            "the query names its dataset: answers are over those graphs, not checked against \
             the bounds",
        )
    }

    /// Under `owl2-dl`: which answers the query asks for (`None`: the store's setting).
    pub fn dl_answers(&self) -> Option<crate::DlAnswers> {
        self.dl_answers
    }

    /// Under `owl2-dl`: when the request's time is up (`None`: `dl.timeout` alone).
    pub(crate) fn deadline(&self) -> Option<std::time::Instant> {
        self.deadline
    }

    /// The graphs the query may read; `None`: every graph.
    pub fn access(&self) -> Option<&std::sync::Arc<nrese_sparql::GraphAccess>> {
        self.access.as_ref()
    }

    /// The memory limit its request asked for, if any.
    pub(crate) fn memory_limit(&self) -> Option<usize> {
        self.memory_limit
    }

    /// Who sent the query, if the caller said.
    pub fn origin(&self) -> Option<&str> {
        self.origin.as_deref()
    }

    /// Sets the output formats. A transport negotiates them once it knows the query form
    /// ([`Self::kind`]), which parsing tells.
    pub fn set_formats(&mut self, solutions: SolutionsResultFormat, graph: GraphResultFormat) {
        self.solutions_format = solutions;
        self.graph_format = graph;
    }

    /// Which statements the query reads.
    pub fn read_model(&self) -> ReadModel {
        self.read_model
    }

    pub fn kind(&self) -> QueryResultKind {
        match self.parsed.query {
            Query::Select { .. } => QueryResultKind::Solutions,
            Query::Ask { .. } => QueryResultKind::Boolean,
            Query::Construct { .. } | Query::Describe { .. } => QueryResultKind::Graph,
        }
    }

    /// The results' media type, its `version` parameter the announcement's. For a reader of
    /// every graph it is final from preparation on; for a reader of some graphs only from its
    /// run's report on (before that it says only whether the query itself uses RDF 1.2).
    pub fn media_type(&self) -> &'static str {
        match (self.kind(), self.announced()) {
            (QueryResultKind::Solutions | QueryResultKind::Boolean, false) => {
                self.solutions_format.media_type()
            }
            (QueryResultKind::Solutions | QueryResultKind::Boolean, true) => {
                self.solutions_format.media_type_rdf12()
            }
            (QueryResultKind::Graph, false) => self.graph_format.media_type(),
            (QueryResultKind::Graph, true) => self.graph_format.media_type_rdf12(),
        }
    }
}

/// GraphDB's pseudo-graphs: `FROM onto:explicit` reads asserted statements only,
/// `FROM onto:implicit` inferred ones, both together everything.
const EXPLICIT: &str = "http://www.ontotext.com/explicit";
const IMPLICIT: &str = "http://www.ontotext.com/implicit";

fn scoped_dataset(
    request: &SparqlQueryRequest,
    query: &mut Query,
) -> StoreResult<(QueryDatasetSpecification, nrese_sparql::GraphAccess)> {
    use nrese_sparql::QueryEvaluationError::Argument;
    let bad = |reason: &str| StoreError::from(Argument(reason.into()));
    if request.read_model.unwrap_or_default() != ReadModel::Materialised {
        return Err(bad("inference-scope=dataset conflicts with infer=false"));
    }
    // The dataset the evaluator would read by: the protocol's, else the query's own, which
    // then becomes this one.
    let protocol = protocol_dataset(&request.default_graphs, &request.named_graphs)?;
    let own = query_dataset(query);
    let mut dataset =
        nrese_sparql::dataset::effective(protocol.as_ref(), own.as_ref()).unwrap_or_default();
    if protocol.is_none() {
        *own = None;
    }
    let defaults = dataset.default_graph_graphs().unwrap_or_default();
    if dataset.available_named_graphs().is_some_and(|named| {
        named
            .iter()
            .any(|g| !defaults.iter().any(|d| d.as_ref() == g.as_ref().into()))
    }) {
        return Err(bad("every FROM NAMED graph must also be a FROM graph"));
    }
    let graphs: Vec<_> = defaults
        .iter()
        .filter_map(|graph| match graph {
            GraphName::NamedNode(iri) => Some(iri.as_str().to_owned()),
            _ => None,
        })
        .collect();
    if graphs.is_empty() {
        return Err(bad("inference-scope=dataset requires at least one graph"));
    }
    if graphs.iter().any(|iri| {
        matches!(iri.as_str(), EXPLICIT | IMPLICIT)
            || nrese_sparql::compat::names_default_graph(iri)
    }) {
        return Err(bad(
            "a pseudo-graph or default graph name cannot scope inference",
        ));
    }
    dataset.include_scoped_inference();
    let premises = crate::scopes::of_dataset(graphs, &request.scope);
    Ok((dataset, premises))
}

fn pseudo_graph_model(explicit: bool, implicit: bool) -> Option<ReadModel> {
    match (explicit, implicit) {
        (true, false) => Some(ReadModel::Asserted),
        (false, true) => Some(ReadModel::Inferred),
        (true, true) => Some(ReadModel::Materialised),
        (false, false) => None,
    }
}

/// Removes the pseudo-graphs from `FROM`; returns the read model they select.
fn pseudo_graph_iris(dataset: &mut QueryDataset) -> Option<ReadModel> {
    let before = dataset.default.clone();
    dataset
        .default
        .retain(|g| g.as_str() != EXPLICIT && g.as_str() != IMPLICIT);
    let has = |iri: &str| before.iter().any(|g| g.as_str() == iri);
    pseudo_graph_model(has(EXPLICIT), has(IMPLICIT))
}

/// Removes the pseudo-graphs from protocol `default-graph-uri` values.
fn pseudo_graph_strings(graphs: &mut Vec<String>) -> Option<ReadModel> {
    let has = |graphs: &[String], iri: &str| graphs.iter().any(|g| g == iri);
    let model = pseudo_graph_model(has(graphs, EXPLICIT), has(graphs, IMPLICIT));
    graphs.retain(|g| g != EXPLICIT && g != IMPLICIT);
    model
}

fn query_dataset(query: &mut Query) -> &mut Option<QueryDataset> {
    match query {
        Query::Select { dataset, .. }
        | Query::Construct { dataset, .. }
        | Query::Describe { dataset, .. }
        | Query::Ask { dataset, .. } => dataset,
    }
}

/// SPARQL 1.1 Protocol: if `default-graph-uri` or `named-graph-uri` is given, together
/// they replace the query's `FROM` / `FROM NAMED` clauses.
/// The dataset a request's protocol parameters describe (`default-graph-uri` and
/// `named-graph-uri` for queries, `using-graph-uri` and `using-named-graph-uri` for
/// updates); `None` if it gives none.
pub(crate) fn protocol_dataset(
    default_graphs: &[String],
    named_graphs: &[String],
) -> StoreResult<Option<QueryDatasetSpecification>> {
    if default_graphs.is_empty() && named_graphs.is_empty() {
        return Ok(None);
    }
    let iri = |value: &String| {
        NamedNode::new(value.as_str()).map_err(|_| StoreError::InvalidGraphIri(value.clone()))
    };
    let mut dataset = QueryDatasetSpecification::new();
    dataset.set_default_graph(
        default_graphs
            .iter()
            .map(|value| iri(value).map(GraphName::from))
            .collect::<StoreResult<_>>()?,
    );
    dataset.set_available_named_graphs(
        named_graphs
            .iter()
            .map(|value| iri(value).map(NamedOrBlankNode::from))
            .collect::<StoreResult<_>>()?,
    );
    Ok(Some(dataset))
}

/// Evaluates `prepared` on `view` and writes the serialised results to `out` as they are
/// produced. On error the output is incomplete and must be discarded by the caller.
/// `report` receives the retained QL report before any bytes, to certify
/// ([`crate::dl::query::certify_report`]; the report returned is as `report` left it), and
/// returns the cache context: what the store's answer depends on beyond the query's options
/// (the `owl2-dl` mode with its `dl-answers` option, the completeness status it reports): part
/// of the key of the answer's bytes in the result cache. A part's rows don't depend on it
/// (every path evaluates with the same options; the QL rewriting is in the algebra).
/// With it, `report` returns `tell`, handed next, before any bytes, the status header kept
/// with a cached answer (`None` where none is), which returns the header it made for an
/// answer written now: made shared and kept with the answer only where that is offered.
pub(crate) fn run_query<T: FnOnce(crate::service::StatusHeader) -> Option<String>>(
    view: &impl ReadView,
    prepared: &PreparedQuery,
    store: &StoreSettings,
    cancellation: &CancellationToken,
    memory: &nrese_exec::Envelope,
    out: impl Write,
    report: impl FnOnce(Option<&mut nrese_sparql::ql::QlReport>) -> (Vec<u8>, T),
) -> StoreResult<Option<nrese_sparql::ql::QlReport>> {
    let mut options = query_options(view, prepared, store, cancellation, memory);
    let (query, mut ql) = nrese_sparql::prepare_ql_query(view, &prepared.parsed.query, &options)?;
    let (context, tell) = report(ql.as_mut());
    cancellation.check()?;
    // A repeated query's answer as written before, in this format; else written, and its
    // bytes offered to the cache with the time writing them took (`nrese_sparql::cache`).
    let mut out = out;
    let slot = match nrese_sparql::cached_output(
        view,
        &prepared.parsed.query,
        &options,
        prepared.media_type(),
        &context,
    ) {
        CachedOutput::Hit(bytes, header) => {
            tell(header);
            cancellation.check()?;
            out.write_all(&bytes)?;
            cancellation.check()?;
            return Ok(ql);
        }
        CachedOutput::Miss(slot) => Some(slot),
        CachedOutput::Off => None,
    };
    let header = tell(None);
    // The key above uses the original query/options. Execution consumes their prepared
    // algebra and must not run the semantic QL stage a second time.
    options.ql = None;
    options.gathered = ql.as_ref().is_some_and(|report| report.gathered);
    let Some(slot) = slot else {
        drop(header);
        serialize(view, prepared, &query, &options, cancellation, out)?;
        return Ok(ql);
    };
    let mut tee = Tee {
        inner: out,
        copy: Some(Vec::new()),
        limit: slot
            .limit()
            .saturating_sub(header.as_ref().map_or(0, |h| h.len())),
    };
    // What the bytes save: this answer's evaluation, as far as the cache didn't answer
    // its parts, and its serialisation (written at the end, on every core, for JSON).
    let started = std::time::Instant::now();
    serialize(view, prepared, &query, &options, cancellation, &mut tee)?;
    if let Some(copy) = tee.copy {
        slot.offer(copy, header.map(Into::into), started.elapsed());
    }
    Ok(ql)
}

/// A writer that forwards to `inner` and keeps a copy of what it writes up to `limit`
/// bytes.
struct Tee<W> {
    inner: W,
    copy: Option<Vec<u8>>,
    limit: usize,
}

impl<W: Write> Write for Tee<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        if let Some(copy) = &mut self.copy {
            if copy.len() + written > self.limit {
                self.copy = None;
            } else {
                copy.extend_from_slice(&buf[..written]);
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Evaluates `prepared` on `view` with `options` and writes its serialised results to
/// `out` as they are produced.
fn serialize(
    view: &impl ReadView,
    prepared: &PreparedQuery,
    query: &Query,
    options: &QueryOptions,
    cancellation: &CancellationToken,
    out: impl Write,
) -> StoreResult<()> {
    if let Some(OnEvaluation(entered)) = &prepared.on_evaluation {
        entered();
    }
    let mut out = Output(out);
    let version = prepared.announced().then_some("1.2");
    let format = match prepared.solutions_format {
        SolutionsResultFormat::Json => Some(ResultsFormat::Json),
        SolutionsResultFormat::Tsv => Some(ResultsFormat::Tsv),
        SolutionsResultFormat::Csv => Some(ResultsFormat::Csv),
        SolutionsResultFormat::Xml => None,
    };
    if let Some(format) = format
        && matches!(query, Query::Select { .. } | Query::Ask { .. })
        && let Some(written) = write_results(view, query, options, format, version, &mut out)
    {
        return written.map_err(|error| match error {
            WriteResultsError::Evaluation(error) => StoreError::SparqlEvaluation(error),
            WriteResultsError::Io(error) => StoreError::of_writer(error),
        });
    }
    serialize_answers(
        prepared,
        evaluate_query(view, query, options)?,
        out,
        cancellation,
    )
}

fn serialize_answers(
    prepared: &PreparedQuery,
    answers: QueryResults<'_>,
    out: impl Write,
    cancellation: &CancellationToken,
) -> StoreResult<()> {
    cancellation.check()?;
    let version = prepared.announced().then_some("1.2");
    match answers {
        QueryResults::Boolean(value) => {
            results_serializer(prepared, version)
                .serialize_boolean_to_writer(out, value)
                .map_err(StoreError::of_writer)?;
        }
        QueryResults::Solutions(solutions) => {
            let mut writer = results_serializer(prepared, version)
                .serialize_solutions_to_writer(out, solutions.variables().to_vec())
                .map_err(StoreError::of_writer)?;
            for solution in solutions {
                cancellation.check()?;
                let written = writer.serialize(&solution?);
                written.map_err(StoreError::of_writer)?;
            }
            cancellation.check()?;
            writer.finish().map_err(StoreError::of_writer)?;
        }
        QueryResults::Graph(triples) => {
            let mut serializer = RdfSerializer::from_format(prepared.graph_format.rdf_format());
            if let Some(version) = version {
                serializer = serializer.with_version(version);
            }
            let mut writer = serializer.for_writer(out);
            for triple in triples {
                cancellation.check()?;
                let written = writer.serialize_triple(&triple?);
                written.map_err(StoreError::of_writer)?;
            }
            cancellation.check()?;
            writer.finish().map_err(StoreError::of_writer)?;
        }
    }
    Ok(cancellation.check()?)
}

pub(crate) use nrese_sparql::TypedResults as Answers;

#[cfg(test)]
thread_local! {
    pub(crate) static BOUND_EVALUATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Retains bound results in IDs, reserved from the request's envelope `memory`: a result
/// retained earlier leaves this evaluation what the envelope has left.
pub(crate) fn evaluate_bound(
    view: &impl ReadView,
    prepared: &PreparedQuery,
    store: &StoreSettings,
    cancellation: &CancellationToken,
    memory: &nrese_exec::Envelope,
) -> StoreResult<nrese_sparql::TypedResults> {
    #[cfg(test)]
    BOUND_EVALUATIONS.with(|n| n.set(n.get() + 1));
    let options = query_options(view, prepared, store, cancellation, memory);
    Ok(nrese_sparql::evaluate_query_typed(
        view,
        &prepared.parsed.query,
        &options,
    )?)
}

/// Writes retained bound answers through the ordinary result serializer.
pub(crate) fn write_answers(
    prepared: &PreparedQuery,
    answers: Answers,
    cancellation: &CancellationToken,
    out: impl Write,
) -> StoreResult<()> {
    serialize_answers(prepared, answers.into_results(), Output(out), cancellation)
}

/// The results serializer of `prepared`'s format, announcing `version`.
fn results_serializer(
    prepared: &PreparedQuery,
    version: Option<&'static str>,
) -> QueryResultsSerializer {
    let serializer =
        QueryResultsSerializer::from_format(prepared.solutions_format.results_format());
    match version {
        Some(version) => serializer.with_version(version),
        None => serializer,
    }
}

/// Runs `prepared` on `view` as [`run_query`] would, consuming the results instead of
/// serialising them, and reports how it ran (EXPLAIN ANALYZE); its QL report uncertified, as
/// [`run_query`] hands it on.
pub(crate) fn explain_prepared(
    view: &impl ReadView,
    prepared: &PreparedQuery,
    store: &StoreSettings,
    cancellation: &CancellationToken,
    memory: &nrese_exec::Envelope,
) -> StoreResult<Explanation> {
    let options = query_options(view, prepared, store, cancellation, memory);
    explain_query(view, &prepared.parsed.query, &options).map_err(StoreError::from)
}

/// The plan `prepared` would run as on `view`, with estimated rows, without running it
/// (EXPLAIN), drawing from the request's envelope `memory` as its run would; its QL report
/// uncertified, as [`run_query`] hands it on.
pub(crate) fn plan_prepared(
    view: &impl ReadView,
    prepared: &PreparedQuery,
    store: &StoreSettings,
    cancellation: &CancellationToken,
    memory: &nrese_exec::Envelope,
) -> StoreResult<PlannedQuery> {
    let options = query_options(view, prepared, store, cancellation, memory);
    plan_query(view, &prepared.parsed.query, &options).map_err(StoreError::from)
}

/// The options `prepared` runs with, for execution and explanation alike, drawing from
/// the request's envelope `memory` ([`StoreSettings::envelope`]). The QL rewriting and
/// whether the stack is closed under `owl:sameAs` are how `view`'s rows are produced: its
/// certificate's for rows ([`crate::service::Certificate::for_rows`]), kept by a view whose
/// claim is withheld; none without one, so a read never takes them from another version.
fn query_options(
    view: &impl ReadView,
    prepared: &PreparedQuery,
    store: &StoreSettings,
    cancellation: &CancellationToken,
    memory: &nrese_exec::Envelope,
) -> QueryOptions {
    let certificate = view
        .snapshot()
        .and_then(crate::service::Certificate::for_rows);
    QueryOptions {
        dataset: prepared.dataset.clone(),
        resources: nrese_sparql::Resources {
            cancellation: Some(cancellation.clone()),
            memory: memory.clone(),
            pattern_limits: store.pattern_limits,
            workers: Default::default(),
        },
        read_model: prepared.read_model,
        as_written: prepared.as_written,
        union_default_graph: store.union_default_graph,
        geosparql_stated_only: store.geosparql_stated_only,
        services: store.services.get().cloned(),
        equality_closed: certificate.is_some_and(|c| c.equality_closed),
        equality_canonical: store.equality_canonical,
        equality_early_expansion: store.equality_early_expansion,
        pre_bound: None,
        cross_chunk_rows: None,
        stream_rows: None,
        index_joins: None,
        access: prepared.access.clone(),
        result_cache: store.result_cache.clone(),
        pin: prepared.pin.clone(),
        ql: certificate.and_then(|c| c.ql.clone()),
        gathered: false,
        search_scope: store.search_scope(),
    }
}
