//! SPARQL query execution over a [`ReadView`].

use std::borrow::Cow;

use nrese_sparql_syntax::Query;

use crate::results::{
    CancellationToken, QueryDatasetSpecification, QueryEvaluationError, QueryResults,
};
use crate::view::ReadView;

/// What an evaluation may use while it runs, for queries and update `WHERE` clauses.
#[derive(Clone, Default)]
pub struct Resources {
    /// Checked by the evaluator while it runs; the transport layer cancels it at the
    /// request deadline.
    pub cancellation: Option<CancellationToken>,
    /// The request's memory envelope (within the server's budget for all requests): each
    /// evaluation's intermediate and retained results draw from it, beside whatever else
    /// the request holds. Unlimited by default.
    pub memory: nrese_exec::Envelope,
    /// The width of result encoding's parallel work; the work stays on the caller. Other
    /// parallel kernels use the whole current pool: nested Rayon work doesn't inherit a
    /// narrower handle.
    pub workers: nrese_exec::workers::Workers,
    /// How large a regular expression may be.
    pub pattern_limits: crate::value::PatternLimits,
}

impl Resources {
    pub fn check(&self) -> Result<(), QueryEvaluationError> {
        self.cancellation
            .as_ref()
            .map_or(Ok(()), CancellationToken::check)
    }

    /// What long work polls ([`nrese_exec::Ticker`]): the cancellation's flag, no deadline of
    /// its own (the transport cancels the token at its deadline).
    pub fn stop(&self) -> nrese_exec::StopSource {
        nrese_exec::StopSource::new(
            self.cancellation.as_ref().map(CancellationToken::flag),
            None,
        )
    }
}

/// What full-text relevance, IRI search and vector selection are computed over
/// (`store.search_scope`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SearchScope {
    /// The dictionary's whole text and vector indexes: the fastest. Returned data respects
    /// graph access, but relevance and approximate selection may depend on data outside
    /// the reader's graphs.
    #[default]
    Global,
    /// The statements the reader's own scans show (snapshot, read model, active graphs as
    /// access restricts them): nothing outside them changes a score, a rank or which
    /// vectors are selected. Costs a corpus per scope (kept, and derived across commits)
    /// and an exact scan of the visible vectors.
    Reader,
}

impl SearchScope {
    /// The scope named `name` (`global`, `reader`), if it is one.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "global" => Some(Self::Global),
            "reader" => Some(Self::Reader),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Reader => "reader",
        }
    }
}

/// Per-request query options (the transport layer fills these from the protocol request).
#[derive(Clone, Default)]
pub struct QueryOptions {
    /// Protocol `default-graph-uri` / `named-graph-uri`. When set, it replaces the query's
    /// own `FROM` / `FROM NAMED` clauses, as the SPARQL 1.1 Protocol requires.
    pub dataset: Option<QueryDatasetSpecification>,
    pub resources: Resources,
    /// Which statements the query reads: asserted and inferred (the default), or one
    /// stack (GraphDB's `infer=false`, `FROM onto:explicit` / `onto:implicit`).
    pub read_model: nrese_engine::ReadModel,
    /// The default graph of a query without a dataset of its own is the merge of all
    /// graphs (as in GraphDB, RDF4J stores and Blazegraph), not only the default graph. A
    /// statement counts once, however many graphs hold it.
    pub union_default_graph: bool,
    /// Evaluate the operators where the query puts them: no filter pushdown, no set
    /// evaluation for DISTINCT and duplicate-insensitive aggregates, paths computed in
    /// full before they are joined. The results are the same; the differential tests
    /// compare the two, and it is an escape hatch if a rewrite is ever suspected.
    pub as_written: bool,
    /// Who answers `SERVICE` calls ([`crate::service`]); `None`: federation is off.
    pub services: Option<crate::Services>,
    /// The data is closed under `owl:sameAs` (materialised by a ruleset with the equality
    /// rules): every fact about one identity holds for the others. Some operators then
    /// work on one representative per identity class where the answer can't tell.
    pub equality_closed: bool,
    /// With equality classes kept over representatives (`reasoner.equality = "compact"`):
    /// answer with one identity per class, the representative, instead of every identity
    /// (`equality.answers = "canonical"`, work package W4 stage C): for analytics, where
    /// the identities are one thing. A term the query names (in a pattern, VALUES, an
    /// expression) stands for its class too, and is answered by its representative
    /// (research-designs §1, "Canonical answers").
    pub equality_canonical: bool,
    /// With equality classes kept over representatives: expand them at every read (stage
    /// B), not after the joins (stage C, the default: the parts of a query whose answer
    /// can't tell the identities apart are joined over representatives and expanded
    /// once). The answers are the same; this is the comparison and an escape hatch.
    pub equality_early_expansion: bool,
    /// Pre-bound variables (SHACL-SPARQL's `$this`, `$value`, parameters): their values
    /// are put in for them throughout the query before it is evaluated, as SHACL §5.6
    /// defines pre-binding. Subqueries see them even where they do not project them;
    /// projections drop them from the result (the caller knows their values).
    pub pre_bound:
        Option<std::sync::Arc<std::collections::HashMap<nrese_rdf::Variable, nrese_rdf::Term>>>,
    /// The rows of a cross product made at once below a GROUP BY (the product is grouped
    /// in chunks of that size); `None`: 4 M. Tests make it small, so that groups are
    /// split across many chunks.
    pub cross_chunk_rows: Option<usize>,
    /// Evaluate every GROUP BY that can stream in morsels of this many rows of its first
    /// pattern (`native/stream.rs`), not only when it runs out of memory. Tests set it.
    pub stream_rows: Option<usize>,
    /// Join a pattern by probing the index once per row (`Some(true)`) or by scanning it
    /// (`Some(false)`) wherever either can; `None`: by the estimates. The results are the
    /// same; tests compare the two.
    pub index_joins: Option<bool>,
    /// The graphs the query's user may read (graph-level access control): its dataset is
    /// restricted to them. `None`: every graph.
    pub access: Option<std::sync::Arc<crate::GraphAccess>>,
    /// GeoSPARQL relations in triple patterns (`?a geo:sfWithin ?b`) read only the
    /// statements that assert them: GeoSPARQL's topology vocabulary without its
    /// query-rewrite extension, which by default also computes them from the geometries.
    pub geosparql_stated_only: bool,
    /// The store's result cache ([`crate::cache`]): the results of the query's parts are
    /// looked up in it and offered to it. `None`: everything is computed.
    pub result_cache: Option<std::sync::Arc<crate::ResultCache>>,
    /// Pin the query's result in the result cache under a name.
    pub pin: Option<crate::PinRequest>,
    /// OWL 2 QL answers through existentials (docs/design/ql-rewriting.md): the store's
    /// tree-witness rewriting, set while its closure is current under a ruleset that makes
    /// the data H-complete; `None`: off. Applies to queries over the default graph that read
    /// the inferred statements, without a dataset, access restrictions or pre-bound
    /// variables.
    pub ql: Option<std::sync::Arc<crate::ql::QlRewriting>>,
    /// Set only from the report of a query prepared by [`prepare_ql_query`]
    /// ([`crate::ql::QlReport::gathered`]): its join orders are searched for within one effort. It
    /// changes no answer.
    pub gathered: bool,
    /// What search relevance and vector selection are computed over ([`SearchScope`]);
    /// subqueries, `EXISTS` and update `WHERE` clauses evaluate with their query's.
    pub search_scope: SearchScope,
}

/// Evaluates `query` against `view` over the engine's id tables (`native`); a transaction
/// is read through a snapshot of its pending state. Results are computed, then decoded as
/// they are read.
pub fn evaluate_query<'a, V: ReadView>(
    view: &'a V,
    query: &Query,
    options: &QueryOptions,
) -> Result<QueryResults<'a>, QueryEvaluationError> {
    crate::native::evaluate(view.evaluation_snapshot()?, query, &for_view(view, options))
}

/// Retains the evaluator's ID columns and their decoding context for bound comparison.
pub fn evaluate_query_typed(
    view: &impl ReadView,
    query: &Query,
    options: &QueryOptions,
) -> Result<crate::TypedResults, QueryEvaluationError> {
    crate::native::typed_results::evaluate(
        view.evaluation_snapshot()?.into_owned(),
        query,
        &for_view(view, options),
    )
}

/// `options` for evaluating on `view`: a transaction's pending state is read once, so its
/// parts are not offered to the result cache (their snapshot identity is the pending
/// state's own: they could never be hit).
fn for_view<'o>(view: &impl ReadView, options: &'o QueryOptions) -> Cow<'o, QueryOptions> {
    match (&options.result_cache, view.snapshot()) {
        (Some(_), None) => Cow::Owned(QueryOptions {
            result_cache: None,
            ..options.clone()
        }),
        _ => Cow::Borrowed(options),
    }
}

/// What the result cache holds of `query`'s whole answer on `view` written in `format`
/// (the media type with its parameters, as sent) and `context` (what else the caller's
/// answer depends on: the store's reasoning mode, the status it reports): its bytes, or a slot to offer them to
/// once written, or nothing to do with the cache ([`crate::cache`]). An unpublished snapshot
/// (a detached pending or private one) is answered from its own version's cache, never the
/// store's; a transaction view, a pin and pre-bound variables never from either.
pub fn cached_output<'v, V: ReadView>(
    view: &'v V,
    query: &Query,
    options: &QueryOptions,
    format: &str,
    context: &[u8],
) -> crate::cache::CachedOutput<'v> {
    use crate::cache::{CachedOutput, ResultCache};
    let (Some(shared), Some(snapshot), None) =
        (&options.result_cache, view.snapshot(), &options.pin)
    else {
        return CachedOutput::Off;
    };
    let admission = snapshot.admission();
    let cache = ResultCache::for_admission(shared, admission, &options.resources.memory);
    // The key writes the query's pattern out and is held while the answer is written:
    // weighed and charged first, twice over for its growth: without room, nothing is cached.
    let weight = nrese_sparql_syntax::visit::Node::Pattern(query.pattern()).held_bytes();
    let budget = cache.key_budget(weight, &options.resources.memory);
    let mut held = nrese_exec::Reservation::new(budget);
    if held.charge(weight.saturating_mul(2)).is_err() {
        return CachedOutput::Off;
    }
    match crate::native::output_key(snapshot, query, options, format, context, weight) {
        Some(part) => cache.output(admission, part, held),
        None => CachedOutput::Off,
    }
}

/// A failure while writing results directly ([`write_results`]).
#[derive(Debug, thiserror::Error)]
pub enum WriteResultsError {
    #[error(transparent)]
    Evaluation(#[from] QueryEvaluationError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Writes the results of `query` as SPARQL 1.1 Query Results JSON, TSV or CSV to `out`,
/// directly from the native executor's id table: byte for byte what serialising
/// [`evaluate_query`]'s results gives, without building terms and solutions per row.
/// `None` for what isn't written this way (a transaction view, CONSTRUCT, DESCRIBE, ASK in
/// TSV/CSV): then serialise [`evaluate_query`]'s results. On error the output is partial.
/// `version` is announced in JSON's head (`"1.2"`: the results may use RDF 1.2).
pub fn write_results<V: ReadView>(
    view: &V,
    query: &Query,
    options: &QueryOptions,
    format: crate::ResultsFormat,
    version: Option<&'static str>,
    out: &mut dyn std::io::Write,
) -> Option<Result<(), WriteResultsError>> {
    crate::native::write_results(view.snapshot()?, query, options, format, version, out)
}

/// One operator of a query run, as [`explain_query`] reports it (EXPLAIN ANALYZE).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    /// Nesting depth: a step's inputs follow it one level deeper.
    pub depth: usize,
    /// `bgp`, `scan`, `index join`, `join`, `wcoj`, `filter`, `optional`, `group`, ...
    pub operator: String,
    /// The triple pattern, expression or variables the operator works on.
    pub detail: String,
    /// The planner's estimate of the rows after this step (BGP joins only).
    pub estimated_rows: Option<u64>,
    /// Rows the operator produced.
    pub rows: u64,
    /// Wall time including the operator's inputs.
    pub micros: u64,
    /// Where the result came from if not computed here: `hit` (the result cache) or
    /// `shared` (another query computing the same part at the same time).
    pub cache: Option<&'static str>,
}

/// How a query ran ([`explain_query`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation<C = crate::Completeness> {
    /// `native`: the executor (one; the field stays for the report's format).
    pub executor: &'static str,
    /// The rewrites that changed the query before it ran, in the order applied:
    /// `triple-terms`, `ql-tree-witness` (and `ql-limit` where a pattern reached a bound of
    /// the QL rewriting), `join-groups`, `filter-pushdown`, `ask-limit`.
    pub rewrites: Vec<&'static str>,
    pub steps: Vec<PlanStep>,
    /// Solutions (1 or 0 for ASK); CONSTRUCT and DESCRIBE count triples.
    pub rows: u64,
    /// Stored terms the executor decoded to evaluate expressions, orders and aggregates
    /// (the output's terms aren't counted): what id-level evaluation saves.
    pub decoded: u64,
    pub micros: u64,
    /// What the OWL 2 QL rewriting did, and whether the answers are complete; `None` where
    /// it doesn't apply.
    pub ql: Option<crate::ql::QlReport<C>>,
    /// Whether the answers are complete, where a reasoning path can leave some out: the
    /// status the answers carry (set by the store: QL's, the DL bounds', a closure's).
    pub completeness: Option<C>,
    /// What decided the status (the DL bounds' paths: `closed-predicates`,
    /// `skolem-only-gap`, `bounds-equal`, `exact-ground-entailment`,
    /// `exact-internalisable-cq`).
    pub decided_by: Vec<&'static str>,
    /// The candidates of the DL bounds' gap the exact services decided; `None` where the
    /// bounds didn't run. Diagnostics: the status says what the answers are.
    pub candidates: Option<Candidates>,
}

/// The candidates of the DL bounds' gap (in the upper bound, not the lower) the exact
/// services decided: proved (returned) and refuted (dropped). The rest are the status's
/// `unresolved`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Candidates {
    pub proved: u64,
    pub refuted: u64,
    /// Of `refuted`, those one model of the premise refuted by its labels, with no test.
    pub refuted_by_labels: u64,
}

/// Runs `query` like [`evaluate_query`], consuming its results, and reports how it ran:
/// the executor, each operator with its (estimated and) actual rows, and times.
pub fn explain_query<V: ReadView>(
    view: &V,
    query: &Query,
    options: &QueryOptions,
) -> Result<Explanation, QueryEvaluationError> {
    let start = std::time::Instant::now();
    let snapshot = view.evaluation_snapshot()?;
    let (rewrites, steps, rows, decoded, ql) =
        crate::native::explain(&snapshot, query, &for_view(view, options))?;
    Ok(Explanation {
        executor: "native",
        rewrites,
        steps,
        rows,
        decoded,
        micros: start.elapsed().as_micros() as u64,
        ql,
        completeness: None,
        decided_by: Vec::new(),
        candidates: None,
    })
}

/// One node of a query's plan before it runs ([`plan_query`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedStep {
    /// Nesting depth: a node's inputs follow it one level deeper.
    pub depth: usize,
    /// `scan`, `bgp`, `join`, `optional`, `filter`, `union`, `path`, `group`, ...
    pub operator: String,
    /// The triple pattern, expression or variables the node works on.
    pub detail: String,
    /// Rows estimated from the store's statistics; `None` where unknown (`SERVICE`).
    pub estimated_rows: Option<u64>,
}

/// The plan a query would run as ([`plan_query`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedQuery<C = crate::Completeness> {
    /// The rewrites that changed the query, in the order applied (as in [`Explanation`]).
    pub rewrites: Vec<&'static str>,
    pub steps: Vec<PlannedStep>,
    /// As in [`Explanation`].
    pub ql: Option<crate::ql::QlReport<C>>,
    /// What the store can say about completeness before running (set by the store).
    pub completeness: Option<C>,
}

/// The plan `query` would run as on `view`, after the rewrites, each node with an estimate
/// of its rows, without running it (EXPLAIN without ANALYZE).
pub fn plan_query<V: ReadView>(
    view: &V,
    query: &Query,
    options: &QueryOptions,
) -> Result<PlannedQuery, QueryEvaluationError> {
    let snapshot = view.evaluation_snapshot()?;
    let (rewrites, steps, ql) = crate::native::plan(&snapshot, query, options)?;
    Ok(PlannedQuery {
        rewrites,
        steps,
        ql,
        completeness: None,
    })
}

/// What the OWL 2 QL rewriting does to `query` on `view` and whether its answers are
/// complete (docs/design/ql-rewriting.md), without running it; `None` where the rewriting
/// doesn't apply. The status [`evaluate_query`]'s answers on the same view go with.
pub fn ql_report<V: ReadView>(
    view: &V,
    query: &Query,
    options: &QueryOptions,
) -> Result<Option<crate::ql::QlReport>, QueryEvaluationError> {
    prepare_ql_query(view, query, options).map(|(_, report)| report)
}

/// Prepares the semantic QL rewriting once, before planning or evaluating. Execute the
/// returned query on the same view with `options.ql = None` and [`QueryOptions::gathered`] as
/// this query's report has it (`false` without one); retain the original query
/// and options for whole-output cache keys. The report describes these prepared answers.
/// Borrows unchanged queries; work is bounded by the configured QL rewriting limits.
pub fn prepare_ql_query<'q, V: ReadView>(
    view: &V,
    query: &'q Query,
    options: &QueryOptions,
) -> Result<(Cow<'q, Query>, Option<crate::ql::QlReport>), QueryEvaluationError> {
    let snapshot = view.evaluation_snapshot()?;
    crate::native::prepare_ql_query(&snapshot, query, options)
}

/// True if `query` would run on the native executor over a snapshot with default options.
/// For coverage reports and tests; the decision itself is made per call.
pub fn runs_natively(query: &Query) -> bool {
    crate::native::query_supported(query)
}

#[cfg(test)]
mod tests {
    use super::Resources;
    use crate::results::CancellationToken;

    /// The stop long work polls is the request's cancellation: cancelling the token stops it.
    #[test]
    fn the_stop_follows_the_cancellation() {
        let token = CancellationToken::new();
        let resources = Resources {
            cancellation: Some(token.clone()),
            ..Resources::default()
        };
        let stop = resources.stop();
        assert_eq!(stop.check(), Ok(()));
        token.cancel();
        assert_eq!(stop.check(), Err(nrese_exec::Stop::Cancelled));
        assert_eq!(Resources::default().stop().check(), Ok(()));
    }
}
