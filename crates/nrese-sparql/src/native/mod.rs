//! The native query executor (execution-core design, XC3): SPARQL algebra evaluated over id
//! tables with the shared execution core (`nrese-exec`, decision D11).
//!
//! **The only executor.** Every query and update runs here. What it doesn't implement is
//! an error ([`NativeError::Unsupported`], `QueryEvaluationError::Unsupported`), found
//! before evaluation where the algebra shows it ([`supported`]).
//!
//! **Execution.** Intermediate results are [`IdTable`]s of term ids; terms are decoded only
//! for expressions and for the output. BGPs are ordered greedily by *exact* pattern counts
//! (`Snapshot::count`), joined by index nested loops when the running result is much
//! smaller than the next pattern, and otherwise by merge joins on sorted scans or hash joins.
//! `COUNT(*)` over a single pattern reads the count from the index.

mod aggregate;
pub(crate) mod cache_key;
mod cached;
pub(crate) use cached::output_key;
mod calendar;
mod canonical;
mod decode_cache;
mod equality;
#[cfg(test)]
mod equality_tests;
mod equijoin;
mod estimate;
mod exists;
pub(crate) mod expr;
mod fast;
mod federation;
mod geo;
mod geo_distance;
mod geo_formats;
mod known_rows;
mod late;
mod lateral;
mod numeric;

/// The reference system (an IRI) and geometry of a GeoSPARQL literal: WKT, GeoJSON or
/// GML; `None` for other terms. EPSG:4326 is read as CRS84 (longitude first).
pub fn geometry_literal(term: &nrese_rdf::Term) -> Option<(String, ::geo::Geometry<f64>)> {
    geo::parse(term).map(|shape| (shape.crs, shape.geometry))
}
mod output;
mod passing;
mod path_joins;
mod paths;
pub(crate) mod pattern;
mod plan;
mod preparation;
pub(crate) use preparation::prepare_ql_query;
use preparation::{ql_rewriting, semantic_pattern};
use reads::{Buffer, List, Reads};
mod pushdown;
pub(crate) use pushdown::{certain, per_solution};
#[cfg(test)]
mod bind_charge_tests;
#[cfg(test)]
mod budget_tests;
#[cfg(test)]
mod column_read_tests;
#[cfg(test)]
mod give_way_tests;
#[cfg(test)]
mod graph_scope_tests;
#[cfg(test)]
mod graph_tests;
#[cfg(test)]
mod handover_tests;
#[cfg(test)]
mod id_set_tests;
#[cfg(test)]
mod join_order_tests;
#[cfg(test)]
mod lone_pattern_tests;
#[cfg(test)]
mod mask_components_tests;
#[cfg(test)]
mod optimise_tests;
#[cfg(test)]
mod overlap_tests;
#[cfg(test)]
mod parallel_refusal_tests;
#[cfg(test)]
mod pass_fallback_tests;
pub(crate) mod ql;
mod ranges;
mod reads;
mod scan_columns;
pub(crate) mod search;
#[cfg(test)]
mod set_budget_tests;
mod sets;
mod sideways;
#[cfg(test)]
mod spare_room_tests;
mod spatial;
#[cfg(test)]
mod stop_tests;
mod stream;
mod strings;
mod substitute;
mod triple_joins;
mod triple_terms;
pub(crate) mod typed_results;
#[cfg(test)]
mod update_parity_tests;
pub(crate) mod value;
#[cfg(test)]
mod vector_budget_tests;
mod vectors;
mod wcoj;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::time::Instant;

use crate::results::{
    CancellationToken, QueryEvaluationError, QueryResults, QuerySolutionIter, QueryTripleIter,
};
use nrese_engine::engine::characteristic::CharacteristicSets;
use nrese_engine::quad::Permutation;
use nrese_engine::{GraphSelector, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_exec::join::{
    JoinStop, anti_join_in_place, compatible_mask, join, join_keeping_left_order, join_with_undef,
    left_join, outer_join_with_undef,
};
use nrese_exec::{
    Budget, BudgetExceeded, ChargedMap, ChargedVec, Finish, Grant, IdTable, PartStop, Parts,
    Reservation, UNDEF, computed_id, computed_index,
};
use nrese_rdf::{Term, Variable};
use nrese_sparql_syntax::Query;
use nrese_sparql_syntax::algebra::{
    AggregateExpression, AggregateFunction, Expression, GraphPattern, OrderExpression,
};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_xsd::Integer;
use numeric::Numeric;
use rayon::prelude::*;

/// The most numbers kept per aggregate argument between groupings ([`Context::numeric_pass`]).
const NUMBER_MEMO_ENTRIES: usize = 1 << 22;

/// The rows of a cross product made at once below a GROUP BY ([`Context::group_crossed`]).
const CROSS_CHUNK_ROWS: usize = 1 << 22;

/// Distinct values of a sort key from which their terms are decoded in parallel.
const PARALLEL_RANKS: usize = 4096;
use std::borrow::Cow;

use crate::query::{PlanStep, QueryOptions};
use aggregate::{Agg, Aggregator, Number, counts_rows, finish_total, integer, integer_agg};
pub use aggregate::{average, group_concat, sum};
use expr::Evaluator;
use value::Value;

/// A right side at least this many times larger than the running result is joined by
/// probing the index once per result row instead of scanning it.
const PROBE_FACTOR: u64 = 32;

/// EXPLAIN's step for a BGP planned without the characteristic sets, its estimate budget
/// passed ([`Context::with_sets`]).
const WITHOUT_SETS: &str = "join order";

/// A planning of a BGP's inputs, with the characteristic sets or without, within a budget
/// ([`Context::with_sets`]).
type Planning<'p> =
    dyn Fn(Option<&CharacteristicSets>, usize) -> Result<plan::Plan, plan::Stopped> + 'p;

/// The count of a lone BGP pattern [`Context::bgp`] doesn't take: never read as empty. Of
/// the reads of a BGP's counts, only the join order and the worst-case-optimal join's tests
/// reach a lone pattern's outside EXPLAIN, and neither acts on one (two patterns at least
/// to order, three to join so).
const NOT_COUNTED: u64 = u64::MAX;

/// The most patterns whose counts a query keeps ([`Context::counted`]), some 1.2 KB.
const COUNTS_KEPT: usize = 16;

/// Rows of the first pattern in the first (and smallest) morsel of a basic graph pattern
/// under LIMIT.
const MIN_MORSEL: usize = 1024;

/// Under a small LIMIT the first morsel's first rows are read alone ([`Context::scan_stage`]) and
/// joined first: this many for each one wanted, at least [`MIN_HEAD`], and none where that is
/// more than [`MAX_HEAD`].
const HEAD_ROWS: usize = 2;
const MIN_HEAD: usize = 64;
const MAX_HEAD: usize = 256;

/// Under a LIMIT, a first pattern of so many statements is read in stages, as far as it is joined.
const MIN_STAGED: u64 = 8 * MIN_MORSEL as u64;

/// How far a pattern is read ([`Context::scan_stage`]).
#[derive(Default)]
struct Read {
    /// The rows given.
    rows: usize,
    /// Read quad by quad, the last statement: its copies in other graphs are dropped.
    previous: Option<[u64; 3]>,
    /// Whether rows may be left.
    more: bool,
}

/// Rows a streamed LIMIT of one pattern reads at a time ([`Context::limited_scan`]).
const LIMIT_CHUNK: usize = 4096;

/// A range scan over at least this many id ranges scans the whole pattern and keeps the
/// rows whose object is in one ([`IdSet`]).
const MANY_RANGES: usize = 1024;

/// Result rows per parallel task of an index nested-loop join; smaller results probe on
/// one thread.
const PROBE_CHUNK: usize = 4096;

/// Decoded terms kept per query for repeated ids (ORDER BY, aggregates, expressions).
const DECODE_CACHE_ENTRIES: usize = 1 << 18;

pub(crate) enum NativeError {
    /// Something the executor doesn't implement.
    Unsupported(String),
    Evaluation(QueryEvaluationError),
}

impl From<QueryEvaluationError> for NativeError {
    fn from(error: QueryEvaluationError) -> Self {
        Self::Evaluation(error)
    }
}

impl From<NativeError> for QueryEvaluationError {
    fn from(error: NativeError) -> Self {
        match error {
            NativeError::Unsupported(what) => QueryEvaluationError::Unsupported(what),
            NativeError::Evaluation(error) => error,
        }
    }
}

/// The error of a read or an operator's parts ended without their output.
fn part_stopped(stop: PartStop) -> QueryEvaluationError {
    match stop {
        PartStop::Refused(refused) => QueryEvaluationError::MemoryLimit(refused),
        PartStop::Cancelled => QueryEvaluationError::Cancelled,
        PartStop::Other(never) => match never {},
    }
}

fn unsupported<T>(what: impl Into<String>) -> NativeResult<T> {
    Err(NativeError::Unsupported(what.into()))
}

/// `count` where it is exact, as an answer needs it; else the engine's range limit as the
/// query's error, never a capped number (PR #70).
fn exact_count(count: nrese_engine::Count) -> NativeResult<u64> {
    count.exact().ok_or_else(|| {
        QueryEvaluationError::CountBeyondRange {
            at_least: count.at_least(),
        }
        .into()
    })
}

type NativeResult<T> = Result<T, NativeError>;

mod passed {
    /// Proof that a request's stop check passed: only [`Context::passed`] makes one, so a
    /// shared cache that takes one is filled only after a check that passed. It carries
    /// neither the context nor the value: that the check is the building request's own and
    /// comes after its build is held by the caller's order of calls, not by this type.
    pub(super) struct Passed(());

    impl super::Context<'_> {
        /// This request's stop check ([`Self::check`]), its pass as a [`Passed`].
        pub(super) fn passed(&self) -> super::NativeResult<Passed> {
            self.check()?;
            Ok(Passed(()))
        }
    }
}
use passed::Passed;

/// Runs `query` on `snapshot` (borrowed from the view, or owned: a transaction's pending
/// state). The solutions are computed here and decoded as they are read.
pub(crate) fn evaluate<'a>(
    snapshot: Cow<'a, Snapshot>,
    query: &Query,
    options: &QueryOptions,
) -> Result<QueryResults<'a>, QueryEvaluationError> {
    let (outcome, held) = run(&snapshot, query, options)?;
    Ok(match outcome {
        Outcome::Boolean(value) => QueryResults::Boolean(value),
        Outcome::Graph(triples) => QueryResults::Graph(QueryTripleIter::new(Holding::new(
            triples.into_iter().map(Ok),
            held,
        ))),
        Outcome::Solutions(solutions, computed) => {
            let table = solutions.table;
            let rows = (0..table.len()).map(move |row| {
                Ok((0..table.width())
                    .map(|column| decode(&snapshot, &computed, table.get(row, column)))
                    .collect::<Vec<_>>())
            });
            QueryResults::Solutions(QuerySolutionIter::new(
                solutions.vars.into(),
                Holding::new(rows, held),
            ))
        }
    })
}

/// What evaluating a query gives before delivery.
enum Outcome {
    Boolean(bool),
    Graph(Vec<nrese_rdf::Triple>),
    /// The solutions and the query's computed terms.
    Solutions(Solutions, Vec<Term>),
}

/// Evaluates `query` to its [`Outcome`], with the reservation of what that holds.
fn run(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
) -> Result<(Outcome, Reservation), QueryEvaluationError> {
    let ctx = Context::for_query(snapshot, query, options);
    let (solutions, form) = match index_answer(&ctx, query, options) {
        Some(solutions) => (solutions?, Form::Select),
        None => {
            let (pattern, form, _, _) = native_pattern(query, options, &ctx, false)?;
            (ctx.eval_root(&pattern, options.pin.as_ref())?, form)
        }
    };
    ctx.check()?;
    let outcome = match form {
        Form::Ask => Outcome::Boolean(!solutions.table.is_empty()),
        Form::Describe => Outcome::Graph(ctx.describe(&solutions)?),
        Form::Construct(template) => {
            // A triple per solution and template triple, however many the template has:
            // each charged as it is made, before it is kept.
            let mut triples = Vec::new();
            let computed = ctx.computed.take();
            let made = construct(
                snapshot,
                &ctx.budget,
                &ctx.evaluator,
                computed,
                solutions,
                &template,
                || ctx.check(),
            );
            // One at a time through a grant (no budget call within its spare); the triples
            // keep their charge with the outcome. One thread, beside `construct`'s own grant:
            // half the spare each.
            let mut grant = Grant::with_workers(&*ctx.budget, 2);
            for triple in made {
                let triple = triple?;
                grant
                    .take(triple_bytes(&triple))
                    .map_err(QueryEvaluationError::MemoryLimit)?;
                triples.push(triple);
            }
            grant.transfer();
            Outcome::Graph(triples)
        }
        Form::Select => Outcome::Solutions(solutions, ctx.computed.take()),
    };
    // The computed terms go with the outcome: their charge goes with what it holds.
    let kept = Reservation::new(Arc::clone(&ctx.budget));
    ctx.kept.replace(kept).transfer();
    Ok((
        outcome,
        Reservation::adopt(Arc::clone(&ctx.budget), ctx.budget.used()),
    ))
}

/// An iterator that holds a reservation until it drops.
struct Holding<I> {
    items: I,
    _held: Reservation,
}

impl<I> Holding<I> {
    fn new(items: I, held: Reservation) -> Self {
        Self { items, _held: held }
    }
}

impl<I: Iterator> Iterator for Holding<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<I::Item> {
        self.items.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

/// Runs `query`, recording each operator ([`PlanStep`]); returns the rewrites that changed
/// the query ([`optimised`]), the steps and the number of solutions (triples for CONSTRUCT
/// and DESCRIBE).
pub(crate) fn explain(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
) -> Result<ExplainParts, QueryEvaluationError> {
    let mut ctx = Context::for_query(snapshot, query, options);
    let begun = Instant::now();
    if let Some(solutions) = index_answer(&ctx, query, options) {
        let rows = solutions?.table.len();
        ctx.trace = Some(RefCell::default());
        let detail = "COUNT(*) of one triple pattern, from the index".to_owned();
        ctx.note("index answer", detail, Some(1), rows, begun);
        let steps = ctx.trace.take().unwrap_or_default().into_inner();
        let decoded = ctx.decodes.load(AtomicOrdering::Relaxed);
        return Ok((Vec::new(), steps, rows as u64, decoded, None));
    }
    let (pattern, form, rewrites, ql) = native_pattern(query, options, &ctx, true)?;
    ctx.trace = Some(RefCell::default());
    let solutions = ctx.eval_root(&pattern, options.pin.as_ref())?;
    ctx.check()?;
    let mut steps = ctx.trace.take().unwrap_or_default().into_inner();
    (steps.iter_mut()).for_each(|step| search::unmark(&mut step.detail));
    // CONSTRUCT and DESCRIBE count triples, without retaining a constructed graph.
    let rows = match form {
        Form::Select | Form::Ask => solutions.table.len(),
        Form::Describe => ctx.describe(&solutions)?.len(),
        Form::Construct(template) => {
            let computed = ctx.computed.take();
            construct(
                snapshot,
                &ctx.budget,
                &ctx.evaluator,
                computed,
                solutions,
                &template,
                || ctx.check(),
            )
            .try_fold(0usize, |count, triple| triple.map(|_| count + 1))?
        }
    };
    let decoded = ctx.decodes.load(AtomicOrdering::Relaxed);
    Ok((rewrites, steps, rows as u64, decoded, ql))
}

/// The plan `query` would run as, after the rewrites, with estimated rows per node
/// ([`estimate`]), without running it; and the rewrites that changed it.
pub(crate) fn plan(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
) -> Result<PlanParts, QueryEvaluationError> {
    let mut ctx = Context::for_query(snapshot, query, options);
    let (pattern, _, rewrites, ql) = native_pattern(query, options, &ctx, true)?;
    // Traced for the BGPs planned without the characteristic sets ([`Context::with_sets`]):
    // their notes follow the plan's nodes, in the order planned.
    ctx.trace = Some(RefCell::default());
    let mut steps = Vec::new();
    ctx.estimate_plan(&crate::plan::Plan::of(&pattern), 0, &mut steps);
    // The orderer stops when the query is cancelled, leaving estimates out: a plan cut short
    // is the cancellation, not an answer.
    options.resources.check()?;
    let noted = ctx.trace.take().unwrap_or_default().into_inner();
    steps.extend(
        noted
            .into_iter()
            .filter(|s| s.operator == WITHOUT_SETS)
            .map(|s| crate::query::PlannedStep {
                depth: 0,
                operator: s.operator,
                detail: s.detail,
                estimated_rows: None,
            }),
    );
    (steps.iter_mut()).for_each(|step| search::unmark(&mut step.detail));
    Ok((rewrites, steps, ql))
}

/// The rewrites, the steps with their rows, the rows, the terms decoded, and what the QL
/// rewriting did.
type ExplainParts = (
    Vec<&'static str>,
    Vec<PlanStep>,
    u64,
    u64,
    Option<crate::ql::QlReport>,
);

/// The rewrites, the planned steps, and what the QL rewriting did.
type PlanParts = (
    Vec<&'static str>,
    Vec<crate::query::PlannedStep>,
    Option<crate::ql::QlReport>,
);

/// A query's pattern and form.
fn pattern_and_form(query: &Query) -> (&GraphPattern, Form<'_>) {
    match query {
        Query::Select { pattern, .. } => (pattern, Form::Select),
        Query::Ask { pattern, .. } => (pattern, Form::Ask),
        Query::Construct {
            template, pattern, ..
        } => (pattern, Form::Construct(Cow::Borrowed(template))),
        Query::Describe { pattern, .. } => (pattern, Form::Describe),
    }
}

pub use output::ResultsFormat;

/// Writes the results of a SELECT (or, in JSON, ASK) straight from the id table
/// ([`output`]); `None` for CONSTRUCT, DESCRIBE and ASK in TSV or CSV (use the general
/// path).
pub(crate) fn write_results(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
    format: ResultsFormat,
    version: Option<&'static str>,
    out: &mut dyn std::io::Write,
) -> Option<Result<(), crate::query::WriteResultsError>> {
    match query {
        Query::Construct { .. } | Query::Describe { .. } => return None,
        Query::Ask { .. } if format != ResultsFormat::Json => return None,
        _ => {}
    }
    let ctx = Context::for_query(snapshot, query, options);
    let evaluated = match index_answer(&ctx, query, options) {
        Some(solutions) => solutions.map(|solutions| (solutions, Form::Select)),
        None => match native_pattern(query, options, &ctx, false) {
            Ok((pattern, form, _, _)) => ctx
                .eval_root(&pattern, options.pin.as_ref())
                .map(|solutions| (solutions, form)),
            Err(error) => return Some(Err(error.into())),
        },
    };
    // A triple term past the ceiling the query would build: refused before the first byte.
    let (solutions, form) = match evaluated.and_then(|evaluated| {
        ctx.built_within()?;
        Ok(evaluated)
    }) {
        Ok(evaluated) => evaluated,
        Err(error) => return Some(Err(QueryEvaluationError::from(error).into())),
    };
    if matches!(form, Form::Ask) {
        let bytes = output::boolean(!solutions.table.is_empty(), version);
        return Some(match ctx.check() {
            Ok(()) => out.write_all(&bytes).map_err(Into::into),
            Err(error) => Err(QueryEvaluationError::from(error).into()),
        });
    }
    let computed = ctx.computed.into_inner();
    let cancelled = || options.resources.check().is_err();
    let alive = || {
        if cancelled() {
            Err(std::io::Error::other("query cancelled"))
        } else {
            Ok(())
        }
    };
    let writer = output::DirectResults {
        snapshot,
        computed: &computed,
        format,
        version,
    };
    Some(
        writer
            .write(
                &solutions.vars,
                &solutions.table,
                out,
                &alive,
                &options.resources.workers,
            )
            .map_err(|error| {
                if cancelled() {
                    QueryEvaluationError::Cancelled.into()
                } else {
                    error.into()
                }
            }),
    )
}

/// The quads an update removes and adds, in that order, decoded, and charged to the request's
/// envelope while they live (D16-039): their room ([`ChargedVec`]) before it grows, and their
/// terms' text ([`Grant`], [`nrese_rdf::Term::heap_bytes`]) before each quad is kept, as
/// CONSTRUCT and DESCRIBE charge theirs. Dropped, the quads are freed and then their charge.
///
/// A graph outside `writable` refuses the update: the first a delete names, else the first an
/// insert does. From then on nothing more is kept.
pub(crate) struct QuadChanges<'w> {
    pub(crate) deletes: ChargedVec<nrese_rdf::Quad>,
    pub(crate) inserts: ChargedVec<nrese_rdf::Quad>,
    writable: Option<&'w crate::GraphAccess>,
    /// The first graph refused to an insert, and to a delete.
    refused: [Option<nrese_rdf::GraphName>; 2],
    /// After the quads: fields drop in order, the terms freed before their charge goes.
    terms: Grant,
}

impl<'w> QuadChanges<'w> {
    /// No changes yet, charged to `budget`. One thread fills them, with no sibling grant: the
    /// whole spare.
    fn new(budget: &Arc<Budget>, writable: Option<&'w crate::GraphAccess>) -> Self {
        Self {
            deletes: ChargedVec::new(Arc::clone(budget)),
            inserts: ChargedVec::new(Arc::clone(budget)),
            writable,
            refused: [None, None],
            terms: Grant::with_workers(Arc::clone(budget), 1),
        }
    }

    /// The graph that refuses the update, if one does.
    pub(crate) fn refused(&mut self) -> Option<nrese_rdf::GraphName> {
        let [insert, delete] = &mut self.refused;
        delete.take().or_else(|| insert.take())
    }

    /// Keeps `quad` among the deletes, or the inserts, its graph's right asked and its terms
    /// charged first.
    fn keep(&mut self, quad: nrese_rdf::Quad, delete: bool) -> Result<(), BudgetExceeded> {
        if let Some(writable) = self.writable {
            if !writable.patterns.allows_graph(&quad.graph_name) {
                self.refused[usize::from(delete)].get_or_insert(quad.graph_name);
                return Ok(());
            }
            if self.refused.iter().any(Option::is_some) {
                return Ok(());
            }
        }
        self.terms.take(
            quad.subject.heap_bytes()
                + quad.predicate.heap_bytes()
                + quad.object.heap_bytes()
                + quad.graph_name.heap_bytes(),
        )?;
        if delete {
            self.deletes.push(quad)
        } else {
            self.inserts.push(quad)
        }
    }
}

/// The quads a `DELETE`/`INSERT … WHERE` removes and adds, with its `WHERE` evaluated on
/// `snapshot`. `using`
/// is the operation's dataset (`USING`, `WITH`); the protocol's, in `options.dataset`,
/// replaces it. Templates
/// are filled as SPARQL 1.1 Update §3.1.3 says: a quad with an unbound or ill-placed term (a literal
/// subject or graph, a non-IRI predicate) is skipped, and inserted blank nodes are fresh per
/// solution. The changes are charged to `writes`, the `WHERE` to `options`' memory; `writable`
/// says which graphs they may name ([`QuadChanges::refused`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn delete_insert<'w>(
    snapshot: &Snapshot,
    pattern: &GraphPattern,
    delete: &[nrese_sparql_syntax::term::GroundQuadPattern],
    insert: &[nrese_sparql_syntax::term::QuadPattern],
    using: Option<&nrese_sparql_syntax::algebra::QueryDataset>,
    base: Option<&nrese_rdf::Iri<String>>,
    options: &QueryOptions,
    writes: &nrese_exec::Envelope,
    writable: Option<&'w crate::GraphAccess>,
) -> Result<QuadChanges<'w>, QueryEvaluationError> {
    use nrese_sparql_syntax::term::{GraphNamePattern, GroundTermPattern};
    // The WHERE is read where it stands, as a query's pattern is: copied only where a pass
    // changes it ([`optimised`]), a rewrite handed on as its own, so the tree it supersedes
    // is dropped.
    let pattern = match triple_terms::has_open(pattern) {
        true => Cow::Owned(triple_terms::rewrite(pattern)),
        false => Cow::Borrowed(pattern),
    };
    if let Some(what) = unsupported_part(&pattern) {
        return Err(QueryEvaluationError::Unsupported(what));
    }
    let as_written = search::as_written(&pattern, options);
    let found = sideways::calls(&pattern);
    let ctx = Context::in_mode(snapshot, options, using, base, as_written, found);
    let mut pattern = match as_written {
        true => pattern,
        false => optimised(pattern, &mut Vec::new(), &ctx)?,
    };
    search::in_place(&mut pattern, &ctx);
    ctx.check_scoped_operators(&pattern)?;
    let solutions = ctx.eval(&pattern)?;
    let mut changes = QuadChanges::new(&Arc::new(writes.part()), writable);
    let memory = QueryEvaluationError::MemoryLimit;
    let computed = std::mem::take(&mut *ctx.computed.borrow_mut());
    let table = &solutions.table;
    for row in 0..table.len() {
        if row % 256 == 0 {
            ctx.check()?;
        }
        let value = |v: &Variable| -> Option<Term> {
            decode(snapshot, &computed, table.get(row, solutions.column(v)?))
        };
        let subject = |term: Term| match term {
            Term::NamedNode(n) => Some(nrese_rdf::NamedOrBlankNode::from(n)),
            Term::BlankNode(b) => Some(nrese_rdf::NamedOrBlankNode::from(b)),
            Term::Literal(_) | Term::Triple(_) => None,
        };
        let predicate = |p: &NamedNodePattern| match p {
            NamedNodePattern::NamedNode(n) => Some(n.clone()),
            NamedNodePattern::Variable(v) => match value(v)? {
                Term::NamedNode(n) => Some(n),
                _ => None,
            },
        };
        let graph = |g: &GraphNamePattern| match g {
            GraphNamePattern::NamedNode(n) => Some(crate::compat::graph_named(n).into_owned()),
            GraphNamePattern::DefaultGraph => Some(nrese_rdf::GraphName::DefaultGraph),
            // A value bound to the graph slot names a store graph as a constant does,
            // whatever bound it: VALUES, BIND, SERVICE or GRAPH ?g.
            GraphNamePattern::Variable(v) => match value(v)? {
                Term::NamedNode(n) => Some(crate::compat::graph_named(&n).into_owned()),
                Term::BlankNode(b) => Some(b.into()),
                Term::Literal(_) | Term::Triple(_) => None,
            },
        };
        // A template triple term past the ceiling refuses the update whole; one past the
        // store's own limit is the store's to refuse when it is applied, if it is new.
        // The quad's predicate and graph first: a quad skipped for them refuses nothing.
        let too_deep = QueryEvaluationError::TermTooDeep;
        let ground = |t: &GroundTermPattern| fill_ground(t, &value).map_err(too_deep);
        for quad in delete {
            let (Some(p), Some(g)) = (predicate(&quad.predicate), graph(&quad.graph_name)) else {
                continue;
            };
            let Some(s) = ground(&quad.subject)?.and_then(subject) else {
                continue;
            };
            let Some(o) = ground(&quad.object)? else {
                continue;
            };
            changes
                .keep(nrese_rdf::Quad::new(s, p, o, g), true)
                .map_err(memory)?;
        }
        let mut fresh: HashMap<String, nrese_rdf::BlankNode> = HashMap::new();
        let mut term = |t: &TermPattern| fill_template(t, &value, &mut fresh).map_err(too_deep);
        for quad in insert {
            let (Some(p), Some(g)) = (predicate(&quad.predicate), graph(&quad.graph_name)) else {
                continue;
            };
            let Some(s) = term(&quad.subject)?.and_then(subject) else {
                continue;
            };
            let Some(mut o) = term(&quad.object)? else {
                continue;
            };
            // A stored language string without its tag is no literal to write anew.
            if let Some(plain) = o.as_ref().untagged_as_plain() {
                o = plain;
            }
            changes
                .keep(nrese_rdf::Quad::new(s, p, o, g), false)
                .map_err(memory)?;
        }
    }
    ctx.check()?;
    Ok(changes)
}

/// What a query returns.
enum Form<'q> {
    Select,
    Ask,
    /// The triples of the template, per solution (canonical answers' own: [`canonical`]).
    Construct(Cow<'q, [TriplePattern]>),
    /// The statements about each term the solutions bind ([`Context::describe`]).
    Describe,
}

/// A query as the executor runs it: its pattern (the query's own where nothing rewrote
/// it), its form, the rewrites that changed it, and what the QL rewriting did.
type NativePattern<'q> = (
    Cow<'q, GraphPattern>,
    Form<'q>,
    Vec<&'static str>,
    Option<crate::ql::QlReport>,
);

/// The answer of a query that is the index's count of one triple pattern and nothing else,
/// `SELECT (COUNT(*) AS ?n) WHERE { s p o }`, from the index alone: without preparing the
/// query ([`native_pattern`]) or running its operators through the result cache (entities
/// q03: about 5k of its 23k instructions, 10 Nov 2026). `None` for any other
/// query, for a count the index doesn't hold ([`Context::index_count`]), and where the
/// preparation would change the query: an open triple term, the QL rewriting, canonical
/// answers (or their refusal, which the preparation reports), pre-bound values, a pin, or
/// `as_written`. The general path answers the same: it is the oracle (index_answer_tests).
fn index_answer(
    ctx: &Context<'_>,
    query: &Query,
    options: &QueryOptions,
) -> Option<NativeResult<Solutions>> {
    let Query::Select { pattern, .. } = query else {
        return None;
    };
    if ctx.as_written
        || options.pre_bound.is_some()
        || options.pin.is_some()
        || ctx.canonical_answers()
        || ql_rewriting(query, options).is_some()
    {
        return None;
    }
    let GraphPattern::Project { inner, variables } = pattern else {
        return None;
    };
    let GraphPattern::Extend { inner, bindings } = &**inner else {
        return None;
    };
    let GraphPattern::Group {
        inner,
        variables: keys,
        aggregates,
    } = &**inner
    else {
        return None;
    };
    let (
        [projected],
        [(name, Expression::Variable(counted))],
        [(target, AggregateExpression::CountSolutions { distinct: false })],
        GraphPattern::Bgp { patterns },
    ) = (
        variables.as_slice(),
        bindings.as_slice(),
        aggregates.as_slice(),
        &**inner,
    )
    else {
        return None;
    };
    let [triple] = patterns.as_slice() else {
        return None;
    };
    if projected != name
        || counted != target
        || !keys.is_empty()
        || search::is_search(triple, patterns)
        || ctx.is_spatial(triple)
        || triple_terms::has_open(pattern)
    {
        return None;
    }
    let answer = || -> NativeResult<Option<Solutions>> {
        ctx.check()?;
        let Some(count) = ctx.index_count(triple)? else {
            return Ok(None);
        };
        let solutions = ctx.count_row(name, count)?;
        ctx.check()?;
        Ok(Some(solutions))
    };
    answer().transpose()
}

/// The pattern of a query the native executor runs, as it runs it ([`optimised`]), the
/// query form, and the rewrites that changed it: the one preparation every delivery of the
/// answer reads (results, typed results, the direct writer, EXPLAIN and its plan), so a
/// request option holds in all of them. Pre-bound variables are put in last
/// ([`substitute::Values::top`]), their blank nodes registered on `ctx`. An ASK's stands alone,
/// marked on `ctx` ([`Context::first`]); EXPLAIN's (`shown`) under the limit
/// it shows.
fn native_pattern<'q>(
    query: &'q Query,
    options: &QueryOptions,
    ctx: &Context<'_>,
    shown: bool,
) -> Result<NativePattern<'q>, QueryEvaluationError> {
    let (_, form) = pattern_and_form(query);
    let mut rewrites = Vec::new();
    let (mut pattern, ql_report) = semantic_pattern(&ctx.snapshot, query, options, &mut rewrites)?;
    if ql_report.as_ref().is_some_and(|report| report.gathered) {
        ctx.effort.set(plan::GATHERED_EFFORT);
    }
    let template_supported = match &form {
        Form::Construct(template) => template.iter().all(supported_template_triple),
        _ => true,
    };
    if !supported(&pattern) || !template_supported {
        return Err(QueryEvaluationError::Unsupported(
            unsupported_part(&pattern).unwrap_or_else(|| "a construct of the query".to_owned()),
        ));
    }
    search::in_place(&mut pattern, ctx);
    // The query's own pattern is copied only where a step below changes it: a copy and its
    // drop were about 0.8k of a one-row lookup's instructions (11 November 2026). Canonical
    // answers rewrite every constant, or refuse ([`Context::canonical_query`]).
    let (pattern, form) = if ctx.canonical_answers() {
        let (pattern, form) = ctx.canonical_query(pattern.into_owned(), form)?;
        (Cow::Owned(pattern), form)
    } else {
        (pattern, form)
    };
    let pattern = if ctx.as_written {
        pattern
    } else {
        optimised(pattern, &mut rewrites, ctx)?
    };
    // ASK needs one solution: LIMIT 1 lets the evaluation stop at it.
    let pattern = match form {
        Form::Ask if !ctx.as_written && !shown => {
            // Its copy with the values put in, below: charged before it is made.
            if let (Some(_), Cow::Borrowed(pattern)) = (&options.pre_bound, &pattern) {
                let bytes = nrese_sparql_syntax::visit::Node::Pattern(pattern).held_bytes();
                ctx.budget.charge(bytes)?;
            }
            ctx.first.set(true);
            pattern
        }
        Form::Ask if !ctx.as_written => {
            rewrites.push("ask-limit");
            // The query's own pattern, copied under the limit: charged before it is copied.
            if let Cow::Borrowed(pattern) = &pattern {
                use nrese_sparql_syntax::visit::Node;
                ctx.budget.charge(Node::Pattern(pattern).held_bytes())?;
            }
            Cow::Owned(GraphPattern::Slice {
                inner: Box::new(pattern.into_owned()),
                start: 0,
                length: Some(1),
            })
        }
        _ => pattern,
    };
    let pre_bound = options
        .pre_bound
        .as_ref()
        .map(|values| match &ctx.canonical {
            Some(names) => {
                let (values, predicates) = names.values(values, |id| {
                    let alias = internal::class_constant(id);
                    ctx.register_alias(alias.as_str(), id);
                    alias
                });
                (Cow::Owned(values), predicates)
            }
            None => (Cow::Borrowed(&**values), HashMap::new()),
        });
    let pattern = match &pre_bound {
        Some((values, predicates)) => {
            // A blank node is put in as a made constant that stands for the node.
            for term in values.values() {
                if let Term::BlankNode(b) = term
                    && let Some(id) = ctx.snapshot.lookup(term.as_ref())
                {
                    ctx.register_alias(internal::blank_constant(b.as_str()).as_str(), id.raw());
                }
            }
            let values = substitute::Values::new(ctx, values)?.with_predicates(predicates);
            Cow::Owned(values.top(&pattern))
        }
        None => pattern,
    };
    if let Some(refused) = ctx.aliases_refused.get() {
        return Err(QueryEvaluationError::MemoryLimit(refused));
    }
    ctx.check_scoped_operators(&pattern)?;
    Ok((pattern, form, rewrites, ql_report))
}

/// [`optimised`] of an owned pattern: the passes' tests.
#[cfg(test)]
fn optimise(
    pattern: GraphPattern,
    fired: &mut Vec<&'static str>,
    ctx: &Context<'_>,
) -> Result<GraphPattern, BudgetExceeded> {
    optimised(Cow::Owned(pattern), fired, ctx).map(Cow::into_owned)
}

/// The rewrites the executor applies to a query's (or an update's) pattern, in order;
/// `fired` gets the name of each that changed it, for EXPLAIN.
///
/// - `join-groups`: groups joined to each other become one basic graph pattern, so their
///   triple patterns are ordered together ([`crate::plan::Plan::flatten_joins`]).
/// - `eager-aggregation`: a group over a join aggregates the side its aggregates read
///   before the join ([`crate::plan::Plan::eager_aggregation`]).
/// - `filter-pushdown`: each filter moves to the smallest sub-pattern that binds its
///   variables ([`pushdown`]).
///
/// A pass runs only where its input has a node it can change (each pass's `changes_at`,
/// asked of the input as the passes before left it): elsewhere it would return its input,
/// and building, lowering and comparing its plan was most of a microsecond query's
/// preparation (entities COUNT: 1 µs on main, 3–4 µs with the passes, 10 Nov 2026). One
/// search answers all three, again only after a pass changed the pattern.
///
/// A borrowed pattern is copied only where a pass changes it. The copies of a filter pushed
/// down are the query's to hold, charged to its budget before they are made.
fn optimised<'q>(
    mut pattern: Cow<'q, GraphPattern>,
    fired: &mut Vec<&'static str>,
    ctx: &Context<'_>,
) -> Result<Cow<'q, GraphPattern>, BudgetExceeded> {
    use nrese_sparql_syntax::visit::Node;
    let pays = |side: &crate::plan::Plan, keys: &[Variable]| ctx.pre_aggregation_pays(side, keys);
    let eager = |pattern: &GraphPattern| crate::plan::eager_aggregation_where(pattern, &pays);
    // The first refusal is the query's.
    let refused = Cell::new(None);
    let charge = |bytes: usize| {
        ctx.budget
            .charge(bytes)
            .map_err(|e| refused.set(Some(refused.take().unwrap_or(e))))
            .is_ok()
    };
    type Pass<'p> = &'p dyn Fn(&GraphPattern) -> GraphPattern;
    let passes: [(&'static str, Pass<'_>); 3] = [
        ("join-groups", &crate::plan::rewrite),
        ("eager-aggregation", &eager),
        ("filter-pushdown", &|pattern| {
            pushdown::push_filters(pattern.clone(), &charge, ctx.cancellation.as_ref())
        }),
    ];
    // Whether a pattern with this node in it is one the pass can change, in the passes' order.
    let changes_at: [fn(&GraphPattern) -> bool; 3] = [
        crate::plan::rewrite_changes_at,
        crate::plan::eager_aggregation_changes_at,
        pushdown::changes_at,
    ];
    let shapes = |pattern: &GraphPattern| {
        let mut found = [false; 3];
        pattern.find(&mut |node| {
            if let Node::Pattern(p) = node {
                for (found, changes_at) in found.iter_mut().zip(changes_at) {
                    *found = *found || changes_at(p);
                }
            }
            found.iter().all(|&found| found)
        });
        found
    };
    let mut found = shapes(&pattern);
    for (i, (name, pass)) in passes.into_iter().enumerate() {
        if !found[i] {
            debug_assert!(pass(&pattern) == *pattern, "{name} changes {pattern}");
            continue;
        }
        #[cfg(test)]
        PASSES_RUN.set(PASSES_RUN.get() + 1);
        let rewritten = pass(&pattern);
        if rewritten != *pattern {
            fired.push(name);
            pattern = Cow::Owned(rewritten);
            found = shapes(&pattern);
        }
    }
    refused.take().map_or(Ok(pattern), Err)
}

#[cfg(test)]
thread_local! {
    /// The rewrite passes [`optimise`] ran on this thread.
    static PASSES_RUN: Cell<usize> = const { Cell::new(0) };
    /// The patterns that the index was asked to count on this thread ([`Context::counted`], [`Context::count_ranges`]).
    static INDEX_COUNTS: Cell<usize> = const { Cell::new(0) };
    /// The lists [`Context::overlaps`] read on this thread ([`Context::read_list`]).
    static LIST_READS: Cell<usize> = const { Cell::new(0) };
    /// The column reads [`Context::scan`] made on this thread (its column path).
    static SCAN_READS: Cell<usize> = const { Cell::new(0) };
    /// Whether [`Context::bgp`] hands its planning's reads to its steps ([`reads`]); off,
    /// it drops them once planned, as before the hand-over.
    static HANDOVER: Cell<bool> = const { Cell::new(true) };
    /// Whether [`Context::overlaps`] makes its intersection buffer ([`Context::shared`]).
    static BUFFERS: Cell<bool> = const { Cell::new(true) };
    /// The plannings planned again without the characteristic sets on this thread
    /// ([`Context::with_sets`]).
    static REPLANS: Cell<usize> = const { Cell::new(0) };
    /// Run where an admitted BGP has asked for the statistics ([`Context::with_sets`]), as
    /// part of that call, which builds them or waits for a build: true keeps its answer,
    /// false makes it none (a build that failed or wasn't kept). A test's way to cancel a
    /// query while it asks.
    static STATISTICS_ASKED: RefCell<Option<Box<dyn Fn() -> bool>>> = const { RefCell::new(None) };
    /// Run with each `n` a distinct estimate asks its visitor for ([`Context::distinct`]),
    /// before the answer (`0`: whether the query has stopped). A test's way to cancel a
    /// query while it estimates, and to see what is asked after.
    static DISTINCT_ASKED: RefCell<Option<DistinctAsked>> = const { RefCell::new(None) };
}

/// What [`DISTINCT_ASKED`] runs.
#[cfg(test)]
type DistinctAsked = Box<dyn Fn(u64)>;

/// One more pattern that the index was asked to count ([`Context::counted`], [`INDEX_COUNTS`]).
#[cfg(test)]
fn index_asked() {
    INDEX_COUNTS.set(INDEX_COUNTS.get() + 1);
}

/// The lists read on this thread so far ([`LIST_READS`]).
#[cfg(test)]
fn list_reads() -> usize {
    LIST_READS.get()
}

/// A description of the first part of `pattern` the executor doesn't implement.
fn unsupported_part(pattern: &GraphPattern) -> Option<String> {
    if supported(pattern) {
        return None;
    }
    let refused = pattern.find_local(|node| match node {
        nrese_sparql_syntax::visit::Node::Expression(expr) => pattern::refused_as_written(expr),
        nrese_sparql_syntax::visit::Node::Pattern(_) => None,
    });
    if let Some(refused) = refused {
        return Some(format!("a REGEX or REPLACE whose pattern {refused}"));
    }
    let text = pattern.to_string();
    Some(format!(
        "the pattern {}",
        text.chars().take(200).collect::<String>()
    ))
}

/// A CONSTRUCT template's term against the solution columns; template blank nodes are
/// numbered by label (`labels`).
fn resolve_template(
    term: &TermPattern,
    solutions: &Solutions,
    labels: &mut Vec<String>,
) -> TemplateTerm {
    match term {
        TermPattern::NamedNode(n) => TemplateTerm::Constant(n.clone().into()),
        TermPattern::Literal(l) => TemplateTerm::Constant(l.clone().into()),
        TermPattern::BlankNode(b) => {
            let label = b.as_str().to_owned();
            let index = labels.iter().position(|l| *l == label).unwrap_or_else(|| {
                labels.push(label);
                labels.len() - 1
            });
            TemplateTerm::Fresh(index)
        }
        TermPattern::Variable(v) => solutions
            .column(v)
            .map_or(TemplateTerm::Unbound, TemplateTerm::Column),
        TermPattern::Triple(t) => {
            let predicate = match &t.predicate {
                NamedNodePattern::NamedNode(n) => TemplateTerm::Constant(n.clone().into()),
                NamedNodePattern::Variable(v) => solutions
                    .column(v)
                    .map_or(TemplateTerm::Unbound, TemplateTerm::Column),
            };
            TemplateTerm::Triple(Box::new([
                resolve_template(&t.subject, solutions, labels),
                predicate,
                resolve_template(&t.object, solutions, labels),
            ]))
        }
    }
}

/// A position of a CONSTRUCT template, resolved against the solution columns.
enum TemplateTerm {
    /// A triple term of the template, its parts resolved.
    Triple(Box<[TemplateTerm; 3]>),
    Constant(Term),
    Column(usize),
    /// A variable the solutions don't bind: the template triple never applies.
    Unbound,
    /// The template's n-th blank node label: a fresh blank node per solution.
    Fresh(usize),
}

/// The triples of `template` instantiated with every solution (SPARQL 1.1 §16.2): template
/// blank nodes are fresh per solution, triples with an unbound or ill-placed term (a
/// literal subject, a non-IRI predicate) are skipped, and repeated triples without blank
/// nodes are emitted once (the memory of emitted triples is bounded). A template triple term
/// is built by `evaluator` ([`Evaluator::triple`]): past the ceiling, its refusal is
/// recorded there, and `check` gives it.
fn construct<'a>(
    snapshot: &'a Snapshot,
    budget: &'a Budget,
    evaluator: &'a Evaluator,
    computed: Vec<Term>,
    solutions: Solutions,
    template: &[TriplePattern],
    check: impl Fn() -> NativeResult<()> + 'a,
) -> impl Iterator<Item = NativeResult<nrese_rdf::Triple>> + 'a {
    #[cfg(test)]
    graph_tests::checkpoint();
    let mut labels: Vec<String> = Vec::new();
    let mut resolve = |term: &TermPattern| resolve_template(term, &solutions, &mut labels);
    let resolved: Vec<[TemplateTerm; 3]> = template
        .iter()
        .map(|t| {
            let predicate = match &t.predicate {
                NamedNodePattern::NamedNode(n) => TemplateTerm::Constant(n.clone().into()),
                NamedNodePattern::Variable(v) => solutions
                    .column(v)
                    .map_or(TemplateTerm::Unbound, TemplateTerm::Column),
            };
            [resolve(&t.subject), predicate, resolve(&t.object)]
        })
        .collect();
    let fresh_count = labels.len();
    let table = solutions.table;
    let mut emitted: HashSet<nrese_rdf::Triple> = HashSet::new();
    // The copies `emitted` keeps, each charged before it is kept, one at a time through a
    // grant: one thread, beside the caller's grant for the triples (half the spare each).
    let mut held = Grant::with_workers(budget, 2);
    // A triple at a time, however many the template has: the next is the template's
    // `index`-th triple of row `row`, with the row's fresh blank nodes.
    let (mut row, mut index) = (0, 0);
    let mut fresh: Vec<nrese_rdf::BlankNode> = Vec::new();
    // One check more at the end, of the refusal alone: a term past the ceiling in the last
    // rows, after the last periodic check. Cancellation is the periodic checks' alone.
    let mut last_check = true;
    std::iter::from_fn(move || {
        loop {
            if row >= table.len() {
                let refused = std::mem::take(&mut last_check).then(|| evaluator.refusal());
                return refused
                    .flatten()
                    .map(|refused| Err(QueryEvaluationError::from(refused).into()));
            }
            // One check per row, and one per 256 entries of a wide template; an error
            // ends the iteration.
            if index % 256 == 0
                && let Err(error) = check()
            {
                (row, last_check) = (table.len(), false);
                return Some(Err(error));
            }
            if index == 0 {
                fresh = (0..fresh_count)
                    .map(|_| nrese_rdf::BlankNode::default())
                    .collect();
            }
            let Some([s, p, o]) = resolved.get(index) else {
                (row, index) = (row + 1, 0);
                continue;
            };
            index += 1;
            fn template_value(
                term: &TemplateTerm,
                column: &dyn Fn(usize) -> Option<Term>,
                fresh: &[nrese_rdf::BlankNode],
                evaluator: &Evaluator,
            ) -> Option<Term> {
                let value = |term| template_value(term, column, fresh, evaluator);
                match term {
                    TemplateTerm::Constant(term) => Some(term.clone()),
                    TemplateTerm::Column(c) => column(*c),
                    TemplateTerm::Unbound => None,
                    TemplateTerm::Fresh(i) => Some(fresh[*i].clone().into()),
                    TemplateTerm::Triple(parts) => {
                        let subject = match value(&parts[0])? {
                            Term::NamedNode(n) => nrese_rdf::NamedOrBlankNode::from(n),
                            Term::BlankNode(b) => b.into(),
                            Term::Literal(_) | Term::Triple(_) => return None,
                        };
                        let Term::NamedNode(predicate) = value(&parts[1])? else {
                            return None;
                        };
                        // Past the ceiling, never built: the request's refusal.
                        evaluator.triple(subject, predicate, value(&parts[2])?)
                    }
                }
            }
            let current = row;
            let column = |c: usize| decode(snapshot, &computed, table.get(current, c));
            let value = |term: &TemplateTerm| template_value(term, &column, &fresh, evaluator);
            let subject = match value(s) {
                Some(Term::NamedNode(n)) => nrese_rdf::NamedOrBlankNode::from(n),
                Some(Term::BlankNode(b)) => nrese_rdf::NamedOrBlankNode::from(b),
                _ => continue,
            };
            let Some(Term::NamedNode(predicate)) = value(p) else {
                continue;
            };
            let Some(object) = value(o) else {
                continue;
            };
            let triple = nrese_rdf::Triple::new(subject, predicate, object);
            if !triple.subject.is_blank_node() && !triple.object.is_blank_node() {
                // The copy kept to emit it once, charged first (its slot counted twice:
                // the set doubles).
                let copy = triple_heap(&triple)
                    .saturating_add(2 * std::mem::size_of::<nrese_rdf::Triple>());
                if let Err(refused) = held.take(copy) {
                    (row, last_check) = (table.len(), false);
                    return Some(Err(QueryEvaluationError::MemoryLimit(refused).into()));
                }
                if !emitted.insert(triple.clone()) {
                    held.give_back(copy);
                    continue;
                }
                if emitted.len() > 1024 * 1024 {
                    emitted = HashSet::new();
                    held.trim();
                }
            }
            return Some(Ok(triple));
        }
    })
}

/// The bytes of a triple's terms' strings.
fn triple_heap(triple: &nrese_rdf::Triple) -> usize {
    let subject = match &triple.subject {
        nrese_rdf::NamedOrBlankNode::NamedNode(n) => n.as_str().len(),
        nrese_rdf::NamedOrBlankNode::BlankNode(b) => b.as_str().len(),
    };
    subject
        .saturating_add(triple.predicate.as_str().len())
        .saturating_add(crate::cache::term_heap(&triple.object))
}

/// What a constructed triple holds once kept ([`run`]): its strings, and its slot with the
/// list's room for it counted at its most (a list doubles). The copy [`construct`] keeps to
/// emit repeated triples once is charged there.
fn triple_bytes(triple: &nrese_rdf::Triple) -> usize {
    triple_heap(triple).saturating_add(2 * std::mem::size_of::<nrese_rdf::Triple>())
}

fn decode(snapshot: &Snapshot, computed: &[Term], id: u64) -> Option<Term> {
    if id == UNDEF {
        return None;
    }
    match computed_index(id) {
        Some(index) => computed.get(index as usize).cloned(),
        None => snapshot.decode(TermId::from_raw(id)),
    }
}

/// The query's own dataset (`FROM`, `FROM NAMED`), if it names one.
fn query_dataset(query: &Query) -> Option<&nrese_sparql_syntax::algebra::QueryDataset> {
    let (Query::Select { dataset, .. }
    | Query::Ask { dataset, .. }
    | Query::Construct { dataset, .. }
    | Query::Describe { dataset, .. }) = query;
    dataset.as_ref()
}

/// The query's `BASE`, against which `IRI()` resolves relative IRIs.
fn query_base(query: &Query) -> Option<&nrese_rdf::Iri<String>> {
    let (Query::Select { base_iri, .. }
    | Query::Ask { base_iri, .. }
    | Query::Construct { base_iri, .. }
    | Query::Describe { base_iri, .. }) = query;
    base_iri.as_ref()
}

/// True if [`evaluate`] handles `query` (barring runtime fallbacks).
pub(crate) fn query_supported(query: &Query) -> bool {
    match query {
        Query::Select { pattern, .. }
        | Query::Ask { pattern, .. }
        | Query::Describe { pattern, .. } => supported_rewritten(pattern),
        Query::Construct {
            template, pattern, ..
        } => supported_rewritten(pattern) && template.iter().all(supported_template_triple),
    }
}

/// [`supported`] for the pattern as it runs, triple-term patterns rewritten.
fn supported_rewritten(pattern: &GraphPattern) -> bool {
    if triple_terms::has_open(pattern) {
        supported(&triple_terms::rewrite(pattern))
    } else {
        supported(pattern)
    }
}

/// A template's triple: any term, triple terms with variables included.
fn supported_template_triple(triple: &TriplePattern) -> bool {
    fn term(t: &TermPattern) -> bool {
        match t {
            TermPattern::Triple(t) => term(&t.subject) && term(&t.object),
            _ => true,
        }
    }
    term(&triple.subject) && term(&triple.object)
}

/// True if the native executor supports every operator in `pattern`.
pub(crate) fn supported(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Bgp { patterns } => patterns.iter().all(supported_triple),
        GraphPattern::Graph { inner, .. } => supported(inner),
        // The block runs at the endpoint.
        GraphPattern::Service { .. } => true,
        GraphPattern::Path {
            subject, object, ..
        } => supported_term(subject) && supported_term(object),
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            inputs.iter().all(supported)
        }
        GraphPattern::Minus { left, right } => supported(left) && supported(right),
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            let mut outer = Vec::new();
            bound_variables(left, &mut outer);
            bound_variables(right, &mut outer);
            supported(left)
                && supported(right)
                && expression
                    .as_ref()
                    .is_none_or(|e| exists::supported_expression(e, &outer))
        }
        GraphPattern::Filter { expr, inner } => {
            let mut outer = Vec::new();
            bound_variables(inner, &mut outer);
            supported(inner) && exists::supported_expression(expr, &outer)
        }
        // Each binding over the inner pattern's variables and the bindings before it.
        GraphPattern::Extend { inner, bindings } => {
            let mut outer = Vec::new();
            bound_variables(inner, &mut outer);
            supported(inner)
                && bindings.iter().all(|(variable, expression)| {
                    let supported = exists::supported_expression(expression, &outer);
                    outer.push(variable.clone());
                    supported
                })
        }
        GraphPattern::Values { .. } => true,
        GraphPattern::OrderBy { inner, expression } => {
            // A key without an `EXISTS` is decided by the first look: nothing is copied for it.
            supported(inner)
                && expression.iter().all(|key| {
                    let e = key.expression();
                    expr::supported(e) || exists::supported_expression(e, &[])
                })
        }
        GraphPattern::Project { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. } => supported(inner),
        GraphPattern::Lateral { left, right } => supported(left) && supported(right),
        GraphPattern::Group {
            inner, aggregates, ..
        } => {
            supported(inner)
                && aggregates.iter().all(|(_, aggregate)| match aggregate {
                    AggregateExpression::CountSolutions { .. } => true,
                    AggregateExpression::FunctionCall { name, expr, .. } => {
                        expr::supported(expr)
                            && matches!(
                                name,
                                AggregateFunction::Count
                                    | AggregateFunction::Sum
                                    | AggregateFunction::Avg
                                    | AggregateFunction::Min
                                    | AggregateFunction::Max
                                    | AggregateFunction::Sample
                                    | AggregateFunction::GroupConcat { .. }
                            )
                    }
                })
        }
    }
}

/// True if `GRAPH ?graph { pattern }` can be evaluated once for all graphs, every triple
/// pattern binding `?graph` from its scan: every row of every part then comes from triple
/// patterns, so rows of different graphs never meet, and the pattern holds nothing but
/// triple patterns and the operators that join them on `?graph` like on any variable.
///
/// Anything else is evaluated graph by graph: a part whose row comes from no scan (VALUES,
/// an empty group, BIND alone, at any depth: one row for all graphs), a property path (followed within one graph), a GeoSPARQL relation
/// computed from geometries (`spatial`: within one graph's geometries), a subquery or a
/// nested GRAPH (their `?graph` is another variable), MINUS (the shared `?graph` would make
/// rows with no other common variable remove each other), a BIND to `?graph` itself, and
/// an OPTIONAL, FILTER or BIND that names `?graph` where the rows before it may lack it.
fn scans_everywhere(pattern: &GraphPattern, graph: &Variable, spatial: bool) -> bool {
    fn only_scans(pattern: &GraphPattern, graph: &Variable, spatial: bool) -> bool {
        match pattern {
            GraphPattern::Bgp { patterns } => {
                !patterns.is_empty() && (!spatial || !patterns.iter().any(spatial::is_spatial))
            }
            GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
                inputs.iter().all(|input| only_scans(input, graph, spatial))
            }
            // Inside the GRAPH, `?graph` is free (§18.6): an OPTIONAL that names it, or an
            // expression that reads it, gives the same rows once for all graphs only where
            // the rows it extends or tests bind `?graph` already.
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => {
                let held = binds(left, graph);
                let mut named = Vec::new();
                bound_variables(right, &mut named);
                only_scans(left, graph, spatial)
                    && only_scans(right, graph, spatial)
                    && (held || !named.contains(graph))
                    && expression
                        .as_ref()
                        .is_none_or(|e| filter(e, graph, spatial) && (held || !reads(e, graph)))
            }
            GraphPattern::Filter { inner, expr } => {
                only_scans(inner, graph, spatial)
                    && filter(expr, graph, spatial)
                    && (binds(inner, graph) || !reads(expr, graph))
            }
            GraphPattern::Extend { inner, bindings } => {
                only_scans(inner, graph, spatial)
                    && bindings.iter().all(|(variable, expression)| {
                        variable != graph
                            && filter(expression, graph, spatial)
                            && (binds(inner, graph) || !reads(expression, graph))
                    })
            }
            _ => false,
        }
    }
    // `EXISTS` is a join on the shared variables, `?graph` among them.
    fn filter(expression: &Expression, graph: &Variable, spatial: bool) -> bool {
        match expression {
            Expression::And(a, b) => filter(a, graph, spatial) && filter(b, graph, spatial),
            Expression::Exists(pattern) => only_scans(pattern, graph, spatial),
            Expression::Not(inner) if matches!(**inner, Expression::Exists(_)) => {
                filter(inner, graph, spatial)
            }
            // An `EXISTS` anywhere else is not a join.
            other => !pushdown::per_solution(other) || !contains_any_exists(other),
        }
    }
    // Whether every row of `pattern` binds `?graph` from data.
    fn binds(pattern: &GraphPattern, graph: &Variable) -> bool {
        pushdown::certain(pattern).contains(graph)
    }
    fn reads(expression: &Expression, graph: &Variable) -> bool {
        exists::deep_variables(expression).contains(graph)
    }
    only_scans(pattern, graph, spatial)
}

/// True if `expression` holds an `EXISTS` at any depth.
fn contains_any_exists(expression: &Expression) -> bool {
    use nrese_sparql_syntax::visit::Node;
    expression.find(&mut |node| matches!(node, Node::Expression(Expression::Exists(_))))
}

fn supported_term(term: &TermPattern) -> bool {
    matches!(
        term,
        TermPattern::NamedNode(_)
            | TermPattern::BlankNode(_)
            | TermPattern::Literal(_)
            | TermPattern::Variable(_)
    )
}

fn supported_triple(triple: &TriplePattern) -> bool {
    let term = |t: &TermPattern| match t {
        // Ground triple terms are constants; others are rewritten first (`triple_terms`).
        TermPattern::Triple(t) => triple_terms::ground(t),
        _ => true,
    };
    term(&triple.subject) && term(&triple.object)
}

/// `v`'s place in `vars`, added at the end if it isn't there.
fn variable_index(vars: &mut Vec<Variable>, v: Variable) -> usize {
    vars.iter().position(|x| *x == v).unwrap_or_else(|| {
        vars.push(v);
        vars.len() - 1
    })
}

/// EXPLAIN's estimate of the rows `expression` keeps of `rows` ([`pushdown::selectivity`]).
fn filtered(rows: usize, expression: &Expression) -> Option<u64> {
    Some((rows as f64 * pushdown::selectivity(expression)).round() as u64)
}

/// A property path pattern, with the filter directly on it, if any.
struct PathPattern<'q> {
    subject: &'q TermPattern,
    path: &'q nrese_sparql_syntax::algebra::PropertyPathExpression,
    object: &'q TermPattern,
    filter: Option<&'q Expression>,
}

/// `pattern` as a path, alone or under a filter that needs no join (no `EXISTS`).
fn as_path(pattern: &GraphPattern) -> Option<PathPattern<'_>> {
    let (pattern, filter) = match pattern {
        GraphPattern::Filter { expr, inner } if !contains_any_exists(expr) => {
            (&**inner, Some(expr))
        }
        other => (other, None),
    };
    match pattern {
        GraphPattern::Path {
            subject,
            path,
            object,
        } => Some(PathPattern {
            subject,
            path,
            object,
            filter,
        }),
        _ => None,
    }
}

/// Whether `pattern` is a join with a SERVICE, or the OPTIONAL of one.
fn with_service(pattern: &GraphPattern) -> bool {
    let service = |p: &GraphPattern| matches!(p, GraphPattern::Service { .. });
    match pattern {
        GraphPattern::Join { inputs } => inputs.iter().any(service),
        GraphPattern::LeftJoin { right, .. } => service(right),
        _ => false,
    }
}

/// The variables in scope of `pattern`: not what a run of BINDs makes for itself alone.
fn bound_variables(pattern: &GraphPattern, out: &mut Vec<Variable>) {
    pattern.on_in_scope_variable(|v| {
        if !out.contains(v) && !substitute::compares(v) {
            out.push(v.clone());
        }
    });
}

/// No rows, with a column for each of `vars` but `private`. Past 32 names they are looked up in a set:
/// hashing fewer costs more than looking through them.
fn none_over(vars: impl IntoIterator<Item = Variable>, private: &[Variable]) -> Solutions {
    let (mut out, mut seen) = (Vec::<Variable>::new(), HashSet::new());
    for v in vars {
        let many = out.len() >= 32;
        if many && seen.is_empty() {
            seen.extend(out.iter().cloned());
        }
        let known = if many {
            seen.contains(&v)
        } else {
            out.contains(&v)
        };
        if !known && !private.contains(&v) {
            seen.extend(many.then(|| v.clone()));
            out.push(v);
        }
    }
    Solutions {
        table: IdTable::new(out.len()),
        vars: out,
        ordered: false,
    }
}

/// `pattern` under its `conditions`: one filter over their balanced conjunction (ADR-0012).
fn one_filter(pattern: GraphPattern, conditions: Vec<Expression>) -> GraphPattern {
    match Expression::balanced(conditions, Expression::And) {
        Some(expr) => GraphPattern::Filter {
            expr,
            inner: Box::new(pattern),
        },
        None => pattern,
    }
}

fn expression_variables(expression: &Expression) -> Vec<Variable> {
    let mut out = Vec::new();
    fn walk(e: &Expression, out: &mut Vec<Variable>) {
        match e {
            Expression::Variable(v) | Expression::Bound(v) => out.push(v.clone()),
            Expression::Or(a, b)
            | Expression::And(a, b)
            | Expression::Equal(a, b)
            | Expression::SameTerm(a, b)
            | Expression::Greater(a, b)
            | Expression::GreaterOrEqual(a, b)
            | Expression::Less(a, b)
            | Expression::LessOrEqual(a, b)
            | Expression::Add(a, b)
            | Expression::Subtract(a, b)
            | Expression::Multiply(a, b)
            | Expression::Divide(a, b) => {
                walk(a, out);
                walk(b, out);
            }
            Expression::In(a, list) => {
                walk(a, out);
                list.iter().for_each(|e| walk(e, out));
            }
            Expression::Not(a) | Expression::UnaryPlus(a) | Expression::UnaryMinus(a) => {
                walk(a, out)
            }
            Expression::If(a, b, c) => {
                walk(a, out);
                walk(b, out);
                walk(c, out);
            }
            Expression::Coalesce(list) | Expression::FunctionCall(_, list) => {
                list.iter().for_each(|e| walk(e, out));
            }
            _ => {}
        }
    }
    walk(expression, &mut out);
    out
}

/// Solutions: a table whose column `i` binds variable `vars[i]`. `ordered` marks a row
/// order that matters (from ORDER BY): operators then keep it, so a
/// sorted subquery stays sorted through the joins above it.
#[derive(Default)]
struct Solutions {
    vars: Vec<Variable>,
    table: IdTable,
    ordered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Alias {
    id: u64,
    /// Registration order for a computed ID. Stored aliases use zero.
    registered: usize,
}

impl Solutions {
    fn column(&self, variable: &Variable) -> Option<usize> {
        self.vars.iter().position(|v| v == variable)
    }
}

/// Whether the request is stopped, cancelled or past its time: what a loop over a query's parts asks
/// at each step, as a query may be long. What the loop then leaves unfinished is never used: the
/// query ends with [`Context::check`]'s error, or [`crate::Resources::check`]'s.
#[cfg_attr(test, track_caller)]
fn stopped(stop: Option<&CancellationToken>) -> bool {
    #[cfg(test)]
    stop_tests::asked();
    stop.is_some_and(CancellationToken::is_cancelled)
}

struct Context<'a> {
    /// The snapshot read; owned when it reads equality classes canonically
    /// ([`QueryOptions::equality_canonical`], [`Context::late_expansion`]).
    snapshot: Cow<'a, Snapshot>,
    /// Which statements the query reads (asserted, inferred or both).
    model: ReadModel,
    /// Alias IRIs that stand for blank nodes put into a pattern ([`substitute`]).
    aliases: RefCell<HashMap<String, Alias>>,
    alias_mark: Cell<usize>,
    /// An alias reservation refused; checked before any answer is delivered.
    aliases_refused: Cell<Option<nrese_exec::BudgetExceeded>>,
    /// A room question ([`Self::max_rows`]) found the process's limit unread: a join its
    /// row limit stopped is refused for that, whatever a later reading finds.
    room_unread: Cell<bool>,
    evaluator: Evaluator,
    computed: RefCell<Vec<Term>>,
    computed_ids: RefCell<HashMap<Term, u64>>,
    /// Stored terms decoded once, charged to `budget` while kept ([`decode_cache`]).
    decoded: RefCell<decode_cache::DecodeCache>,
    /// The distinct counts this query's planning asked for ([`Self::distinct`]), per pattern
    /// and order, charged to `budget` and freed with the query: a pattern planned again (an
    /// EXISTS per outer key) walks once, though a view keeps nothing beyond the query.
    distinct_counts: RefCell<ChargedMap<(QuadPattern, Permutation), Option<u64>>>,
    /// The patterns counted last, each with its count ([`Self::counted`]): of one size, so not charged.
    counts: RefCell<Vec<(QuadPattern, u64)>>,
    /// Stored terms decoded for expressions, orders and aggregates (EXPLAIN's `decoded`;
    /// the output's aren't counted).
    decodes: AtomicU64,
    /// Per aggregate argument, the variable it reads and id: its number for SUM and AVG
    /// ([`Context::numeric_pass`]), kept for the whole evaluation. Keyed by the expression
    /// itself, not its address: patterns made during the evaluation (substituted
    /// subqueries) come and go, and a freed address may hold another expression next.
    numbers: RefCell<Numbers>,
    /// The numbers remembered since each open save point, innermost last ([`Self::save`]).
    since: RefCell<Vec<Remembered>>,
    /// Table charges detached from reservations while an attempt can be retried.
    /// Tables abandoned on an error drop before a restore releases their charge.
    table_charges: Cell<Option<usize>>,
    /// The table ledger went below zero: the query fails ([`Self::check`]).
    tables_unbalanced: Cell<bool>,
    cancellation: Option<CancellationToken>,
    budget: Arc<Budget>,
    /// What the context keeps to the query's end, charged to `budget`: its computed terms
    /// ([`Self::id`]) and remembered numbers ([`Self::keep`]); what an attempt adds to it is
    /// let go by a restore ([`Self::save`]).
    kept: RefCell<Reservation>,
    /// The request's envelope: what a part of the evaluation keeps beyond it (the spatial
    /// index) draws from it ([`spatial`]).
    memory: nrese_exec::Envelope,
    /// The operators run so far, for EXPLAIN; `None` when not explaining.
    trace: Option<RefCell<Vec<PlanStep>>>,
    /// Nesting depth of the operator being evaluated (for the trace).
    depth: Cell<usize>,
    /// The seeks of the last index nested-loop join, for EXPLAIN ([`Probe`]).
    probed: Cell<nrese_engine::SeekStats>,
    /// A LIMIT for the next basic graph pattern, BIND or UNION: any this many of its rows will do
    /// ([`Context::eval_limited`]). Taken by the pattern, so nothing nested sees it.
    limit: Cell<Option<usize>>,
    /// Whether the first solution of the next pattern evaluated is enough, as of a `Slice` of it:
    /// an ASK's root ([`native_pattern`]). Taken where it is evaluated or found in the cache
    /// ([`Context::eval_cached`]), so nothing nested sees it.
    first: Cell<bool>,
    /// The graph that triple patterns match in (`GRAPH`).
    graph: RefCell<GraphScope>,
    /// How many `EXISTS` around this one test their rows in two parts, and whether one was too deep for it.
    parted: Cell<usize>,
    too_deep: Cell<bool>,
    /// [`QueryOptions::as_written`].
    as_written: bool,
    /// Whether the request asks for that itself, not the query by a search it may hold.
    asked_as_written: bool,
    /// Whether the query's pattern draws a value anywhere ([`pushdown::draw`]), found by one
    /// walk where its mode is decided; `true` for a context made without a query, whose
    /// places then walk their part ([`Self::draws_in`]).
    draws: bool,
    /// Whether the query's pattern calls an endpoint without `SILENT` anywhere, found once
    /// where its mode is decided: every fold of a join's inputs then keeps their written order
    /// ([`Context::fold_inputs`]), so that no reordered rows leave such a call unmade.
    calls_required: bool,
    /// Whether a LIMIT leaves the query's BINDs and UNIONs whole ([`sideways::calls`],
    /// [`Context::few_of`]): where it calls an endpoint, so that each call is made as without the
    /// LIMIT, or an OPTIONAL holds a vector search beside other patterns, which gets its rows from
    /// them only where the rows before may lack a variable they share, as a UNION's arms may.
    reads_whole: bool,
    /// [`QueryOptions::cross_chunk_rows`].
    cross_chunk_rows: usize,
    /// [`QueryOptions::stream_rows`].
    stream_rows: Option<usize>,
    /// [`QueryOptions::index_joins`].
    index_joins: Option<bool>,
    /// The candidates its searches for a join order may still estimate ([`plan::within`]).
    effort: Cell<usize>,
    /// With a dataset of several default graphs (`FROM <a> FROM <b>`), the graphs whose
    /// merge the default graph is; the scope is then [`GraphScope::Union`].
    merge_set: Option<crate::dataset::GraphSet>,
    /// The graphs `GRAPH` may name, if the dataset lists them (`FROM NAMED`).
    named: Option<Vec<TermId>>,
    /// Whether `GRAPH` with another store's name for the default graph reads the store's
    /// default graph ([`crate::dataset::ResolvedDataset::store_default`]): not for a reader
    /// who may not read it.
    store_default: bool,
    /// Numbers the columns the executor adds for itself ([`exists`]).
    synthetic: Cell<usize>,
    /// [`QueryOptions::services`].
    services: Option<crate::Services>,
    /// Whether `SERVICE` is refused to the requester ([`crate::GraphAccess::service`]).
    service_denied: bool,
    /// [`QueryOptions::equality_closed`].
    equality_closed: bool,
    /// The identities' representatives this query joins on, found at their first use
    /// ([`Context::representatives`]).
    representatives: equality::Found,
    /// The equality classes to expand after joins over canonical reads (stage C,
    /// [`Context::late_expansion`]); `None` where reads expand them, or don't need to.
    late: Option<Arc<nrese_engine::EqualityClasses>>,
    /// Canonical answers, where they apply to this query: the classes its terms stand for
    /// ([`canonical`]). Decided once, for the whole query; `None` evaluates as without.
    canonical: Option<canonical::Names>,
    /// Canonical answers' view refused by this query's budget too: the query's error
    /// ([`canonical`]).
    canonical_refused: Option<nrese_exec::BudgetExceeded>,
    /// The reader's state refused by this query's budget ([`Snapshot::reading_within`]): the
    /// query's error at its first check.
    reads_refused: Option<nrese_exec::BudgetExceeded>,
    /// Whether GeoSPARQL relations in triple patterns are computed from geometries too
    /// (the query-rewrite extension; not [`QueryOptions::geosparql_stated_only`]).
    spatial_rewrite: bool,
    /// The result cache and this context's part of its keys ([`cached`]); `None` without
    /// one.
    cache: Option<Arc<cached::CacheScope>>,
    /// The name to pin the next part evaluated under: the query's whole pattern
    /// ([`Context::eval_root`]).
    pin: RefCell<Option<crate::cache::PinRequest>>,
    /// [`QueryOptions::search_scope`]: what the searches rank and select among, chosen once
    /// per search before its scan ([`search::SearchIn`]).
    search_scope: crate::SearchScope,
    /// EXPLAIN: the trace line of the basic graph pattern [`Self::eval`] is evaluating, until
    /// its planning ([`Self::bgp`]) gives it the estimate its steps have.
    bgp_line: Cell<Option<usize>>,
}

/// The active graph of triple patterns.
#[derive(Clone, Debug)]
enum GraphScope {
    Default,
    /// The default graph as the merge of all graphs
    /// ([`QueryOptions::union_default_graph`]): every statement once.
    Union,
    Named(TermId),
    /// `GRAPH ?g`: any named graph, bound to the variable.
    Variable(Variable),
    /// `GRAPH <g>` for a graph the store doesn't know: nothing matches.
    Missing,
}

/// Tables charged to a query's budget ([`Context::reshaped`]).
trait Charged {
    fn charged(&self) -> usize;
}

impl Charged for Solutions {
    fn charged(&self) -> usize {
        self.table.memory_bytes()
    }
}

impl Charged for Vec<Solutions> {
    fn charged(&self) -> usize {
        self.iter().map(Charged::charged).sum()
    }
}

impl<A: Charged, B: Charged> Charged for (A, B) {
    fn charged(&self) -> usize {
        self.0.charged() + self.1.charged()
    }
}

/// What [`IdTable::concat`] of `parts`' tables allocates beyond them.
fn concat_growth(parts: &[Solutions]) -> usize {
    IdTable::concat_growth(parts.iter().map(|p| &p.table))
}

/// What a context holds of its own before it evaluates anything (its reader's state,
/// [`Snapshot::reading_within`]): tests that count a query's charges exactly add it.
#[cfg(test)]
pub(crate) fn own_bytes(snapshot: &Snapshot) -> usize {
    let mut options = QueryOptions::default();
    options.resources.memory = nrese_exec::Envelope::unlimited();
    let memory = options.resources.memory.clone();
    let _context = Context::new(snapshot, &options, None, None);
    memory.used()
}

impl<'a> Context<'a> {
    /// Whether `triple` is a GeoSPARQL relation computed from geometries
    /// ([`spatial`]): not when only stated relations are read.
    fn is_spatial(&self, triple: &TriplePattern) -> bool {
        self.spatial_rewrite && spatial::is_spatial(triple)
    }

    /// [`spatial::split`], when relations are computed from geometries.
    #[allow(clippy::type_complexity)]
    fn spatial_split(
        &self,
        triples: &[TriplePattern],
    ) -> Option<(Vec<TriplePattern>, Vec<TriplePattern>, Vec<TriplePattern>)> {
        if self.spatial_rewrite {
            spatial::split(triples)
        } else {
            None
        }
    }

    /// The context for `query`, in the mode it is evaluated in ([`search::as_written`]).
    fn for_query(snapshot: &'a Snapshot, query: &Query, options: &QueryOptions) -> Self {
        let pattern = pattern_and_form(query).0;
        let as_written = search::as_written(pattern, options);
        let (dataset, base) = (query_dataset(query), query_base(query));
        let found = sideways::calls(pattern);
        Self::in_mode(snapshot, options, dataset, base, as_written, found)
    }

    /// Whether `part` draws a value: a route that evaluates it more or less often than the
    /// algebra does is taken only where it doesn't. One boolean read for a query that draws
    /// nothing.
    fn draws_in(&self, part: &GraphPattern) -> bool {
        self.draws && part.find(&mut pushdown::draw)
    }

    /// `dataset` is the query's own (`FROM`); the protocol's, in `options`, replaces it.
    #[cfg(test)]
    fn new(
        snapshot: &'a Snapshot,
        options: &QueryOptions,
        dataset: Option<&nrese_sparql_syntax::algebra::QueryDataset>,
        base: Option<&nrese_rdf::Iri<String>>,
    ) -> Self {
        let unread = (false, false, true);
        Self::in_mode(snapshot, options, dataset, base, options.as_written, unread)
    }

    /// [`Self::new`], evaluating as written if `as_written`: decided before the result
    /// cache's scope is, which keys by it.
    /// The answers of [`sideways::calls`] come with it: the context, a large one, is built in place.
    fn in_mode(
        snapshot: &'a Snapshot,
        options: &QueryOptions,
        dataset: Option<&nrese_sparql_syntax::algebra::QueryDataset>,
        base: Option<&nrese_rdf::Iri<String>>,
        as_written: bool,
        (calls_required, reads_whole, draws): (bool, bool, bool),
    ) -> Self {
        use crate::dataset::{DefaultGraph, ResolvedDataset};
        let resolved = ResolvedDataset::resolve(
            snapshot,
            options.union_default_graph,
            options.dataset.as_ref(),
            dataset,
        );
        let resolved = match &options.access {
            Some(access) => resolved.restricted(snapshot, &access.patterns),
            None => resolved,
        };
        let store_default = resolved.store_default;
        let in_scope = resolved.default.canonical_equality_in_scope();
        let (scope, merge_set) = match resolved.default {
            DefaultGraph::Store => (GraphScope::Default, None),
            DefaultGraph::Graph(graph) => (GraphScope::Named(graph), None),
            DefaultGraph::Merge(graphs) => (GraphScope::Union, graphs),
            DefaultGraph::Empty => (GraphScope::Missing, None),
        };
        // What this evaluation holds, counted on its own (what it leaves behind is its
        // result's reservation), drawn from the request's envelope; a canonical view the
        // store's view budget refuses is made on it, for this query.
        let budget = Arc::new(options.resources.memory.part());
        let (canonical, canonical_refused) = match options.equality_canonical && in_scope {
            true => match snapshot.with_canonical_equality_within(&budget) {
                Ok(read) => (
                    canonical::Names::of(&read, options.read_model).map(|names| (names, read)),
                    None,
                ),
                Err(refused) => (None, Some(refused)),
            },
            false => (None, None),
        };
        // What the reads hold while they run (an equality expansion's waiting copies) is
        // charged to the evaluation too; a read it refuses fails the query at its next check
        // ([`Self::check`]), and so does the reader's state refused.
        let unread = match &canonical {
            Some((_, read)) => read,
            None => snapshot,
        };
        let (read, reads_refused) = match unread.reading_within(Arc::clone(&budget)) {
            Ok(read) => (read, None),
            Err(refused) => (unread.clone(), Some(refused)),
        };
        let named = match &canonical {
            // The graphs `FROM NAMED` lists, by the names canonical reads give them.
            Some((names, _)) => resolved.named.map(|graphs| names.graphs(graphs)),
            None => resolved.named,
        };
        let mut ctx = Self {
            merge_set,
            named,
            store_default,
            as_written,
            asked_as_written: options.as_written,
            draws,
            calls_required,
            reads_whole,
            spatial_rewrite: !options.geosparql_stated_only,
            cross_chunk_rows: options.cross_chunk_rows.unwrap_or(CROSS_CHUNK_ROWS).max(1),
            stream_rows: options.stream_rows,
            index_joins: options.index_joins,
            effort: Cell::new(match options.gathered {
                true => plan::GATHERED_EFFORT,
                false => usize::MAX,
            }),
            late: match options.equality_canonical || options.equality_early_expansion {
                true => None,
                false => snapshot.expand_late(options.read_model),
            },
            snapshot: Cow::Owned(read),
            canonical: canonical.map(|(names, _)| names),
            canonical_refused,
            reads_refused,
            model: options.read_model,
            evaluator: Evaluator::with_base(base.cloned()).within(
                Arc::clone(&budget),
                options.resources.cancellation.clone(),
                options.resources.pattern_limits,
            ),
            aliases: RefCell::default(),
            alias_mark: Cell::default(),
            aliases_refused: Cell::new(None),
            room_unread: Cell::new(false),
            computed: RefCell::default(),
            computed_ids: RefCell::default(),
            // One thread fills it, with no sibling grant: the whole spare.
            decoded: RefCell::new(decode_cache::DecodeCache::new(
                &budget,
                DECODE_CACHE_ENTRIES,
                1,
            )),
            distinct_counts: RefCell::new(ChargedMap::new(Arc::clone(&budget))),
            counts: RefCell::default(),
            decodes: AtomicU64::new(0),
            numbers: RefCell::default(),
            since: RefCell::default(),
            table_charges: Cell::default(),
            tables_unbalanced: Cell::default(),
            cancellation: options.resources.cancellation.clone(),
            kept: RefCell::new(Reservation::new(Arc::clone(&budget))),
            budget,
            memory: options.resources.memory.clone(),
            trace: None,
            depth: Cell::new(0),
            probed: Cell::default(),
            limit: Cell::new(None),
            first: Cell::default(),
            graph: RefCell::new(scope),
            parted: Cell::default(),
            too_deep: Cell::default(),
            synthetic: Cell::new(0),
            services: options.services.clone(),
            service_denied: options
                .access
                .as_ref()
                .is_some_and(|access| !access.service),
            equality_closed: options.equality_closed,
            representatives: equality::Found::default(),
            cache: None,
            pin: RefCell::default(),
            search_scope: options.search_scope,
            bgp_line: Cell::new(None),
        };
        if let Some(cache) = &options.result_cache {
            // Besides the context's options, a result depends on the base IRI (`IRI()`)
            // and on the user's access, which may hide inferred statements.
            let fixed = format!("{base:?} {:?}", options.access);
            ctx.cache = Some(ctx.cache_scope(Arc::clone(cache), fixed.into_bytes().into()));
        }
        ctx.evaluator.set_canonical(ctx.canonical.clone());
        ctx
    }

    /// The id of a constant of a pattern: a made constant ([`substitute`]) stands for the
    /// term registered for it, every IRI for itself.
    /// [`Self::lookup_const`], what the snapshot's lookup allocates charged to `held` first
    /// ([`Snapshot::lookup_charged`]).
    fn lookup_const_charged(
        &self,
        term: nrese_rdf::TermRef<'_>,
        held: &mut Reservation<&nrese_exec::Budget>,
    ) -> Result<Option<TermId>, nrese_exec::BudgetExceeded> {
        if let nrese_rdf::TermRef::NamedNode(n) = term
            && internal::is_constant(n.as_str())
        {
            return Ok(self.lookup_const(term));
        }
        self.snapshot
            .lookup_charged(term, |bytes| held.charge(bytes))
    }

    fn lookup_const(&self, term: nrese_rdf::TermRef<'_>) -> Option<TermId> {
        if let nrese_rdf::TermRef::NamedNode(n) = term
            && internal::is_constant(n.as_str())
        {
            return self
                .aliases
                .borrow()
                .get(n.as_str())
                .map(|alias| TermId::from_raw(alias.id));
        }
        self.snapshot.lookup(term)
    }

    /// Retains one typed alias, reserved before either map keeps it. Refusal is sticky,
    /// like a refused read during preparation, and every delivery checks it.
    fn register_alias(&self, alias: &str, id: u64) {
        if self.aliases_refused.get().is_some()
            || self
                .aliases
                .borrow()
                .get(alias)
                .is_some_and(|entry| entry.id == id)
        {
            return;
        }
        if let Some(term) = self.term(id) {
            if let Err(refused) = self.kept.borrow_mut().charge(alias_bytes(alias, &term)) {
                self.aliases_refused.set(Some(refused));
                return;
            }
            let mut registered = 0;
            if computed_index(id).is_some() {
                registered = self.alias_mark.get() + 1;
                self.alias_mark.set(registered);
            }
            self.aliases
                .borrow_mut()
                .insert(alias.to_owned(), Alias { id, registered });
            self.evaluator.register_alias(alias, term);
        }
    }

    /// Records an operator that ran below the current one (EXPLAIN only).
    fn note(
        &self,
        operator: &str,
        detail: String,
        estimated_rows: Option<u64>,
        rows: usize,
        start: Instant,
    ) {
        if let Some(trace) = &self.trace {
            trace.borrow_mut().push(PlanStep {
                depth: self.depth.get(),
                operator: operator.to_owned(),
                detail,
                estimated_rows,
                rows: rows as u64,
                micros: start.elapsed().as_micros() as u64,
                cache: None,
            });
        }
    }

    /// Fails a stopped request's planning at the step that asks ([`stopped`]).
    #[cfg_attr(test, track_caller)]
    fn go_on(&self) -> NativeResult<()> {
        match stopped(self.cancellation.as_ref()) {
            true => Err(QueryEvaluationError::Cancelled.into()),
            false => Ok(()),
        }
    }

    /// Fails a cancelled query, one a read refused memory to: what it read since may be
    /// incomplete ([`Snapshot::reading_within`]), and one that would build something past a limit
    /// ([`Self::built_within`]).
    fn check(&self) -> NativeResult<()> {
        self.built_within()?;
        if self.tables_unbalanced.get() {
            return Err(QueryEvaluationError::Unexpected(
                "a table's charge was released by a save point it was not made in".to_owned(),
            )
            .into());
        }
        if let Some(refused) = self
            .aliases_refused
            .get()
            .or(self.reads_refused)
            .or_else(|| self.snapshot.read_refused())
        {
            return Err(QueryEvaluationError::MemoryLimit(refused).into());
        }
        Ok(self
            .cancellation
            .as_ref()
            .map_or(Ok(()), CancellationToken::check)?)
    }

    /// The query's cancellation, as a column read asks it.
    fn read_stop(&self) -> impl Fn() -> bool + Sync + '_ {
        let token = self.cancellation.as_ref();
        move || token.is_some_and(CancellationToken::is_cancelled)
    }

    /// Fails a request that would build something past a limit ([`Evaluator::refuse`]):
    /// refused whole, before any part of its evaluation is kept or written.
    fn built_within(&self) -> NativeResult<()> {
        match self.evaluator.refusal() {
            Some(refused) => Err(QueryEvaluationError::from(refused).into()),
            None => Ok(()),
        }
    }

    /// One solution without bindings (an empty group's), made as every table is
    /// ([`Self::produced`]): it counts nothing ([`IdTable::memory_bytes`]), so neither making
    /// it nor consuming it touches the budget.
    fn unit(&self) -> NativeResult<Solutions> {
        self.produced(Solutions {
            vars: Vec::new(),
            table: IdTable::from_rows(0, [&[][..]]),
            ordered: false,
        })
    }

    /// Charges a produced table against the query's memory budget. A table that counts
    /// nothing is charged nothing: no call up the budget's levels for it.
    fn produced(&self, solutions: Solutions) -> NativeResult<Solutions> {
        self.check()?;
        let bytes = solutions.table.memory_bytes();
        if bytes > 0 {
            let mut held = Reservation::new(&*self.budget);
            self.charge(&mut held, bytes)?;
            self.transfer_table_charge(held);
        }
        Ok(solutions)
    }

    /// Charges `bytes` of the context's own to `held`. Where they have no room, the cache of decoded
    /// terms lets go and they are charged once more: what is kept for speed doesn't decide whether
    /// the query is answered. The first try records no refusal.
    ///
    /// Beside a join stopped by its row limit ([`Self::more_rows`]) the one place that lets the cache
    /// go, and not for every charge of a query. It doesn't reach an index scan's, those an index join
    /// makes as it reads nor CONSTRUCT's triples; and a late equality expansion ([`late`]), the one
    /// part with a context of its own (an EXISTS and a LATERAL's right side have none), lets go of
    /// its own cache, not of the outer query's. Those meet the cache as it is.
    fn charge(
        &self,
        held: &mut Reservation<impl std::ops::Deref<Target = Budget>>,
        bytes: usize,
    ) -> NativeResult<()> {
        if held.charge_unrecorded(bytes).is_err() {
            return self.charge_without_cache(held, bytes);
        }
        Ok(())
    }

    /// [`Self::charge`]'s second try, kept out of the way of a charge that has room.
    #[cold]
    #[inline(never)]
    fn charge_without_cache(
        &self,
        held: &mut Reservation<impl std::ops::Deref<Target = Budget>>,
        bytes: usize,
    ) -> NativeResult<()> {
        self.let_cache_go();
        held.charge(bytes)
            .map_err(QueryEvaluationError::MemoryLimit)?;
        Ok(())
    }

    /// The most rows a table `width` columns wide may grow to within the remaining budget.
    /// Half of what the bytes would hold: a table that grows reallocates, and a join's
    /// parallel parts are copied into one table, so for a moment the rows exist twice.
    fn max_rows(&self, width: usize) -> usize {
        let Ok(room) = self.budget.room() else {
            self.room_unread.set(true);
            return 0;
        };
        room / (width.max(1) * 8 * 2)
    }

    /// Whether an operator stopped by its row limit of `max_rows` ([`Self::max_rows`]) may make more
    /// on another try: the cache of decoded terms kept some and has let them go, and the limit is
    /// larger without them. Never more than twice in a query, and not for one that is cancelled,
    /// which stops an operator in the same way. The try begins anew: its inputs are whole, and
    /// nothing of the first is kept or recorded.
    fn more_rows(&self, width: usize, max_rows: usize) -> bool {
        self.check().is_ok() && self.let_cache_go() && self.max_rows(width) > max_rows
    }

    /// `join` within the row limit for a table `width` columns wide ([`Self::row_limit`]), once
    /// more where [`Self::more_rows`].
    fn within_rows<T>(
        &self,
        width: usize,
        join: impl Fn(nrese_exec::RowLimit) -> Result<T, JoinStop>,
    ) -> NativeResult<T> {
        loop {
            match join(self.row_limit(width)) {
                Err(JoinStop::Rows(stop)) if self.more_rows(width, stop.max_rows) => {}
                done => return done.map_err(|e| self.join_stopped(e, width)),
            }
        }
    }

    /// Has the cache of decoded terms let go of everything, unless it is in use just now. Whether
    /// it did ([`DecodeCache::give_way`]).
    fn let_cache_go(&self) -> bool {
        let decoded = self.decoded.try_borrow_mut();
        decoded.is_ok_and(|mut decoded| decoded.give_way())
    }

    /// Charges a join's hash table over `rows` build rows (a key, a row number and the
    /// table's slack per row), held while the join runs: released when it drops, on the
    /// join's error path too.
    #[inline]
    fn charge_hash_table(&self, rows: usize) -> NativeResult<Reservation<&Budget>> {
        let mut held = Reservation::new(&*self.budget);
        self.charge(&mut held, rows.saturating_mul(32))?;
        Ok(held)
    }

    /// The row limit of a join: what the budget leaves for a table `width` columns wide,
    /// and the query's cancellation flag, which stops the join at its next row check.
    fn row_limit(&self, width: usize) -> nrese_exec::RowLimit {
        nrese_exec::RowLimit {
            max_rows: self.max_rows(width),
            stop: self.cancellation.as_ref().map(CancellationToken::flag),
        }
    }

    /// The error for an operator that would outgrow the budget.
    ///
    /// Of a join stopped by its row limit of `max_rows`: the query was cancelled,
    /// or the join would outgrow the budget with its `rows` (past `max_rows` where unknown).
    fn too_large(&self, max_rows: usize, rows: Option<usize>, width: usize) -> NativeError {
        if let Err(cancelled) = self.check() {
            return cancelled;
        }
        let rows = rows.unwrap_or(max_rows.saturating_add(1));
        let requested = rows.saturating_mul(width.max(1) * 8);
        // No room because the process's limit can't be read: that, not a full budget, even
        // where a reading since has found it.
        let room = self.budget.room().ok().filter(|_| !self.room_unread.get());
        let Some(room) = room else {
            return QueryEvaluationError::MemoryLimit(BudgetExceeded {
                limit: 0,
                requested,
                used: self.budget.used(),
                shared: true,
                unread: true,
                for_held: false,
                rows: None,
            })
            .into();
        };
        QueryEvaluationError::MemoryLimit(BudgetExceeded {
            limit: self.budget.used().saturating_add(room),
            requested,
            used: self.budget.used(),
            shared: self.budget.bounded_by_shared(),
            unread: false,
            for_held: false,
            rows: Some(nrese_exec::RowsPast {
                rows,
                width,
                room: max_rows,
            }),
        })
        .into()
    }

    /// The error of a stopped join of `width` output columns: its row limit
    /// ([`Self::too_large`]), or an input with more rows than the join's row numbers name.
    fn join_stopped(&self, stop: JoinStop, width: usize) -> NativeError {
        match stop {
            JoinStop::Rows(stop) => self.too_large(stop.max_rows, stop.rows, width),
            JoinStop::TooLarge(limit) => QueryEvaluationError::TooLarge(limit).into(),
        }
    }

    /// Frees a table charged to the query's budget, then releases its charge: the budget
    /// never shows less than the tables hold. A table that counts nothing releases nothing.
    fn consumed(&self, solutions: Solutions) {
        let bytes = solutions.table.memory_bytes();
        drop(solutions);
        if bytes > 0 {
            self.take_table_charge(bytes);
            self.budget.release(bytes);
        }
    }

    /// The charge of a returned table is released by its consumer, or by a restore
    /// if evaluation abandoned the table before it reached a consumer.
    fn returned_table_charge(&self, bytes: usize) {
        if let Some(held) = self.table_charges.get() {
            self.table_charges.set(Some(held + bytes));
        }
    }

    fn take_table_charge(&self, bytes: usize) {
        if let Some(held) = self.table_charges.get() {
            self.table_charges
                .set(Some(self.balanced(held.checked_sub(bytes))));
        }
    }

    /// What a subtraction from the table ledger leaves. Where it would go below zero (a
    /// table charged before the point consumed inside it), the ledger is broken: it gives
    /// back nothing more, and the query fails ([`Self::check`]).
    fn balanced(&self, rest: Option<usize>) -> usize {
        rest.unwrap_or_else(|| {
            self.tables_unbalanced.set(true);
            0
        })
    }

    fn transfer_table_charge(&self, held: Reservation<impl std::ops::Deref<Target = Budget>>) {
        self.returned_table_charge(held.transfer());
    }

    /// A table that `reshape` makes of charged ones, which it takes (filtering in place,
    /// projecting, joining into one): their charge carries over to it, not charged again.
    /// `growth`, the most it allocates beyond what it frees as it goes, is charged first;
    /// once the tables it was made of are gone, it holds the charge of exactly its bytes.
    /// On an error the tables are freed before their charge is released.
    fn reshaped<T: Charged>(
        &self,
        from: T,
        growth: usize,
        reshape: impl FnOnce(T) -> Solutions,
    ) -> NativeResult<Solutions> {
        let bytes = from.charged();
        self.take_table_charge(bytes);
        let mut held = Reservation::adopt(&*self.budget, bytes);
        if let Err(error) = self.charge(&mut held, growth) {
            drop(from);
            return Err(error);
        }
        // Declared after `held`: dropped before it.
        let solutions = reshape(from);
        self.check()?;
        held.resize(solutions.table.memory_bytes())
            .map_err(QueryEvaluationError::MemoryLimit)?;
        self.transfer_table_charge(held);
        Ok(solutions)
    }

    /// A table `make` makes of nothing charged: `bytes`, the most it allocates for the
    /// table, charged first; then the charge of exactly the table's bytes, which it keeps.
    fn made(
        &self,
        bytes: usize,
        make: impl FnOnce() -> NativeResult<Solutions>,
    ) -> NativeResult<Solutions> {
        let mut held = Reservation::new(&*self.budget);
        self.charge(&mut held, bytes)?;
        // Declared after `held`: dropped before it.
        let solutions = make()?;
        self.check()?;
        held.resize(solutions.table.memory_bytes())
            .map_err(QueryEvaluationError::MemoryLimit)?;
        self.transfer_table_charge(held);
        Ok(solutions)
    }

    /// `solutions` (charged) without its last `count` columns ([`Self::with_exists`]'),
    /// their charge released.
    fn drop_added(&self, solutions: Solutions, count: usize) -> NativeResult<Solutions> {
        if count == 0 {
            return Ok(solutions);
        }
        self.reshaped(solutions, 0, |solutions| {
            drop_last_columns(solutions, count)
        })
    }

    fn term(&self, id: u64) -> Option<Term> {
        if id == UNDEF {
            return None;
        }
        if let Some(index) = computed_index(id) {
            return self.computed.borrow().get(index as usize).cloned();
        }
        let mut decoded = self.decoded.borrow_mut();
        if let Some(term) = decoded.get(id) {
            return term.clone();
        }
        self.decodes.fetch_add(1, AtomicOrdering::Relaxed);
        let term = self.snapshot.decode(TermId::from_raw(id));
        // Bounded: a scan over millions of distinct labels must not keep them all; and charged
        // while kept (D16-039).
        decoded.keep(id, &term);
        term
    }

    /// The id of `term`: its stored id if the snapshot knows it, else a computed id, the same
    /// one for equal terms. A term new to the query is charged before it is kept
    /// ([`computed_bytes`]), however many the query's text makes per row; the charge stays
    /// with what the query holds to its end (its result keeps the computed terms).
    fn id(&self, term: &Term) -> NativeResult<u64> {
        if let Some(id) = self.lookup_const(term.as_ref()) {
            return Ok(id.raw());
        }
        let mut ids = self.computed_ids.borrow_mut();
        if let Some(&id) = ids.get(term) {
            return Ok(id);
        }
        self.charge(&mut *self.kept.borrow_mut(), computed_bytes(term))?;
        let mut computed = self.computed.borrow_mut();
        let id = computed_id(computed.len() as u64);
        computed.push(term.clone());
        ids.insert(term.clone(), id);
        Ok(id)
    }

    /// A save point: what the context keeps to the query's end as it stands now, for an
    /// attempt that may be undone. It covers the terms made new to the query ([`Self::id`]),
    /// the numbers remembered ([`Self::numeric_pass`]) and both their charges. Closed by
    /// [`Self::keep`] (what the attempt added stays) or [`Self::restore`], which is total:
    /// terms, computed alias registrations, remembered numbers and their charges go.
    /// A refused alias is forgotten, and the decode cache gives up any speculative growth.
    /// Tables and results must drop before restoring, since their IDs may be reused.
    /// Restore refunds only detached charges for the tables made since the point.
    /// Points close innermost first. A kept point hands its numbers to its parent.
    /// Stored aliases and the planner's distinct counts keep their own charges.
    fn save(&self) -> SavePoint {
        let mut since = self.since.borrow_mut();
        since.push(Remembered {
            numbers: Numbers::new(),
            held: Reservation::new(Arc::clone(&self.budget)),
        });
        let tables = self.table_charges.get();
        self.table_charges.set(Some(tables.unwrap_or(0)));
        SavePoint {
            terms: self.computed.borrow().len(),
            aliases: self.alias_mark.get(),
            decoded: self.decoded.borrow().mark(),
            tables,
            depth: since.len(),
            aliases_refused: self.aliases_refused.get().is_some(),
        }
    }

    /// Closes `point`, keeping what was added since ([`Self::save`]): its numbers go to the
    /// point it was opened in, or to the query's memo ([`Self::keep_numbers`]).
    fn keep(&self, point: SavePoint) {
        if point.tables.is_none() {
            self.table_charges.set(None);
        }
        let mut since = self.since.borrow_mut();
        debug_assert_eq!(
            since.len(),
            point.depth,
            "save points close innermost first"
        );
        let Some(added) = since.pop() else { return };
        if added.numbers.is_empty() {
            return;
        }
        let Some((outer, earlier)) = since.split_last_mut() else {
            drop(since);
            self.keep_numbers(added);
            return;
        };
        merge_numbers(&mut outer.numbers, added.numbers);
        outer.held.absorb(added.held);
        // The query memo's limit holds within the outer point too, counting what the memo
        // and every point opened before it hold.
        let memo = self.numbers.borrow();
        let let_go = past_limit(&mut outer.numbers, |key| {
            let earlier = earlier.iter().filter_map(|layer| layer.numbers.get(key));
            memo.get(key)
                .into_iter()
                .chain(earlier)
                .map(|m| m.len())
                .sum()
        });
        outer.held.release(let_go.saturating_mul(number_bytes()));
    }

    /// Closes `point`, letting go of everything added since ([`Self::save`]).
    fn restore(&self, point: SavePoint) {
        let mut since = self.since.borrow_mut();
        debug_assert_eq!(
            since.len(),
            point.depth,
            "save points close innermost first"
        );
        // The numbers, then their charge.
        since.truncate(point.depth - 1);
        drop(since);
        let held = self.table_charges.get().expect("open point");
        // The enclosing point's ledger never counts more than is still held.
        self.table_charges
            .set(point.tables.map(|tables| tables.min(held)));
        let abandoned = self.balanced(held.checked_sub(point.tables.unwrap_or(0)));
        if abandoned != 0 {
            self.budget.release(abandoned);
        }
        self.decoded.borrow_mut().discard_since(point.decoded);
        if !point.aliases_refused {
            self.aliases_refused.set(None);
        }
        let mut computed = self.computed.borrow_mut();
        let mut bytes = 0usize;
        if self.alias_mark.replace(point.aliases) != point.aliases {
            let mut aliases = self.aliases.borrow_mut();
            let mut forgotten = Vec::new();
            aliases.retain(|alias, entry| {
                if entry.registered <= point.aliases {
                    return true;
                }
                let index = computed_index(entry.id).expect("registered computed alias");
                bytes = bytes.saturating_add(alias_bytes(alias, &computed[index as usize]));
                forgotten.push(alias.clone());
                false
            });
            aliases.shrink_to_fit();
            self.evaluator.forget_aliases(&forgotten);
        }
        if computed.len() != point.terms {
            let mut ids = self.computed_ids.borrow_mut();
            for term in computed.drain(point.terms..) {
                bytes = bytes.saturating_add(computed_bytes(&term));
                ids.remove(&term);
            }
            computed.shrink_to_fit();
            ids.shrink_to_fit();
        }
        self.kept.borrow_mut().release(bytes);
    }

    fn binding<'s>(
        &'s self,
        solutions: &'s Solutions,
        row: usize,
    ) -> impl Fn(&Variable) -> Option<Term> + 's {
        move |variable| {
            let column = solutions.column(variable)?;
            self.term(solutions.table.get(row, column))
        }
    }

    /// `error`, or the stop that came before it: the values missing since may have led to it.
    fn cause(&self, error: NativeError) -> NativeError {
        match self.evaluator.refusal() {
            Some(crate::results::Refused::Stopped) => QueryEvaluationError::Cancelled.into(),
            _ => error,
        }
    }

    fn eval(&self, pattern: &GraphPattern) -> NativeResult<Solutions> {
        self.eval_by(pattern, |step| self.eval_cached(pattern, step))
    }

    /// `run`, which evaluates `pattern`, given its step in EXPLAIN's trace, if there is one.
    fn eval_by(
        &self,
        pattern: &GraphPattern,
        run: impl FnOnce(Option<usize>) -> NativeResult<Solutions>,
    ) -> NativeResult<Solutions> {
        let Some(trace) = &self.trace else {
            return run(None).map_err(|error| self.cause(error));
        };
        let depth = self.depth.get();
        // The plan's estimate of what this operator gives (`estimate`), as `plan_query`
        // shows it before running.
        // It plans the operator's BGPs, noting each planned without the characteristic sets
        // ([`Self::with_sets`]): set aside, as the evaluation that plans one again notes it
        // in its place; not noted again here per enclosing operator.
        let noted = trace.borrow().len();
        let estimated_rows = self.estimate_rows(pattern);
        let planned = trace.borrow_mut().split_off(noted);
        let index = {
            let mut trace = trace.borrow_mut();
            let (operator, detail) = describe(pattern);
            trace.push(PlanStep {
                depth,
                operator: operator.to_owned(),
                detail,
                estimated_rows,
                rows: 0,
                micros: 0,
                cache: None,
            });
            trace.len() - 1
        };
        if matches!(pattern, GraphPattern::Bgp { .. }) {
            self.bgp_line.set(Some(index));
        }
        self.depth.set(depth + 1);
        let start = Instant::now();
        let result = run(Some(index)).map_err(|error| self.cause(error));
        self.bgp_line.set(None);
        self.depth.set(depth);
        if let Ok(solutions) = &result {
            let mut trace = trace.borrow_mut();
            let step = &mut trace[index];
            step.rows = solutions.table.len() as u64;
            step.micros = start.elapsed().as_micros() as u64;
            // A cyclic BGP the operator ran by a worst-case-optimal join without planning it
            // again (a join with paths plans it with them, and notes that): its estimate's
            // note goes first under the operator, where planning would put it.
            let ran = |operator: &str| {
                trace[index + 1..]
                    .iter()
                    .any(|s| s.depth == depth + 1 && s.operator == operator)
            };
            if ran("wcoj") && !ran(WITHOUT_SETS) {
                let below = trace.split_off(index + 1);
                let notes = planned.into_iter().filter(|s| s.operator == WITHOUT_SETS);
                trace.extend(notes.map(|s| PlanStep {
                    depth: depth + 1,
                    ..s
                }));
                trace.extend(below);
            }
        }
        result
    }

    /// The rows of `inner` from `start` on, at most `length`.
    fn slice(
        &self,
        inner: &GraphPattern,
        start: usize,
        length: Option<usize>,
    ) -> NativeResult<Solutions> {
        // The rows up to the slice's end; all, where the sum is past 64 bits.
        let wanted = length.map(|length| start.saturating_add(length));
        // LIMIT over one (filtered, projected) pattern: stream the scan, stop early.
        if let Some(wanted) = wanted
            && let Some(mut solutions) = self.limited_scan(inner, wanted)?
        {
            solutions.table.slice(start, length);
            return Ok(solutions);
        }
        // ORDER BY + LIMIT: only the first `wanted` rows need a full order.
        if let GraphPattern::OrderBy {
            inner: sorted,
            expression,
        } = inner
        {
            let solutions = self.eval(sorted)?;
            let mut solutions = self.order_by(solutions, expression, wanted)?;
            solutions.table.slice(start, length);
            return Ok(solutions);
        }
        if let GraphPattern::Project {
            inner: projected,
            variables,
        } = inner
            && let GraphPattern::OrderBy {
                inner: sorted,
                expression,
            } = &**projected
        {
            let solutions = self.eval(sorted)?;
            let solutions = self.order_by(solutions, expression, wanted)?;
            let mut solutions = self.project(solutions, variables)?;
            solutions.table.slice(start, length);
            return Ok(solutions);
        }
        let mut solutions = match wanted {
            Some(wanted) => self.eval_limited(inner, wanted)?,
            None => self.eval(inner)?,
        };
        solutions.table.slice(start, length);
        Ok(solutions)
    }

    /// `pattern`'s solutions where any `limit` of them will do (a LIMIT without ORDER BY):
    /// at least `limit` rows if there are as many, else all. The limit goes down to where
    /// rows are made: a basic graph pattern stops joining once it has enough
    /// ([`Context::bgp`]), an OPTIONAL needs only `limit` rows of its left side (a left join
    /// keeps every left row; not of a vector search, which ranks them all), a projection
    /// passes it through, and an expression over one pattern is evaluated for the rows kept, if
    /// they are few ([`Context::few_of`]); then a UNION is read arm by arm, and stops at the one
    /// that brings enough. Anything else is evaluated whole. A SERVICE with a written IRI is asked
    /// in an OPTIONAL after no rows too, on its own: its failure fails the query. So it is where the
    /// rows have more values than one request takes, or the block may not bind them: once, without
    /// them.
    fn eval_limited(&self, pattern: &GraphPattern, limit: usize) -> NativeResult<Solutions> {
        let is_search = |p: &GraphPattern| matches!(p, GraphPattern::Service { name, .. } if vectors::is_search(name));
        match pattern {
            GraphPattern::Project { inner, variables } => {
                let solutions = self.eval_limited(inner, limit)?;
                self.project(solutions, variables)
            }
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } if !self.as_written && (self.reads_whole || !is_search(right)) => {
                // A vector search ranks all rows; the calls before it are as under the LIMIT.
                let limit = if is_search(right) { usize::MAX } else { limit };
                let mut left = self.eval_limited(left, limit)?;
                // A call is given the rows it is asked for, and no more.
                if let GraphPattern::Service {
                    name,
                    inner,
                    silent,
                } = &**right
                {
                    left.table.slice(0, Some(limit));
                    let written =
                        matches!(name, NamedNodePattern::NamedNode(_)) && !is_search(right);
                    let many = |keys: Solutions| {
                        let many = keys.table.len() > crate::service::BIND_CHUNK;
                        self.consumed(keys);
                        many
                    };
                    // A value the block may leave unbound would join each of its rows.
                    let certain = pushdown::certain(inner);
                    let open = |v: &Variable| left.column(v).is_some() && !certain.contains(v);
                    let more = || {
                        left.table.len() > crate::service::BIND_CHUNK
                            && self.keys(&left, &certain).is_some_and(many)
                    };
                    let alone =
                        left.table.is_empty() || sets::in_scope(inner).iter().any(open) || more();
                    if !written || !alone {
                        let attach = federation::Attach::Optional(expression.as_ref());
                        return self.service_attached(name, inner, *silent, left, attach);
                    }
                }
                self.optional(left, right, expression.as_ref())
            }
            _ if limit == usize::MAX => self.eval(pattern),
            GraphPattern::Bgp { .. }
                if !self.as_written
                    && self.few_of(limit, pattern)
                    && let Some(solutions) = self.limited_scan(pattern, limit)? =>
            {
                Ok(solutions)
            }
            // A run that compares ([`substitute::compares`]) drops rows itself: its input isn't cut.
            GraphPattern::Extend { bindings, .. }
                if self.as_written
                    || !self.few_of(limit, pattern)
                    || (bindings.iter())
                        .any(|(v, e)| substitute::compares(v) || contains_any_exists(e)) =>
            {
                self.eval(pattern)
            }
            GraphPattern::Union { .. } if self.as_written || !self.few_of(limit, pattern) => {
                self.eval(pattern)
            }
            GraphPattern::Bgp { .. } | GraphPattern::Extend { .. } | GraphPattern::Union { .. } => {
                self.limit.set(Some(limit));
                let solutions = self.eval(pattern);
                self.limit.set(None);
                solutions
            }
            // Every conjunct must be applied inside the pattern, where the joins stop: one
            // applied after it could drop rows below the limit.
            GraphPattern::Filter { expr, inner }
                if !self.as_written
                    && let GraphPattern::Bgp { patterns } = &**inner
                    && placed_in(expr, patterns) =>
            {
                self.limit.set(Some(limit));
                let solutions = self.eval(pattern);
                self.limit.set(None);
                solutions
            }
            _ => self.eval(pattern),
        }
    }

    /// [`Self::extend`] by each of `bindings`: a row is one solution in all of them.
    fn extend_all(
        &self,
        mut solutions: Solutions,
        bindings: &[(Variable, Expression)],
    ) -> NativeResult<Solutions> {
        let first = self.evaluator.number(solutions.table.len());
        for (variable, expression) in bindings {
            solutions = self.extend(solutions, variable, expression, first)?;
        }
        // Rows go only now: until here a row's place is its solution's number.
        for (fits, _) in bindings.iter().filter(|(v, _)| substitute::compares(v)) {
            solutions = self.filter(solutions, &Expression::Variable(fits.clone()))?;
            let mut own = solutions.vars.clone();
            own.retain(|v| v != fits);
            solutions = self.project(solutions, &own)?;
        }
        Ok(solutions)
    }

    /// Whether `limit` rows, its OFFSET's included, are few of those of `pattern`, one triple
    /// pattern, expressions over one, or a UNION such an arm starts: no more than the root of the
    /// statements the pattern may match (counted before a variable that repeats, or the arms
    /// after it, are looked at). What is evaluated
    /// whole is kept in the result cache for the next page, what stops is evaluated anew for
    /// each: up to there, pages of ten evaluate about a twentieth of the pattern's rows between
    /// them (550 of 10,000). That bounds the rows evaluated, not the scan: where a variable
    /// repeats in the pattern, each page reads until it has its rows. What a page of a join
    /// costs isn't known before. Never few where a call reads them all ([`Self::reads_whole`]).
    fn few_of(&self, limit: usize, pattern: &GraphPattern) -> bool {
        match pattern {
            GraphPattern::Extend { .. } | GraphPattern::Union { .. } if self.reads_whole => false,
            GraphPattern::Extend { inner, .. } => self.few_of(limit, inner),
            GraphPattern::Union { inputs } => {
                (inputs.first()).is_some_and(|i| self.few_of(limit, i))
            }
            GraphPattern::Bgp { patterns } if patterns.len() == 1 => {
                (limit as f64).powi(2) <= self.estimate(pattern)
            }
            _ => false,
        }
    }

    /// `BIND(expression AS variable)`: a column with the expression's value per row, unbound
    /// where it is an error. The rows are solutions `first` and on ([`Evaluator::number`]); 0 only
    /// for an expression that draws nothing.
    fn extend(
        &self,
        solutions: Solutions,
        variable: &Variable,
        expression: &Expression,
        first: u64,
    ) -> NativeResult<Solutions> {
        // BIND(?x AS ?y) copies the column: the same terms, nothing to evaluate (the
        // aggregates of a SELECT come out this way).
        if let Expression::Variable(source) = expression {
            let values = match solutions.column(source) {
                Some(column) => solutions.table.column(column).to_vec(),
                None => vec![UNDEF; solutions.table.len()],
            };
            return self.with_column(solutions, variable, values);
        }
        let (solutions, plain, added) = if contains_any_exists(expression) {
            self.with_exists(solutions, expression)?
        } else {
            (solutions, expression.clone(), 0)
        };
        // A triple term's part or `TRIPLE(…)` on ids ([`fast::IdTerm`]); other rows and
        // expressions by the generic evaluator.
        let on_ids = fast::compile_term(&plain, &self.snapshot, false)
            .filter(|term| matches!(term, fast::IdTerm::Part(..) | fast::IdTerm::Triple(..)));
        let value = |row: usize| -> NativeResult<u64> {
            if let Some(term) = &on_ids {
                let value = |v: &Variable| {
                    solutions
                        .column(v)
                        .map_or(UNDEF, |c| solutions.table.get(row, c))
                };
                match term.value(&value, &self.snapshot, &self.evaluator) {
                    fast::Id::Stored(id) => return Ok(id.raw()),
                    fast::Id::Error => return Ok(UNDEF),
                    fast::Id::Absent | fast::Id::Unknown => {}
                }
            }
            let term = self.evaluator.in_solution(first + row as u64, || {
                self.evaluator.eval(&plain, &self.binding(&solutions, row))
            });
            self.built_within()?;
            term.map_or(Ok(UNDEF), |term| self.id(&term))
        };
        let mut values = Vec::with_capacity(solutions.table.len());
        for row in 0..solutions.table.len() {
            values.push(value(row)?);
        }
        let solutions = self.drop_added(solutions, added)?;
        self.with_column(solutions, variable, values)
    }

    /// `solutions` (charged) with `values` as `variable`'s column: that alone is charged, the
    /// others keep their charge ([`Self::reshaped`]).
    fn with_column(
        &self,
        solutions: Solutions,
        variable: &Variable,
        values: Vec<u64>,
    ) -> NativeResult<Solutions> {
        let growth = values.capacity().saturating_mul(size_of::<u64>());
        self.reshaped(solutions, growth, |mut solutions| {
            solutions.table.push_column(values);
            solutions.vars.push(variable.clone());
            solutions
        })
    }

    /// `pattern` under `filter`, which the group with a SERVICE in it is given ([`Self::service_join`]).
    /// Past a BIND, an OPTIONAL or a MINUS it isn't: the rows there are read ahead of a call.
    fn eval_under(
        &self,
        pattern: &GraphPattern,
        filter: passing::Handed<'_>,
    ) -> NativeResult<Solutions> {
        let part = std::slice::from_ref(pattern);
        if with_service(pattern) {
            self.eval_by(pattern, |_| self.eval_with_service(pattern, Some(filter)))
        } else if passing::calls_endpoint(pattern) && self.none_passes(part, filter.0, false)? {
            self.eval_by(pattern, |_| self.emptied(part, None))
        } else {
            self.eval(pattern)
        }
    }

    /// A pattern [`with_service`]: the SERVICE gets the values that the rest binds. A search in an
    /// OPTIONAL ranks the rows on its left, so the `filter` stays above, and they are given it: those
    /// that don't pass go before the search only where it finds the same without them.
    fn eval_with_service(
        &self,
        pattern: &GraphPattern,
        filter: Option<passing::Handed<'_>>,
    ) -> NativeResult<Solutions> {
        match pattern {
            GraphPattern::Join { inputs } => self.service_join(inputs, filter),
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => {
                let GraphPattern::Service {
                    name,
                    inner,
                    silent,
                } = &**right
                else {
                    unreachable!("a pattern with a SERVICE")
                };
                let left = match filter {
                    Some((filter, above)) => {
                        let each = |rows: &Solutions| above(rows) && self.finds_each(right, rows);
                        let mut rows = self.eval_under(left, (filter, &each))?;
                        self.some_pass(&mut rows, left, (filter, &each))?;
                        rows
                    }
                    None => self.eval(left)?,
                };
                let attach = federation::Attach::Optional(expression.as_ref());
                self.service_attached(name, inner, *silent, left, attach)
            }
            _ => unreachable!("a pattern with a SERVICE"),
        }
    }

    fn eval_operator(&self, pattern: &GraphPattern) -> NativeResult<Solutions> {
        self.check()?;
        if let Some(classes) = &self.late
            && late::joins(pattern)
            && late::safe(pattern)
            && self.late_scope()
        {
            return self.late_expansion(pattern, classes);
        }
        match pattern {
            GraphPattern::Bgp { patterns } => self.bgp(patterns, &[], &mut Vec::new()),
            GraphPattern::Graph { name, inner } => self.graph(name, inner),
            GraphPattern::Service {
                name,
                inner,
                silent,
            } => self.service(name, inner, *silent),
            _ if with_service(pattern) => self.eval_with_service(pattern, None),
            GraphPattern::Path {
                subject,
                path,
                object,
            } => self.path(subject, path, object),
            GraphPattern::Join { inputs } => {
                // Paths joined to triple patterns: ordered with them (`path_joins`).
                if !self.as_written
                    && let Some(join) = path_joins::PathJoin::of(pattern)
                {
                    return self.join_with_paths(&join);
                }
                // The most selective input first, the others from its rows (`sideways`);
                // a path from the values the inputs before it bind to one of its ends.
                self.join_inputs(inputs, &mut Vec::new())
            }
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => {
                let left = self.eval(left)?;
                if !self.as_written {
                    // Only rows that agree with a left row on the shared variables can
                    // match: the right side is evaluated from the left side's values.
                    return self.optional(left, right, expression.as_ref());
                }
                let right = match as_path(right) {
                    Some(path) => self.path_from(&left, &path)?,
                    None => self.eval(right)?,
                };
                self.left_join(left, right, expression.as_ref())
            }
            // Names that the rewriting holds together beside a search go into its pattern ([`search::hold`]).
            GraphPattern::Filter { expr, inner } if self.as_written && search::holds(expr) => {
                let (mut held, rest) = search::held_apart(expr);
                let mut solutions = match &**inner {
                    GraphPattern::Bgp { patterns } => self.bgp(patterns, &[], &mut held)?,
                    GraphPattern::Join { inputs } => self.join_inputs(inputs, &mut held)?,
                    other => self.eval(other)?,
                };
                solutions = self.filled(solutions, &held)?;
                for conjunct in held.into_iter().map(|(c, _)| c).chain(rest) {
                    solutions = self.filter(solutions, conjunct)?;
                }
                Ok(solutions)
            }
            GraphPattern::Filter { expr, inner } => match &**inner {
                GraphPattern::Bgp { patterns } => {
                    // Range conjuncts on a variable narrow the scan that binds it (the
                    // conjunct still runs on every row, so the ranges only prune). Each
                    // conjunct runs as soon as the join sequence has bound its variables,
                    // so that a selective filter keeps the following joins small.
                    let hints = ranges::hints(expr, &self.snapshot);
                    let mut all = Vec::new();
                    pushdown::conjuncts_of(expr, &mut all);
                    let as_written = self.as_written;
                    let (early, late): (Vec<_>, Vec<_>) = all
                        .into_iter()
                        .partition(|c| !as_written && pushdown::movable(c));
                    let spatial_seed = self.spatial_seed(&early, patterns)?;
                    let mut early: Vec<(&Expression, Vec<Variable>)> = early
                        .into_iter()
                        .map(|c| (c, expression_variables(c)))
                        .collect();
                    // A spatial filter's literals from the index start the joins; they
                    // decide its conjunct, and come charged.
                    let mut solutions = match spatial_seed {
                        Some((seed, decided)) => {
                            early.remove(decided);
                            self.bgp_from(seed, patterns, &mut early)?
                        }
                        None => self.bgp(patterns, &hints, &mut early)?,
                    };
                    // What the pattern couldn't place: variables it doesn't bind (the
                    // conjunct is then an error or a BOUND test), EXISTS, draws per row.
                    for conjunct in early.into_iter().map(|(c, _)| c).chain(late) {
                        solutions = self.filter(solutions, conjunct)?;
                    }
                    Ok(solutions)
                }
                // HAVING: the group may apply parts of it before it reads everything
                // (`sets`); all of it is applied here.
                GraphPattern::Group {
                    inner,
                    variables,
                    aggregates,
                } => {
                    let solutions = self.group(inner, variables, aggregates, Some(expr))?;
                    self.filter(solutions, expr)
                }
                other => {
                    // As written, the filter is asked of the group's rows alone.
                    let solutions = match with_service(other) && !self.as_written {
                        true => self.eval_under(other, (expr, &|_| true))?,
                        false => self.eval(other)?,
                    };
                    self.filter(solutions, expr)
                }
            },
            GraphPattern::Union { inputs } => {
                let limit = self.limit.take();
                let mut united: Option<Solutions> = None;
                for (at, input) in inputs.iter().enumerate() {
                    let missing = limit.map(|limit| {
                        limit.saturating_sub(united.as_ref().map_or(0, |u| u.table.len()))
                    });
                    let first = united.as_ref().filter(|_| at == 1 && self.as_written);
                    let rows = match (missing, input) {
                        (None, _) => match first.zip(exists::new_beside(input, &inputs[0])) {
                            // Only what the first arm hasn't, whose rows are there.
                            Some((first, inner)) => self.not_among(self.eval(inner)?, first)?,
                            None => self.eval(input)?,
                        },
                        // Enough: the arm adds its columns alone. It holds no call to an endpoint
                        // ([`Context::reads_whole`]).
                        (Some(0), _) => {
                            let mut vars = Vec::new();
                            bound_variables(input, &mut vars);
                            let table = IdTable::new(vars.len());
                            Solutions {
                                vars,
                                table,
                                ordered: false,
                            }
                        }
                        (Some(missing), _) => self.eval_limited(input, missing)?,
                    };
                    united = Some(match united.take() {
                        Some(before) => self.union(before, rows)?,
                        None => rows,
                    });
                }
                united.map_or_else(|| self.unit(), Ok)
            }
            GraphPattern::Extend { inner, bindings } => {
                let solutions = match self.limit.take() {
                    Some(limit) => {
                        let mut kept = self.eval_limited(inner, limit)?;
                        kept.table.slice(0, Some(limit));
                        kept
                    }
                    None => self.eval(inner)?,
                };
                self.extend_all(solutions, bindings)
            }
            GraphPattern::Minus { left, right } => {
                let mut left = self.eval(left)?;
                let right = match self.looked_up(&left, right)? {
                    exists::Looked::Found(found) => found,
                    _ => self.eval(right)?,
                };
                let (lk, rk) = shared_columns(&left, &right);
                if lk.is_empty() {
                    self.consumed(right);
                    return Ok(left);
                }
                // Its rows go in place and its columns keep their room: so does its charge.
                let table = &mut left.table;
                if has_undef(table, &lk) || has_undef(&right.table, &rk) {
                    // A row goes if a compatible row shares a variable both bind.
                    let removed = compatible_mask(table, &right.table, &lk, &rk, true)
                        .map_err(QueryEvaluationError::from)?;
                    table.retain_mask(&removed.iter().map(|r| !r).collect::<Vec<_>>());
                } else {
                    anti_join_in_place(table, &right.table, &lk, &rk)
                        .map_err(QueryEvaluationError::from)?;
                }
                self.consumed(right);
                self.check()?;
                Ok(left)
            }
            GraphPattern::Values {
                variables,
                bindings,
            } => {
                let mut table = IdTable::new(variables.len());
                let mut row = Vec::with_capacity(variables.len());
                for binding in bindings {
                    row.clear();
                    for term in binding {
                        row.push(match term {
                            Some(term) => self.id(&Term::from(term.clone()))?,
                            None => UNDEF,
                        });
                    }
                    table.push_row(&row);
                }
                self.produced(Solutions {
                    vars: variables.clone(),
                    table,
                    ordered: false,
                })
            }
            GraphPattern::OrderBy { inner, expression } => {
                let solutions = self.eval(inner)?;
                self.order_by(solutions, expression, None)
            }
            GraphPattern::Project { inner, variables } => {
                let solutions = self.eval(inner)?;
                self.project(solutions, variables)
            }
            GraphPattern::Distinct { inner } => {
                // SELECT DISTINCT … ORDER BY projected variables: deduplicate first, then sort
                // the (usually far fewer) distinct rows: the same rows, in an order that
                // ORDER BY permits (ties may come out differently, which SPARQL allows).
                if let GraphPattern::Project {
                    inner: projected,
                    variables,
                } = &**inner
                    && let GraphPattern::OrderBy {
                        inner: sorted,
                        expression,
                    } = &**projected
                    && expression.iter().all(|key| {
                        let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = key;
                        matches!(e, Expression::Variable(v) if variables.contains(v))
                    })
                {
                    // A BGP as a set over the projection (`sets`): what only feeds
                    // duplicates isn't read.
                    let solutions = match &**sorted {
                        GraphPattern::Bgp { patterns }
                            if patterns.len() > 1 && !self.as_written =>
                        {
                            self.eval_set(sorted, variables)?
                        }
                        _ => self.eval(sorted)?,
                    };
                    let mut solutions = self.project(solutions, variables)?;
                    solutions.table.dedup_preserving_order();
                    return self.order_by(solutions, expression, None);
                }
                // DISTINCT over a projection of joins: the joins work on sets (`sets`).
                if let GraphPattern::Project {
                    inner: projected,
                    variables,
                } = &**inner
                    && (sets::joins(projected)
                        || matches!(&**projected, GraphPattern::Bgp { patterns } if patterns.len() > 1))
                    && !self.as_written
                {
                    let solutions = self.eval_set(projected, variables)?;
                    let mut solutions = self.project(solutions, variables)?;
                    solutions.table.dedup_preserving_order();
                    return Ok(solutions);
                }
                let mut solutions = self.eval(inner)?;
                solutions.table.dedup_preserving_order();
                Ok(solutions)
            }
            GraphPattern::Reduced { inner } => self.eval(inner),
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => self.slice(inner, *start, *length),
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => self.group(inner, variables, aggregates, None),
            GraphPattern::Lateral { left, right } => {
                let left = self.eval(left)?;
                self.lateral(left, right)
            }
        }
    }

    // --- GRAPH ---------------------------------------------------------------------------

    /// Evaluates `pattern` with `scope` as the active graph.
    fn in_graph(&self, scope: GraphScope, pattern: &GraphPattern) -> NativeResult<Solutions> {
        let outer = self.graph.replace(scope);
        let result = self.eval(pattern);
        *self.graph.borrow_mut() = outer;
        result
    }

    /// Whether the dataset has the named graph `id`.
    fn is_named_graph(&self, id: TermId) -> bool {
        match &self.named {
            Some(named) => named.contains(&id),
            None => self.snapshot.contains_named_graph(id),
        }
    }

    fn graph(&self, name: &NamedNodePattern, inner: &GraphPattern) -> NativeResult<Solutions> {
        let variable = match name {
            // Jena's name for the default graph (`compat`): the store's default graph, where
            // it is in reach; for a reader who may not read it, absent as an unreadable named
            // graph is (below).
            NamedNodePattern::NamedNode(n) => {
                let id = match crate::compat::graph_named(n) {
                    nrese_rdf::GraphNameRef::DefaultGraph if self.store_default => {
                        return self.in_graph(GraphScope::Default, inner);
                    }
                    nrese_rdf::GraphNameRef::DefaultGraph => None,
                    _ => self
                        .lookup_const(n.as_ref().into())
                        .filter(|&id| self.is_named_graph(id)),
                };
                return match id {
                    Some(id) => self.in_graph(GraphScope::Named(id), inner),
                    // No such graph in the dataset: no solutions, whatever the pattern
                    // would give without reading statements (VALUES, BIND).
                    None => {
                        let mut vars = Vec::new();
                        bound_variables(inner, &mut vars);
                        let table = IdTable::new(vars.len());
                        Ok(Solutions {
                            vars,
                            table,
                            ordered: false,
                        })
                    }
                };
            }
            NamedNodePattern::Variable(v) => v,
        };
        if scans_everywhere(inner, variable, self.spatial_rewrite) {
            // Every row comes from scans, which bind the variable: one evaluation for
            // all graphs.
            let mut solutions = self.in_graph(GraphScope::Variable(variable.clone()), inner)?;
            if let (Some(named), Some(column)) = (&self.named, solutions.column(variable)) {
                let mask: Vec<bool> = solutions
                    .table
                    .column(column)
                    .iter()
                    .map(|&id| named.contains(&TermId::from_raw(id)))
                    .collect();
                solutions.table.retain_mask(&mask);
            }
            return Ok(solutions);
        }
        // Graph by graph: the pattern in each named graph, with the variable bound to it.
        let graphs: Vec<TermId> = match &self.named {
            Some(named) => named.clone(),
            None => self.snapshot.named_graphs_in(self.model).collect(),
        };
        let mut all: Option<Solutions> = None;
        for graph in graphs {
            self.check()?;
            let solutions = self.in_graph(GraphScope::Named(graph), inner)?;
            // The graph's column, where the pattern doesn't bind the variable, charged
            // before it is made; the charge then follows the table's bytes (`reshaped`).
            let growth = match solutions.column(variable) {
                Some(_) => 0,
                None => solutions.table.len().saturating_mul(8),
            };
            let solutions = self.reshaped(solutions, growth, |solutions| {
                bind_graph(solutions, variable, RowGraphs::One(graph.raw()))
            })?;
            all = Some(match all {
                Some(all) => self.union(all, solutions)?,
                None => solutions,
            });
        }
        match all {
            Some(all) => Ok(all),
            None => {
                let mut vars = Vec::new();
                bound_variables(inner, &mut vars);
                if !vars.contains(variable) {
                    vars.push(variable.clone());
                }
                let table = IdTable::new(vars.len());
                Ok(Solutions {
                    vars,
                    table,
                    ordered: false,
                })
            }
        }
    }

    // --- property paths ------------------------------------------------------------------

    /// An end of a path: a variable (blank nodes are variables here), or a constant's id
    /// (computed if the store doesn't know it; such an id has no edges).
    fn path_end(&self, term: &TermPattern) -> NativeResult<Result<Variable, u64>> {
        Ok(match term {
            TermPattern::Variable(v) => Ok(v.clone()),
            TermPattern::BlankNode(b) => Ok(internal::blank_variable(b)),
            TermPattern::NamedNode(n) => Err(self.id(&n.clone().into())?),
            TermPattern::Literal(l) => Err(self.id(&l.clone().into())?),
            // A triple term at a path's end matches nothing a path reaches.
            TermPattern::Triple(_) => Err(UNDEF),
        })
    }

    /// The path evaluator for the active graph. There is none while `GRAPH ?g` is evaluated
    /// for all graphs at once; [`scans_everywhere`] sends patterns with paths graph by graph.
    fn path_evaluator(&self) -> NativeResult<paths::PathEvaluator<'_>> {
        let graph = match &*self.graph.borrow() {
            GraphScope::Default => paths::PathGraph::Default,
            GraphScope::Union => paths::PathGraph::Merged(self.merge_set.as_ref()),
            GraphScope::Named(id) => paths::PathGraph::Named(*id),
            // A graph the store doesn't hold: the merge of no graphs.
            GraphScope::Missing => paths::PathGraph::Merged(Some(&crate::dataset::NO_GRAPHS)),
            // `GRAPH ?g` sends patterns with paths graph by graph (`scans_everywhere`).
            GraphScope::Variable(_) => return unsupported("a path read in all graphs at once"),
        };
        Ok(paths::PathEvaluator::new(
            &self.snapshot,
            self.model,
            graph,
            self.cancellation.as_ref(),
            &self.budget,
        ))
    }

    /// The solutions of `path` that can join `bound`: if `bound` binds one of the path's
    /// variable ends in every row, the path is followed from those values (from the end
    /// with fewer distinct values, if both are bound). Otherwise all of the path's
    /// solutions.
    fn path_from(&self, bound: &Solutions, path: &PathPattern<'_>) -> NativeResult<Solutions> {
        let start = Instant::now();
        // The distinct values of a variable, if every row of `bound` has one.
        let values = |variable: &Variable| -> Option<Vec<u64>> {
            let mut values = bound.table.column(bound.column(variable)?).to_vec();
            values.sort_unstable();
            values.dedup();
            (values.last() != Some(&UNDEF)).then_some(values)
        };
        if self.asked_as_written {
            return self.filtered_path(path, None, start);
        }
        let (Ok(s), Ok(o)) = (self.path_end(path.subject)?, self.path_end(path.object)?) else {
            // A constant end already bounds the path.
            return self.filtered_path(path, None, start);
        };
        let resolved = paths::Path::resolve(path.path, &self.snapshot);
        let evaluator = self.path_evaluator()?;
        // Bound at both ends: followed from the end with fewer values (the join with
        // `bound` keeps the rows whose other end matches).
        let (starts, ends) = match (values(&s), values(&o)) {
            (Some(starts), Some(ends)) if ends.len() < starts.len() => (None, Some(ends)),
            (starts, ends) => (starts, ends),
        };
        let (pairs, from) = if let Some(starts) = starts {
            (evaluator.reached_from(&resolved, &starts), starts.len())
        } else if let Some(ends) = ends {
            (evaluator.reaching(&resolved, &ends), ends.len())
        } else {
            return self.filtered_path(path, None, start);
        };
        let pairs = pairs.map_err(QueryEvaluationError::MemoryLimit)?;
        let estimate = || self.path_estimate(path, Some(from));
        self.note_closures(&evaluator, path.path, estimate, pairs.len(), start);
        let reached = self.path_pairs(evaluator.pool(), pairs, s, o)?;
        self.filtered_path(path, Some((reached, from)), start)
    }

    /// The table of a path's ends (or starts), a row per copy of its bag: a bag of copies moves
    /// into the column with its charge; a counted one's copies are charged to `pool` before
    /// they are made, beside it.
    fn path_column<'e>(
        &self,
        pool: &'e nrese_exec::Pool,
        variable: Variable,
        ends: paths::Bag<'e, u64>,
    ) -> NativeResult<Solutions> {
        let column = ends
            .into_copies(pool)
            .map_err(QueryEvaluationError::MemoryLimit)?;
        self.path_table(vec![variable], vec![column])
    }

    /// The table of a path's `(s, o)` pairs (one column if `s` and `o` are one variable,
    /// of the pairs that start where they end): a row per copy (a sequence of alternatives
    /// counts a pair once per way through), every column charged to `pool` before it is made,
    /// beside the pairs, which are freed once the columns are made ([`Self::path_table`]).
    fn path_pairs(
        &self,
        pool: &nrese_exec::Pool,
        pairs: paths::Bag<'_, (u64, u64)>,
        s: Variable,
        o: Variable,
    ) -> NativeResult<Solutions> {
        let refused = QueryEvaluationError::MemoryLimit;
        // A column of `rows` ids, the copies of each pair's `end` (of the pairs `keep` takes).
        let column = |rows: usize, keep: fn(&(u64, u64)) -> bool, end: fn((u64, u64)) -> u64| {
            let mut column = paths::Buf::with_capacity_in(pool, rows).map_err(refused)?;
            let filled = column.fill(rows, |room| {
                for (pair, copies) in pairs.counted().filter(|(pair, _)| keep(pair)) {
                    room.extend(std::iter::repeat_n(end(pair), copies));
                }
            });
            filled.map_err(refused)?;
            Ok::<_, NativeError>(column)
        };
        let (vars, columns) = if s == o {
            let same = |(a, b): &(u64, u64)| a == b;
            let rows = pairs
                .counted()
                .filter(|(pair, _)| same(pair))
                .fold(0usize, |n, (_, copies)| n.saturating_add(copies));
            (vec![s], vec![column(rows, same, |(a, _)| a)?])
        } else {
            let (rows, all) = (pairs.len(), |_: &(u64, u64)| true);
            let starts = column(rows, all, |(a, _)| a)?;
            (vec![s, o], vec![starts, column(rows, all, |(_, b)| b)?])
        };
        drop(pairs);
        self.path_table(vars, columns)
    }

    /// A path's table of `columns`, each charged to the path's pool since before it was
    /// made: their charge is handed to the table whole ([`nrese_exec::Share::transfer`]),
    /// never released and charged again, exactly the table's bytes (not, as before, a
    /// column's capacity released down to its length while it lived). Cancelled or
    /// refused before, the columns are dropped: freed,
    /// then released.
    fn path_table(
        &self,
        vars: Vec<Variable>,
        columns: Vec<paths::Buf<'_, u64>>,
    ) -> NativeResult<Solutions> {
        self.check()?;
        let mut bytes = 0usize;
        let columns = columns
            .into_iter()
            .map(|column| {
                let (column, held) = column.into_parts();
                bytes += held.transfer();
                column
            })
            .collect();
        let table = IdTable::from_columns(columns);
        debug_assert_eq!(
            table.memory_bytes(),
            bytes,
            "a path table's charge is its bytes"
        );
        self.returned_table_charge(bytes);
        Ok(Solutions {
            vars,
            table,
            ordered: false,
        })
    }

    /// The path's solutions (`reached`, from that many bound values, or all of them),
    /// after the path's own filter.
    fn filtered_path(
        &self,
        path: &PathPattern<'_>,
        reached: Option<(Solutions, usize)>,
        start: Instant,
    ) -> NativeResult<Solutions> {
        let (subject, object) = (path.subject, path.object);
        let mut detail = format!("{subject} {} {object}", path.path);
        let bound_values = reached.as_ref().map(|(_, values)| *values);
        let mut solutions = match reached {
            Some((solutions, values)) => {
                detail.push_str(&format!(" from {values} bound values"));
                solutions
            }
            None => self.path(subject, path.path, object)?,
        };
        if self.trace.is_some() {
            let estimate = self.path_estimate(path, bound_values);
            self.note("path", detail, estimate, solutions.table.len(), start);
        }
        if let Some(filter) = path.filter {
            let start = Instant::now();
            let estimate = filtered(solutions.table.len(), filter);
            solutions = self.filter(solutions, filter)?;
            if self.trace.is_some() {
                let rows = solutions.table.len();
                self.note("filter", filter.to_string(), estimate, rows, start);
            }
        }
        Ok(solutions)
    }

    /// Notes a closure computed per strongly connected component by `evaluator` (EXPLAIN).
    fn note_closures(
        &self,
        evaluator: &paths::PathEvaluator<'_>,
        path: &nrese_sparql_syntax::algebra::PropertyPathExpression,
        estimate: impl FnOnce() -> Option<u64>,
        rows: usize,
        start: Instant,
    ) {
        if self.trace.is_some() && evaluator.closures.get() > 0 {
            let detail = format!("{path} by strongly connected components");
            self.note("closure", detail, estimate(), rows, start);
        }
    }

    fn path(
        &self,
        subject: &TermPattern,
        path: &nrese_sparql_syntax::algebra::PropertyPathExpression,
        object: &TermPattern,
    ) -> NativeResult<Solutions> {
        let start = Instant::now();
        let resolved = paths::Path::resolve(path, &self.snapshot);
        let ends = (self.path_end(subject)?, self.path_end(object)?);
        let mut evaluator = self.path_evaluator()?;
        let constant = |end: &Result<Variable, u64>| end.as_ref().err().copied();
        evaluator.fixed = constant(&ends.0).or_else(|| constant(&ends.1));
        let refused = QueryEvaluationError::MemoryLimit;
        let pool = evaluator.pool();
        let solutions = match ends {
            // As many solutions without bindings as the path connects the two ways: a table
            // without columns, which holds no buffer, charged its rows ([`Self::produced`]).
            // As many solutions without bindings as the path connects the two ways: a table
            // without columns, which holds no buffer but counts its rows, charged before they
            // are made (64 `(p|p)` steps over `a p a` count `usize::MAX` ways, once made one by
            // one before the charge).
            (Err(start), Err(finish)) => {
                let rows = evaluator
                    .solutions(&resolved, start, finish)
                    .map_err(refused)?;
                self.check()?;
                let bytes = IdTable::new(0).bytes_for_rows(rows);
                if bytes > 0 {
                    self.budget.charge(bytes).map_err(refused)?;
                    self.returned_table_charge(bytes);
                }
                Solutions {
                    vars: Vec::new(),
                    table: IdTable::from_rows(0, std::iter::repeat_n(&[][..], rows)),
                    ordered: false,
                }
            }
            (Err(start), Ok(o)) => {
                let ends = evaluator.ends(&resolved, start).map_err(refused)?;
                self.path_column(pool, o, ends)?
            }
            (Ok(s), Err(finish)) => {
                let starts = evaluator.starts(&resolved, finish).map_err(refused)?;
                self.path_column(pool, s, starts)?
            }
            (Ok(s), Ok(o)) => {
                let pairs = evaluator.pairs(&resolved).map_err(refused)?;
                self.path_pairs(pool, pairs, s, o)?
            }
        };
        let estimate = || {
            let pattern = PathPattern {
                subject,
                path,
                object,
                filter: None,
            };
            Some(self.path_size(&pattern).round() as u64)
        };
        let rows = solutions.table.len();
        self.note_closures(&evaluator, path, estimate, rows, start);
        Ok(solutions)
    }

    // --- basic graph patterns ------------------------------------------------------------

    /// Joins the patterns in the planned order. `filters` are conjuncts with their
    /// variables: each is applied, and removed from the list, after the first step that
    /// binds all its variables.
    fn bgp(
        &self,
        triples: &[TriplePattern],
        hints: &[ranges::Hint],
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        let limit = self.limit.take();
        // GeoSPARQL relations between features (`spatial`): those with a constant side
        // start the joins, the others follow them.
        if let Some((first, later, rest)) = self.spatial_split(triples) {
            let mut result = self.unit()?;
            for triple in &first {
                result = self.spatial_join(result, triple)?;
            }
            result = self.filter_bound(result, filters)?;
            if !rest.is_empty() {
                result = if first.is_empty() {
                    self.bgp(&rest, hints, filters)?
                } else if let Some(parts) = search::split(&rest) {
                    if result.table.is_empty() {
                        return Ok(self.empty_of(triples));
                    }
                    self.searched(parts, Some(result), filters)?
                } else {
                    self.bgp_from(result, &rest, filters)?
                };
            }
            for triple in &later {
                result = self.spatial_join(result, triple)?;
            }
            return self.filter_bound(result, filters);
        }
        // Full-text searches start the joins (`search`).
        if let Some(parts) = search::split(triples) {
            return self.searched(parts, None, filters);
        }
        // What might have been a search: its names are held together too.
        if filters.iter().any(|(conjunct, _)| search::holds(conjunct)) {
            let parts = (Vec::new(), triples.to_vec(), Vec::new());
            return self.searched(parts, Some(self.unit()?), filters);
        }
        // Fast path for a single-triple BGP with no hints, filters, limit, trace, or cache:
        // scans directly without allocating join-planning vectors (`scans`, `ranged`, `counts`,
        // `planned`, `links`, `plan`, `given`).
        if triples.len() == 1
            && hints.is_empty()
            && filters.is_empty()
            && limit.is_none()
            && self.trace.is_none()
            && self.cache.is_none()
        {
            return match self.scan_pattern(&triples[0]) {
                Some(scan) => self.scan(&scan, None),
                None => {
                    let mut vars = Vec::new();
                    for v in triple_variables(&triples[0]) {
                        if !vars.contains(&v) {
                            vars.push(v);
                        }
                    }
                    let width = vars.len();
                    Ok(Solutions {
                        vars,
                        table: IdTable::new(width),
                        ordered: false,
                    })
                }
            };
        }
        let mut scans = Vec::with_capacity(triples.len());
        for triple in triples {
            match self.scan_pattern(triple) {
                Some(scan) => scans.push(scan),
                // A constant the store doesn't know: nothing can match.
                None => {
                    let mut vars = Vec::new();
                    for triple in triples {
                        self.go_on()?;
                        for v in triple_variables(triple) {
                            if !vars.contains(&v) {
                                vars.push(v);
                            }
                        }
                    }
                    let width = vars.len();
                    return Ok(Solutions {
                        vars,
                        table: IdTable::new(width),
                        ordered: false,
                    });
                }
            }
        }
        if scans.is_empty() {
            return self.unit();
        }
        // A string test on a large pattern's object: the terms that pass, from the
        // dictionary first (`strings`), as a hint.
        let string_hints: Vec<ranges::Hint> = if self.as_written {
            Vec::new()
        } else {
            // The smallest pattern, with its range hint if it has one: a pattern many times
            // larger is joined by probing from the rows before it, never scanned, and a
            // dictionary pass for it would be wasted. Counted only when a string test asks,
            // and only beside other patterns: a lone pattern is the smallest itself.
            let mut smallest = None;
            let count_smallest = || {
                scans
                    .iter()
                    .map(|s| {
                        let hinted = match &s.slots[2] {
                            Slot::Var(object) if s.in_default_graph() && !s.repeats_variable() => {
                                hints
                                    .iter()
                                    .find(|h| &h.variable == object)
                                    .and_then(|hint| {
                                        let permutation = s.permutation_for(Some(object));
                                        (s.first_free(permutation) == Some(2)).then(|| {
                                            self.count_ranges(s, permutation, &hint.ranges)
                                        })
                                    })
                            }
                            _ => None,
                        };
                        hinted.unwrap_or_else(|| self.counted(s))
                    })
                    .min()
                    .unwrap_or(0)
            };
            let mut found: Vec<ranges::Hint> = Vec::new();
            for s in &scans {
                self.go_on()?;
                let Slot::Var(object) = &s.slots[2] else {
                    continue;
                };
                if hints.iter().chain(&found).any(|h| &h.variable == object) {
                    continue;
                }
                let Some(condition) = strings::combined(
                    filters
                        .iter()
                        .filter(|(_, read)| read.as_slice() == std::slice::from_ref(object))
                        .map(|(conjunct, _)| *conjunct),
                    object,
                ) else {
                    continue;
                };
                let rows = self.counted(s);
                if !condition.worth_a_pass(&self.snapshot, rows)
                    || (scans.len() > 1
                        && rows
                            > smallest
                                .get_or_insert_with(count_smallest)
                                .saturating_mul(PROBE_FACTOR))
                {
                    continue;
                }
                let start = Instant::now();
                if let Some((ranges, scan)) = strings::ranges(&self.snapshot, &condition, rows) {
                    if self.trace.is_some() {
                        let detail = format!("terms {object} can take | {scan}");
                        // The object's distinct values the conjuncts on it keep (each
                        // passing term is a range of one id or more).
                        let selectivity: f64 = filters
                            .iter()
                            .filter(|(_, read)| read.as_slice() == std::slice::from_ref(object))
                            .map(|(conjunct, _)| pushdown::selectivity(conjunct))
                            .product();
                        let distinct = self.distinct(s, object, rows) as f64;
                        let estimate = Some((distinct * selectivity).round() as u64);
                        let found = ranges.len();
                        self.note("dictionary string test", detail, estimate, found, start);
                    }
                    found.push(ranges::Hint {
                        variable: condition.variable.clone(),
                        ranges,
                    });
                }
            }
            found
        };
        // Each pattern's id ranges, if a hint narrows its object and the object comes first
        // after the bound prefix in the permutation that sorts on it.
        let ranged: Vec<Option<RangedScan<'_>>> = scans
            .iter()
            .map(|s| {
                let Slot::Var(object) = &s.slots[2] else {
                    return None;
                };
                if !s.in_default_graph() {
                    return None;
                }
                let hint = hints
                    .iter()
                    .chain(&string_hints)
                    .find(|h| &h.variable == object)?;
                let permutation = s.permutation_for(Some(object));
                (s.first_free(permutation) == Some(2) && !s.repeats_variable())
                    .then_some((permutation, hint.ranges.as_slice()))
            })
            .collect();
        // Exact counts order the joins, decide how each later one joins and give EXPLAIN its
        // estimates: a lone pattern outside EXPLAIN has none of these to do, and is scanned
        // uncounted ([`NOT_COUNTED`]). Its two counts were about 4.9k of a one-row lookup's
        // 25k instructions (11 November 2026).
        let counted = scans.len() > 1 || self.trace.is_some();
        let counts: Vec<u64> = scans
            .iter()
            .zip(&ranged)
            .map(|(s, ranged)| {
                if !counted {
                    return NOT_COUNTED;
                }
                match ranged {
                    // One pattern: nothing to order, and the ranges are read once anyway.
                    Some(_) if scans.len() == 1 => self.counted(s),
                    Some((permutation, ranges)) => self.count_ranges(s, *permutation, ranges),
                    None => self.counted(s),
                }
            })
            .collect();
        let cyclic = ranged.iter().all(Option::is_none);
        // EXPLAIN's estimate of a cyclic BGP samples its join: before the join is timed.
        let estimate = match self.trace {
            Some(_) if cyclic => self
                .cyclic_estimate(&scans, &counts)
                .map(|rows| rows.round() as u64),
            _ => None,
        };
        let start = Instant::now();
        let start_joins = start;
        if cyclic && let Some(solutions) = self.cyclic_bgp(&scans, &counts, estimate)? {
            if self.trace.is_some() {
                let detail = triples.iter().map(ToString::to_string).collect::<Vec<_>>();
                let rows = solutions.table.len();
                self.note("wcoj", detail.join(" . "), estimate, rows, start);
            }
            return Ok(solutions);
        }
        // The order plans with what the filters leave of each pattern (W3b): a pattern
        // whose variables a selective filter reads counts as smaller. Ranged patterns
        // are already counted within their ranges; probing decisions keep exact counts.
        let planned: Vec<u64> = scans
            .iter()
            .zip(&counts)
            .zip(&ranged)
            .map(|((scan, &count), ranged)| {
                self.go_on()?;
                if ranged.is_some() || self.as_written {
                    return Ok(count);
                }
                let vars = scan.vars();
                let factor: f64 = filters
                    .iter()
                    .filter(|(_, read)| !read.is_empty() && read.iter().all(|v| vars.contains(v)))
                    .map(|(conjunct, _)| pushdown::selectivity(conjunct))
                    .product();
                Ok(if count == 0 {
                    0
                } else {
                    ((count as f64 * factor).ceil() as u64).max(1)
                })
            })
            .collect::<NativeResult<_>>()?;
        let links = triple_joins::planned(filters);
        // What planning reads for the overlap counts is kept for the steps that read the same
        // data ([`reads`]). None under a LIMIT, whose morsels may probe where a whole pattern
        // would be read, nor with index joins forced, where every step probes.
        let read = limit.is_none() && self.index_joins != Some(true);
        let (plan, mut reads) =
            self.join_order(&scans, &planned, &links, self.trace.is_some(), read)?;
        #[cfg(test)]
        if !HANDOVER.get() {
            reads = Reads::default();
        }
        let estimate = |step: usize| Some(plan.rows[step].max(0.0).round() as u64);
        let order = &plan.order;
        // EXPLAIN: the BGP's own line shows what its planning estimated, as its last step
        // does. Estimate-time planning reads no lists, so its estimate may lack the overlap
        // counts; an enclosing operator's line keeps that one.
        if let (Some(trace), Some(line)) = (&self.trace, self.bgp_line.take()) {
            let last = estimate(order.len() - 1).map(|e| limit.map_or(e, |l| e.min(l as u64)));
            trace.borrow_mut()[line].estimated_rows = last;
        }
        // A ranged step reads its ranges, never the whole pattern: its list serves no step.
        for (k, ranged) in ranged.iter().enumerate() {
            if ranged.is_some() {
                reads.release(k);
            }
        }
        // A list is held until its step, and a step before could miss its room. So without
        // plenty of room only the lists of the first steps are kept, up to the first step
        // without a list on the first's variable: they work on listed values alone, and none
        // makes more rows than it is given. Near the request's memory limit those of the first
        // two: a second step that scans would hold as much.
        let times_left = self.memory.remaining() / reads.bytes().max(1);
        if times_left < reads::TIMES_PLENTY {
            let first = scans[order[0]].vars();
            let listed = |&&k: &&usize| reads.list(k).is_some() && scans[k].vars() == first;
            let near = times_left < reads::TIMES_LEFT;
            let most = if near { 2 } else { order.len() };
            let kept = order.iter().take_while(listed).take(most).count();
            for &k in &order[kept..] {
                reads.release(k);
            }
        }
        reads.keep_buffer_for(order[0], order.get(1).copied());
        let reads = RefCell::new(reads);
        // Each prefix of the order is a part of the result cache ([`cached::Joins`]): the
        // longest one cached is where the joins start.
        let given = filters.clone();
        let joins = cached::Joins {
            triples,
            scans: &scans,
            ranged: &ranged,
            order,
            filters: &given,
            keys: Default::default(),
        };
        // A cached prefix replaces its steps: their lists are released before its rows are made.
        let reused = self.cached_prefix(&joins, filters, limit.is_some(), |length| {
            for &k in &order[..length] {
                reads.borrow_mut().release(k);
            }
        })?;
        let first = order[0];
        let join_var = order.get(1).and_then(|&i| {
            scans[first]
                .vars()
                .into_iter()
                .find(|v| scans[i].vars().contains(v))
        });
        // Under a small LIMIT the first pattern's first rows may do: read alone, and the next only
        // where they don't. Only where the first morsel probes the other patterns:
        // its first rows then cost what they cost in it, and none is joined twice. (By three
        // morsels, so that the patterns are large enough beside a head read for nothing.)
        let probes = |i: &usize| self.index_join(3 * MIN_MORSEL, counts[*i]);
        let permutation = scans[first].permutation_for(join_var.as_ref());
        let first_vars = scans[first].vars();
        // And only where the pages of a query then still fit together: each is cut from the join of
        // another number of first rows, so the joins have to keep their order. They do where each
        // later pattern shares with those before it the one variable that the first is sorted by:
        // a probe sorts its rows by what it asks for. And each has to be probed for every page, as
        // a scan may come in another order (`join_rest`).
        let sorted = sorted_columns(&scans[first], permutation, &first_vars);
        let by = (sorted.first().map(|&column| &first_vars[column]))
            .filter(|&v| Some(v) == join_var.as_ref());
        let in_order = |at: usize| {
            let known = |v: &&Variable| order[..at].iter().any(|&k| scans[k].vars().contains(v));
            by.is_some() && scans[order[at]].vars().iter().filter(known).eq(by)
        };
        let in_order: Vec<bool> = match limit {
            Some(_) => (0..order.len())
                .map(|at| self.go_on().map(|()| at > 0 && in_order(at)))
                .collect::<NativeResult<_>>()?,
            None => Vec::new(),
        };
        let head = limit
            .and_then(|limit| limit.checked_mul(HEAD_ROWS))
            .filter(|&rows| rows <= MAX_HEAD && order.len() > 1 && order.iter().all(probes))
            .filter(|_| !self.as_written && in_order[1..].iter().all(|&kept| kept))
            .map(|rows| rows.max(MIN_HEAD));
        // Whole too where equal names are expanded: an open read holds their merge.
        let classes = || self.snapshot.equality_classes().filter(|c| !c.is_empty());
        let expands = || !self.snapshot.reads_canonically() && classes().is_some();
        // And where a filter stands on it, which then runs on several threads.
        let filtered = (given.iter()).any(|(_, vars)| vars.iter().all(|v| first_vars.contains(v)));
        let whole =
            limit.is_none() || order.len() == 1 || first_vars.is_empty() || filtered || expands();
        let stage = match head {
            Some(head) if !whole => head,
            None if !whole && counts[first] >= MIN_STAGED => MIN_MORSEL,
            _ => usize::MAX,
        };
        let mut reading: (Read, Option<_>) = Default::default();
        // A stage is as long as all before it, however few rows are wanted: so there are never many.
        // With its estimate: what is left of the pattern, or the rows asked for where it goes on.
        let mut next_rows = |most: usize| {
            let read = reading.0.rows;
            let most = most.max(read);
            let open = || self.quads(&scans[first], permutation);
            let rows = self.scan_stage(&scans[first], permutation, &mut reading, open, most)?;
            let more = reading.0.more;
            let left = estimate(0).map(|all| all.saturating_sub(read as u64));
            let about = left.map(|left| if more { left.min(most as u64) } else { left });
            Ok::<_, NativeError>((rows, more, about))
        };
        let (mut more, mut about) = (false, estimate(0));
        // The buffer, if kept: the first two steps' result (their join on their one variable
        // is the intersection of their lists).
        let buffer = if reused.is_none() {
            reads.borrow_mut().take_buffer(first)
        } else {
            None
        };
        let (mut result, joined) = match (reused, buffer) {
            (Some(prefix), _) => prefix,
            (None, Some((Buffer { values, held, .. }, rows))) => {
                let result = self.read_solutions(&scans[first], values, held)?;
                if self.trace.is_some() {
                    let detail = format!("{} (read at planning)", triples[first]);
                    self.note("scan", detail, estimate(0), rows, start);
                    let detail = format!("{} (read at planning)", triples[order[1]]);
                    self.note("join", detail, estimate(1), result.table.len(), start);
                }
                // The conjuncts after step 1 and after step 2, at once: they read only bound
                // variables.
                let result = self.filter_bound(result, filters)?;
                self.offer_prefix(&joins, 2, &result, start_joins.elapsed());
                (result, 2)
            }
            (None, None) => {
                let list = reads.borrow_mut().take(first);
                let read = list.is_some();
                let result = match (ranged[first], list) {
                    (Some((permutation, ranges)), _) => {
                        // One pattern has no count of its ranges.
                        let counted = (scans.len() > 1).then(|| counts[first]);
                        self.scan_ranges(&scans[first], permutation, ranges, counted)?
                    }
                    (None, Some(List { values, held, .. })) => {
                        self.read_solutions(&scans[first], values, held)?
                    }
                    (None, None) => {
                        let rows;
                        (rows, more, about) = next_rows(stage)?;
                        rows
                    }
                };
                if self.trace.is_some() {
                    let operator = if ranged[first].is_some() {
                        "range scan"
                    } else {
                        "scan"
                    };
                    let mut detail = triples[first].to_string();
                    if read {
                        detail.push_str(" (read at planning)");
                    } else if more {
                        detail.push_str(" (first rows)");
                    }
                    self.note(operator, detail, about, result.table.len(), start);
                }
                (self.filter_bound(result, filters)?, 1)
            }
        };
        // The whole pattern from the cache.
        if joined > 1 && joined == order.len() {
            return Ok(result);
        }
        // Joins from `from` patterns on; the prefixes they make are offered to the cache
        // (`offer`: not for a morsel, whose rows are some of the prefix's).
        let join_rest = |mut result: Solutions,
                         filters: &mut Vec<(&Expression, Vec<Variable>)>,
                         from: usize,
                         offer: bool|
         -> NativeResult<Solutions> {
            // Where each step shares the one variable of the first pattern, it has no more keys
            // than that one gave rows, however many rows the joins before it made of them.
            let first_rows = result.table.len();
            for (step, &next) in order.iter().enumerate().skip(from) {
                self.go_on()?;
                let start = Instant::now();
                let shared: Vec<Variable> = scans[next]
                    .vars()
                    .into_iter()
                    .filter(|v| result.column(v).is_some())
                    .collect();
                let rows = result.table.len();
                let keys = match in_order.get(step) {
                    Some(true) => rows.min(first_rows),
                    _ => rows,
                };
                let probe = !shared.is_empty() && self.index_join(keys, counts[next]);
                // A triple term between them: composed from the bound parts or taken apart
                // into the pattern's (`triple_joins`).
                let through = (!self.as_written && ranged[next].is_none())
                    .then(|| triple_joins::link(filters, &result, &scans[next], &self.snapshot))
                    .flatten()
                    .and_then(|link| self.linked_rows(&result, &link).map(|rows| (link, rows)));
                // No shared variable, but `?a = ?b` between them: a join, not a cross
                // product (`equijoin`).
                let linked = (through.is_none()
                    && shared.is_empty()
                    && !self.as_written
                    && ranged[next].is_none())
                .then(|| equijoin::link(filters, &result, &scans[next].vars()))
                .flatten();
                let triple = through.is_some();
                // Pattern `next`'s list, for its scan or in place of its probe; a link reads
                // otherwise, so the list is released first.
                let list = reads.borrow_mut().take(next);
                let list = list.filter(|_| !triple && linked.is_none());
                let read = list.is_some();
                result = if let Some((link, rows)) = through {
                    self.triple_join(result, &scans[next], counts[next], &link, rows)?
                } else if let Some((a, b, same_term)) = &linked {
                    self.equality_join(result, &scans[next], counts[next], a, b, *same_term)?
                } else if probe {
                    match list {
                        Some(list) => self.member_join(result, &scans[next], &shared[0], list)?,
                        None => self.probe_join(result, &scans[next], &shared)?,
                    }
                } else {
                    let scanned = match (ranged[next], list) {
                        (Some((permutation, ranges)), _) => {
                            let counted = Some(counts[next]);
                            self.scan_ranges(&scans[next], permutation, ranges, counted)?
                        }
                        (None, Some(List { values, held, .. })) => {
                            self.read_solutions(&scans[next], values, held)?
                        }
                        (None, None) => self.scan(&scans[next], shared.first())?,
                    };
                    self.join(result, scanned)?
                };
                if self.trace.is_some() {
                    let operator = match (probe, shared.is_empty()) {
                        _ if triple => "triple term join",
                        _ if linked.is_some() => "equality join",
                        (true, _) => "index join",
                        (false, true) => "cross product",
                        (false, false) => "join",
                    };
                    let mut detail = triples[next].to_string();
                    if read {
                        detail.push_str(" (read at planning)");
                    } else if probe && linked.is_none() && !triple {
                        detail = self.probed_detail(detail);
                    }
                    self.note(operator, detail, estimate(step), result.table.len(), start);
                }
                result = self.filter_bound(result, filters)?;
                if offer {
                    self.offer_prefix(&joins, step + 1, &result, start_joins.elapsed());
                }
            }
            Ok(result)
        };
        // LIMIT (`eval_limited`): any `limit` rows will do. One pattern: its first rows.
        // Several: the first pattern's rows go through the joins in morsels until enough
        // come out. The first morsel is small; each next one is sized by the rows still
        // needed over the rows a first-pattern row has yielded so far (the fan-out), at
        // most eight times the last. Small morsels also make the later joins probe the
        // index instead of scanning whole patterns.
        let Some(limit) = limit.filter(|_| result.table.width() > 0) else {
            return join_rest(result, filters, joined, true);
        };
        // EXPLAIN: the rows the limit lets the pattern stop at, against what it would give.
        let limited = |detail: String, rows: usize, start: Instant| {
            if self.trace.is_some() {
                let estimate = estimate(order.len() - 1).map(|e| e.min(limit as u64));
                self.note("limit pushdown", detail, estimate, rows, start);
            }
        };
        if order.len() == 1 {
            let read = result.table.len();
            if read > limit {
                result.table.slice(0, Some(limit));
            }
            let detail = format!("{limit} wanted: the first of {read} rows of one pattern");
            limited(detail, result.table.len(), start);
            return Ok(result);
        }
        if result.table.len() <= MIN_MORSEL && !more {
            return join_rest(result, filters, joined, false);
        }
        // Caller-side steps (D16-579): each morsel is charged before it is copied, and the
        // first table and every part are released on each way out; a table that carries its
        // own charge (the ownership change after the cut) makes these steps go.
        let sorted = result.table.sorted_by().to_vec();
        let names = result.vars.clone();
        let mut parts: Vec<Solutions> = Vec::new();
        // `at`: where the stage in hand starts among the first pattern's rows.
        let (mut rows, mut from, mut at) = (0, 0usize, 0);
        // The head's rows are joined alone.
        let few = head.filter(|_| more && !result.table.is_empty());
        let mut size = few.map_or(MIN_MORSEL, |_| result.table.len());
        let mut applied = None;
        let mut failed = None;
        // At least one morsel, LIMIT 0 too: the parts' variables come from its joins.
        while parts.is_empty() || rows < limit {
            // A stage may have too few rows left: the morsel goes on in the next, so the joins get
            // the morsels that they'd get of the whole pattern.
            let mut fill = || {
                let memory = QueryEvaluationError::MemoryLimit;
                let mut morsel = scan_columns::Columns::new(&self.budget, names.len());
                loop {
                    let begin = from - at;
                    let left = size - morsel.rows();
                    let end = result.table.len().min(begin.saturating_add(left));
                    from += end - begin;
                    // A stage that is the whole morsel goes into the joins itself, not a copy.
                    let alone = begin == 0 && end == result.table.len() && left == size;
                    if alone && end > 0 && (end == size || !more) {
                        at = from;
                        return Ok(std::mem::take(&mut result));
                    }
                    if end > begin {
                        let columns = result.table.columns().iter().map(|c| &c[begin..end]);
                        morsel.extend(columns).map_err(memory)?;
                    }
                    if !more || morsel.rows() == size {
                        break;
                    }
                    self.consumed(std::mem::take(&mut result));
                    at = from;
                    let start = Instant::now();
                    (result, more, about) = next_rows(size - morsel.rows())?;
                    if self.trace.is_some() {
                        let detail = format!("{} (next rows)", triples[first]);
                        self.note("scan", detail, about, result.table.len(), start);
                    }
                }
                let (table, held) = morsel.into_table().map_err(memory)?;
                let morsel = Solutions {
                    vars: names.clone(),
                    table: table.assume_sorted_by(sorted.clone()),
                    ordered: false,
                };
                self.holding(held, morsel)
            };
            let morsel = fill();
            if !parts.is_empty() && matches!(&morsel, Ok(morsel) if morsel.table.is_empty()) {
                break;
            }
            // Each morsel applies the same conjuncts at the same steps.
            let mut left = filters.clone();
            let part = match morsel.and_then(|morsel| join_rest(morsel, &mut left, joined, false)) {
                Ok(part) => part,
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            };
            applied = Some(left);
            // Any `limit` rows will do: no more are kept, nor copied into one table below.
            let (brought, mut part) = (part.table.len(), part);
            part.table.slice(0, Some(limit.saturating_sub(rows)));
            rows += brought;
            parts.push(part);
            // Rows still needed over the fan-out so far, with a quarter to spare.
            let wanted = match rows {
                0 => usize::MAX,
                rows => (limit.saturating_sub(rows) as f64 * from as f64 / rows as f64 * 1.25)
                    .ceil() as usize,
            };
            // After a head, the rest of the first morsel.
            size = match MIN_MORSEL.checked_sub(from) {
                Some(rest) if rest > 0 => rest,
                _ => wanted.clamp(MIN_MORSEL, size.max(MIN_MORSEL).saturating_mul(8)),
            };
        }
        let first_rows = at + result.table.len();
        // Its rows are in the morsels or not wanted: the first table goes, and its charge.
        self.consumed(result);
        if let Some(error) = failed {
            for part in parts {
                self.consumed(part);
            }
            return Err(error);
        }
        if let Some(applied) = applied {
            *filters = applied;
        }
        if self.trace.is_some() {
            let of = match more {
                true => format!("about {}", counts[first]),
                false => first_rows.to_string(),
            };
            let detail = format!(
                "{limit} wanted: {} morsel(s), {from} of {of} rows of the first pattern joined",
                parts.len(),
            );
            limited(detail, rows, start);
        }
        let vars = parts[0].vars.clone();
        let mut same = Vec::with_capacity(parts.len());
        let mut failed = None;
        for part in parts {
            if failed.is_some() {
                self.consumed(part);
                continue;
            }
            match if part.vars == vars {
                Ok(part)
            } else {
                self.project(part, &vars)
            } {
                Ok(part) => same.push(part),
                Err(error) => failed = Some(error),
            }
        }
        if let Some(error) = failed {
            for part in same {
                self.consumed(part);
            }
            return Err(error);
        }
        // The parts' charge carries over to the one table, its copy charged first.
        let growth = concat_growth(&same);
        self.reshaped(same, growth, |same| Solutions {
            table: IdTable::concat(
                vars.len(),
                same.into_iter().map(|part| part.table).collect(),
            ),
            vars,
            ordered: false,
        })
    }

    /// Joins `triples` to `result`, a pattern connected to what is bound first, each by
    /// probing the index where the running result is small. No text search is among them:
    /// [`Self::bgp`] splits those off ([`Self::searched`]), and no other caller runs for a
    /// query that may hold one, which is evaluated as written ([`search::as_written`]), or
    /// for a part that may ([`search::may_hold`]).
    fn bgp_from(
        &self,
        mut result: Solutions,
        triples: &[TriplePattern],
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        // GeoSPARQL relations (`spatial`) join after the other patterns, unless none of those
        // shares a column with the rows: then a relation that does joins first.
        if let Some((first, later, rest)) = self.spatial_split(triples) {
            let shares =
                |t: &TriplePattern| triple_variables(t).iter().any(|v| result.vars.contains(v));
            let mut spatial: Vec<&TriplePattern> = first.iter().chain(&later).collect();
            let lead =
                (spatial.iter().position(|t| shares(t))).filter(|_| !rest.iter().any(shares));
            if let Some(i) = lead {
                result = self.spatial_join(result, spatial.remove(i))?;
            }
            let mut result = if rest.is_empty() {
                result
            } else {
                self.bgp_from(result, &rest, filters)?
            };
            for triple in spatial {
                result = self.spatial_join(result, triple)?;
            }
            let bound: Vec<Variable> = result
                .vars
                .iter()
                .enumerate()
                .filter(|&(c, _)| !result.table.column(c).contains(&UNDEF))
                .map(|(_, v)| v.clone())
                .collect();
            return self.filter_among(result, filters, &bound);
        }
        self.stated_from(result, triples, Vec::new(), filters)
    }

    /// The matches of `scan`, for planning. The index is asked once for a pattern that one step after another
    /// plans with, an `EXISTS` for each value too: the last [`COUNTS_KEPT`] are kept.
    fn counted(&self, scan: &ScanPattern) -> u64 {
        let pattern = scan.quad_pattern();
        let mut counts = self.counts.borrow_mut();
        if let Some((_, count)) = counts.iter().rev().find(|(known, _)| *known == pattern) {
            return *count;
        }
        #[cfg(test)]
        index_asked();
        let count = self.snapshot.estimate_in(self.model, &pattern);
        match counts.len() {
            0 => counts.reserve_exact(COUNTS_KEPT),
            COUNTS_KEPT => _ = counts.remove(0),
            _ => {}
        }
        counts.push((pattern, count));
        count
    }

    /// [`Self::bgp_from`] of stored statements, whatever the predicates; `scans`: the first of them, prepared.
    fn stated_from(
        &self,
        mut result: Solutions,
        triples: &[TriplePattern],
        mut scans: Vec<ScanPattern>,
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        scans.reserve_exact(triples.len() - scans.len());
        for triple in &triples[scans.len()..] {
            match self.scan_pattern(triple) {
                Some(scan) => scans.push(scan),
                None => {
                    let mut vars = result.vars.clone();
                    for triple in triples {
                        self.go_on()?;
                        for v in triple_variables(triple) {
                            if !vars.contains(&v) {
                                vars.push(v);
                            }
                        }
                    }
                    let width = vars.len();
                    self.consumed(result);
                    return Ok(Solutions {
                        vars,
                        table: IdTable::new(width),
                        ordered: false,
                    });
                }
            }
        }
        let counts: Vec<u64> = scans.iter().map(|s| self.counted(s)).collect();
        // A conjunct runs once its variables are bound: by a scan, or by the seed where no
        // row leaves them unbound (a column alone isn't enough: an OPTIONAL may have left
        // it empty).
        let mut bound: Vec<Variable> = result
            .vars
            .iter()
            .enumerate()
            .filter(|&(c, _)| !result.table.column(c).contains(&UNDEF))
            .map(|(_, v)| v.clone())
            .collect();
        // EXPLAIN's estimates, from the seed's rows on: each pattern multiplies the rows by
        // its count over the distinct values of the variables it shares (independence,
        // as the join orderer; the seed's rows taken as distinct).
        let begun = Instant::now();
        let seed_rows = result.table.len();
        let mut estimated = seed_rows as f64;
        let mut distinct: HashMap<Variable, f64> = result
            .vars
            .iter()
            .map(|v| (v.clone(), estimated.max(1.0)))
            .collect();
        let mut left: Vec<usize> = (0..scans.len()).collect();
        while !left.is_empty() {
            self.go_on()?;
            let connected = |i: &usize| {
                scans[*i].vars().iter().any(|v| result.column(v).is_some())
                    || triple_joins::link(filters, &result, &scans[*i], &self.snapshot).is_some()
            };
            let at = left
                .iter()
                .enumerate()
                .min_by_key(|(_, i)| (!connected(i), counts[**i]))
                .map(|(at, _)| at)
                .expect("not empty");
            let next = left.remove(at);
            let start = Instant::now();
            let shared: Vec<Variable> = scans[next]
                .vars()
                .into_iter()
                .filter(|v| result.column(v).is_some())
                .collect();
            let probe = !shared.is_empty() && self.index_join(result.table.len(), counts[next]);
            if self.trace.is_some() {
                let count = counts[next] as f64;
                let mut divisor = 1.0f64;
                let mut check = true;
                for v in scans[next].vars() {
                    let d = self.distinct(&scans[next], &v, counts[next]) as f64;
                    let joined = match distinct.get(&v) {
                        Some(&seen) => {
                            divisor *= seen.max(d).max(1.0);
                            seen.min(d)
                        }
                        None => {
                            check = false;
                            d
                        }
                    };
                    distinct.insert(v, joined.max(1.0));
                }
                // The orderer's bounds (`plan`): a check keeps at most its input, and a
                // fraction of a row is one.
                let before = estimated;
                estimated = estimated * count / divisor;
                if check {
                    estimated = estimated.min(before);
                }
                if estimated > 0.0 {
                    estimated = estimated.max(1.0);
                }
                for d in distinct.values_mut() {
                    *d = d.min(estimated.max(1.0));
                }
            }
            let through = triple_joins::link(filters, &result, &scans[next], &self.snapshot)
                .and_then(|link| self.linked_rows(&result, &link).map(|rows| (link, rows)));
            let triple = through.is_some();
            result = if let Some((link, rows)) = through {
                self.triple_join(result, &scans[next], counts[next], &link, rows)?
            } else if probe {
                self.probe_join(result, &scans[next], &shared)?
            } else {
                let scanned = self.scan(&scans[next], shared.first())?;
                self.join(result, scanned)?
            };
            if self.trace.is_some() {
                let operator = match (triple, probe) {
                    (true, _) => "triple term join",
                    (false, true) => "index join",
                    (false, false) => "join",
                };
                let rows = result.table.len();
                let estimate = Some(estimated.round() as u64);
                let mut detail = triples[next].to_string();
                if probe && !triple {
                    detail = self.probed_detail(detail);
                }
                self.note(operator, detail, estimate, rows, start);
            }
            for v in scans[next].vars() {
                if !bound.contains(&v) {
                    bound.push(v);
                }
            }
            result = self.filter_among(result, filters, &bound)?;
        }
        if self.trace.is_some() {
            let detail = format!("{} pattern(s) from {seed_rows} rows", triples.len());
            let estimate = Some(estimated.round() as u64);
            self.note("sideways", detail, estimate, result.table.len(), begun);
        }
        Ok(result)
    }

    /// The matches of `scan` in the object `ranges` of `permutation`, for planning: exact
    /// for a few ranges. For many (the terms a dictionary string test passed), a seek per
    /// range costs more than the scan it plans (YAGO q10: 655 k ranges, 100 ms of seeks),
    /// so the count is estimated: the widest ranges, which can hold most of the matches,
    /// are counted exactly and an even sample of the others stands for them. The
    /// evaluation reads the ranges themselves, so an estimate only moves the plan.
    fn count_ranges(
        &self,
        scan: &ScanPattern,
        permutation: Permutation,
        ranges: &[(TermId, TermId)],
    ) -> u64 {
        #[cfg(test)]
        index_asked();
        let pattern = scan.quad_pattern();
        let count = |&(low, high): &(TermId, TermId)| {
            self.snapshot
                .count_range_in(self.model, &pattern, permutation, low, high)
                .unwrap_or(0)
        };
        if ranges.len() < MANY_RANGES {
            return ranges.iter().map(count).sum();
        }
        let width = |&(low, high): &(TermId, TermId)| high.raw() - low.raw();
        let mut by_width: Vec<&(TermId, TermId)> = ranges.iter().collect();
        let widest = MANY_RANGES / 2;
        by_width.select_nth_unstable_by_key(widest, |range| std::cmp::Reverse(width(range)));
        let (wide, rest) = by_width.split_at(widest);
        let exact: u64 = wide.iter().map(|range| count(range)).sum();
        let step = rest.len().div_ceil(MANY_RANGES - widest);
        let (sampled, sum) = rest
            .iter()
            .step_by(step)
            .fold((0u64, 0u64), |(n, sum), range| (n + 1, sum + count(range)));
        let estimate = exact + (sum as f64 * rest.len() as f64 / sampled as f64).round() as u64;
        estimate.min(self.snapshot.estimate_in(self.model, &pattern))
    }

    /// Applies, and removes from `filters`, the conjuncts whose variables `solutions` binds.
    fn filter_bound(
        &self,
        solutions: Solutions,
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        let bound = solutions.vars.clone();
        self.filter_among(solutions, filters, &bound)
    }

    /// Applies, and removes from `filters`, the conjuncts whose variables are all in `bound`.
    fn filter_among(
        &self,
        mut solutions: Solutions,
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
        bound: &[Variable],
    ) -> NativeResult<Solutions> {
        let mut index = 0;
        while index < filters.len() {
            // Names held together wait for their values ([`Self::filled`]).
            let (conjunct, names) = &filters[index];
            if !names.iter().all(|v| bound.contains(v)) || search::holds(conjunct) {
                index += 1;
                continue;
            }
            let (conjunct, _) = filters.remove(index);
            let start = Instant::now();
            let estimate = filtered(solutions.table.len(), conjunct);
            solutions = self.filter(solutions, conjunct)?;
            if self.trace.is_some() {
                let rows = solutions.table.len();
                self.note("filter", conjunct.to_string(), estimate, rows, start);
            }
        }
        Ok(solutions)
    }

    /// The order in which to join a BGP's patterns ([`plan`]; `counts` are exact). Two
    /// patterns start with the smaller one; larger BGPs are planned with distinct counts.
    /// The rows after each step are estimated where `estimated` asks (or the order
    /// depends on them): a two-pattern BGP run without EXPLAIN skips its model. Planning
    /// observes the query's cancellation as evaluating does ([`Self::order_inputs`]).
    /// With the order, the lists its overlap counts read where `read` asks ([`Reads`]):
    /// `bgp`'s own planning, which hands them to its steps.
    fn join_order(
        &self,
        scans: &[ScanPattern],
        counts: &[u64],
        links: &[(Variable, Vec<Variable>)],
        estimated: bool,
        read: bool,
    ) -> NativeResult<(plan::Plan, Reads)> {
        if scans.is_empty() {
            let plan = plan::Plan {
                order: Vec::new(),
                rows: Vec::new(),
                cost: 0.0,
                work: 0,
            };
            return Ok((plan, Reads::default()));
        }
        let mut order: Vec<usize> = (0..scans.len()).collect();
        order.sort_by_key(|&i| counts[i]);
        if scans.len() <= 2 && !estimated {
            let rows = vec![f64::NAN; order.len()];
            let plan = plan::Plan {
                order,
                rows,
                cost: 0.0,
                work: 0,
            };
            return Ok((plan, Reads::default()));
        }
        let mut vars: Vec<Variable> = Vec::new();
        let (inputs, reads) = self.plan_inputs(scans, counts, links, &mut vars, read);
        if scans.len() <= 2 {
            // The smaller pattern first; the join's rows by the orderer's model (a star's
            // pair by the characteristic sets, an edge and a star on its object by the
            // characteristic pairs, a check bounded by the rows it checks).
            let along = |sets: Option<&CharacteristicSets>, budget: usize| {
                plan::along(&inputs, vars.len(), PROBE_FACTOR, sets, budget, &order)
            };
            return Ok((self.with_sets(&inputs, &along)?, reads));
        }
        Ok((self.order_inputs(&inputs, vars.len())?, reads))
    }

    /// The join orderer's order of `inputs` over `variables` variables, with the
    /// characteristic sets where an input is part of a star ([`Self::with_sets`]). Cancelled
    /// with the query: the orderer asks at every step, so a large pattern's planning ends at
    /// the deadline.
    fn order_inputs(&self, inputs: &[plan::Input], variables: usize) -> NativeResult<plan::Plan> {
        let order = |sets: Option<&CharacteristicSets>, budget: usize| {
            self.plan_within(inputs, variables, sets, budget)
        };
        self.with_sets(inputs, &order)
    }

    /// The search for the order of `inputs` ([`plan::within`]), within the query's effort and
    /// cancelled with it.
    fn plan_within(
        &self,
        inputs: &[plan::Input],
        variables: usize,
        sets: Option<&CharacteristicSets>,
        budget: usize,
    ) -> Result<plan::Plan, plan::Stopped> {
        let token = self.cancellation.as_ref();
        let stop = || token.is_some_and(CancellationToken::is_cancelled);
        let effort = &self.effort;
        plan::within(inputs, variables, PROBE_FACTOR, sets, budget, effort, &stop)
    }

    /// `planning` of `inputs`: the plain plan (without the characteristic sets) first, and a
    /// BGP is refined by the sets only where the work that plan expects admits it
    /// ([`plan::admits`]): every other BGP keeps its plain plan and never asks for the
    /// statistics. Admitted, it is searched with the sets within a budget that follows that
    /// work ([`plan::budget_for`]; one policy for every path that plans: scans, and scans with
    /// paths), and only where an input is part of an open star ([`plan::Star::open`]): without
    /// one, the search would make the plain plan again. A BGP kept from the sets gets its plain
    /// plan without a note: that is the normal case. One whose set search passes its budget gets
    /// the plain plan too, noted for EXPLAIN ([`WITHOUT_SETS`]): the sets were wanted and the
    /// budget stopped them. A query cancelled in or between its plannings fails (a
    /// fixed order's planning doesn't ask, so each is checked after), and isn't planned again.
    fn with_sets(
        &self,
        inputs: &[plan::Input],
        planning: &Planning<'_>,
    ) -> NativeResult<plan::Plan> {
        // Read only by EXPLAIN's notes: no clock for a query that isn't explained.
        let start = self.trace.is_some().then(Instant::now);
        let cancelled = || {
            self.cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        };
        // A cancelled query plans nothing.
        if cancelled() {
            return Err(QueryEvaluationError::Cancelled.into());
        }
        let mut plain = match planning(None, 0) {
            Ok(planned) if !cancelled() => planned,
            Ok(_) | Err(plan::Stopped::Cancelled) => {
                return Err(QueryEvaluationError::Cancelled.into());
            }
            Err(plan::Stopped::Budget { .. }) => unreachable!("no sets, no work on them"),
        };
        // Only an open star's patterns are estimated from the sets.
        if !inputs.iter().any(|i| i.star.is_some_and(|s| s.open())) {
            return Ok(plain);
        }
        let expected = plan::expected_work(&plain);
        if !plan::admits(expected) {
            return Ok(plain);
        }
        // Asking for the statistics may build them, or wait for a build, and takes no
        // cancellation of its own: a cancelled query doesn't ask, and one cancelled while it
        // asked fails, whether the statistics came back or not.
        let sets = self.snapshot.characteristic_sets_in(self.model);
        #[cfg(test)]
        let sets = sets.filter(|_| {
            STATISTICS_ASKED.with_borrow(|asked| asked.as_ref().is_none_or(|asked| asked()))
        });
        if cancelled() {
            return Err(QueryEvaluationError::Cancelled.into());
        }
        let Some(sets) = sets else {
            return Ok(plain);
        };
        let budget = plan::budget_for(expected);
        // The search asks for the cancellation at its steps, and can pass the budget before
        // its first (a greedy search's starts): the query's cancellation comes first.
        // A fixed order's planning doesn't ask: a query cancelled while it planned fails too.
        let work = match planning(Some(&*sets), budget) {
            Ok(planned) if !cancelled() => return Ok(planned),
            Err(plan::Stopped::Budget { work }) if !cancelled() => work,
            Ok(_) | Err(_) => return Err(QueryEvaluationError::Cancelled.into()),
        };
        #[cfg(test)]
        REPLANS.set(REPLANS.get() + 1);
        plain.work = work;
        if let Some(start) = start {
            let detail = format!(
                "{} patterns planned without characteristic sets: \
                 estimate budget of {budget} passed after {work}",
                inputs.len(),
            );
            self.note(WITHOUT_SETS, detail, None, 0, start);
        }
        Ok(plain)
    }

    /// The join orderer's inputs for `scans` with their `counts`: distinct values per
    /// variable (numbered by their place in `vars`, which gets the new ones), stars and
    /// edges for the characteristic sets and pairs. A pattern that binds every variable a
    /// link's other side reads (`triple_joins::planned`) also has the link's variable, as
    /// many values as matches: the link joins it to the patterns that bind that variable.
    /// The overlaps are counted only where `read` asks, with the lists read for them
    /// ([`Self::overlaps`]), against the cost of the plan these inputs give without them.
    fn plan_inputs(
        &self,
        scans: &[ScanPattern],
        counts: &[u64],
        links: &[(Variable, Vec<Variable>)],
        vars: &mut Vec<Variable>,
        read: bool,
    ) -> (Vec<plan::Input>, Reads) {
        let mut index_of = |v: Variable| variable_index(vars, v);
        // Each pattern's variables, read once for the overlaps and its input.
        let own: Vec<Vec<Variable>> = scans.iter().map(ScanPattern::vars).collect();
        let mut inputs: Vec<plan::Input> = scans
            .iter()
            .zip(counts)
            .zip(&own)
            // Stopped, the rest is left out: [`Self::with_sets`] plans nothing then.
            .take_while(|_| !stopped(self.cancellation.as_ref()))
            .map(|((scan, &count), own)| {
                let star = match &scan.slots[0] {
                    Slot::Var(v) => self.star(scan, count, index_of(v.clone())),
                    _ => None,
                };
                let edge_object = match (&star, &scan.slots[2]) {
                    (Some(_), Slot::Var(o)) if scan.slots[0] != scan.slots[2] => {
                        Some(index_of(o.clone()))
                    }
                    _ => None,
                };
                let linked: Vec<Variable> = links
                    .iter()
                    .filter(|(v, read)| !own.contains(v) && read.iter().all(|r| own.contains(r)))
                    .map(|(v, _)| v.clone())
                    .collect();
                let mut input_vars: Vec<(usize, u64)> = own
                    .iter()
                    .map(|v| {
                        let d = self.distinct(scan, v, count).min(count);
                        (index_of(v.clone()), d)
                    })
                    .collect();
                for v in linked {
                    let at = index_of(v);
                    if input_vars.iter().all(|&(i, _)| i != at) {
                        input_vars.push((at, count));
                    }
                }
                plan::Input {
                    count,
                    edge_object,
                    vars: input_vars,
                    star,
                    overlaps: Vec::new(),
                }
            })
            .collect();
        // The plain plan's cost: these inputs ordered on their counts alone, without the
        // characteristic sets (as `with_sets` first plans them). `None` if cancelled.
        let plain_cost = || {
            let plain = self.plan_within(&inputs, vars.len(), None, 0);
            plain.ok().map(|plain| plain.cost)
        };
        let (overlaps, reads) = self.overlaps(scans, &own, counts, read, plain_cost);
        for (input, overlaps) in inputs.iter_mut().zip(overlaps) {
            input.overlaps = overlaps;
        }
        (inputs, reads)
    }

    /// Per pattern of `scans` with one variable, the values it has in common with each
    /// other such pattern on the same variable ([`plan::Input::overlaps`]), and the lists
    /// read for them, kept for the steps that read the same data ([`Reads`]). Only where
    /// `read` asks (`bgp`'s own planning, without a LIMIT or forced index joins): path
    /// ordering and estimates plan with counts alone, as for a pair never counted.
    ///
    /// Admitted against the plan's expected work, per BGP: at most `plain_cost` values
    /// decoded for the whole BGP (the cost of its plain plan, planned on its counts alone: the
    /// rows its steps read, a probe counting as `PROBE_COST`, and the rows they make; reading
    /// the lists may at most double the work the plan expects), and at most
    /// [`plan::OVERLAP_VALUES`], in at most [`reads::MAX_LISTS`] lists. The plain plan is made
    /// only for a BGP with a candidate pair, and the candidates are stored only within the
    /// optional part's room. The pairs are read in order of their patterns' own counts,
    /// smallest first, a list read for an earlier pair counting once. Each list is read
    /// sorted from the index a column at a time and charged to the query's budget. A pattern the index can't give so, or a read the budget
    /// refuses, has no count with any other: the plan keeps its plain estimate (D16-575).
    /// `vars` are each pattern's variables ([`ScanPattern::vars`]).
    fn overlaps(
        &self,
        scans: &[ScanPattern],
        vars: &[Vec<Variable>],
        counts: &[u64],
        read: bool,
        plain_cost: impl FnOnce() -> Option<f64>,
    ) -> (Vec<Vec<(usize, u64)>>, Reads) {
        let mut out = vec![Vec::new(); scans.len()];
        if !read {
            return (out, Reads::default());
        }
        // The single-variable patterns: their variable and its position.
        let single: Vec<Option<(&Variable, usize)>> = scans
            .iter()
            .zip(vars)
            .map(|(scan, vars)| {
                let [v] = &vars[..] else {
                    return None;
                };
                if !scan.in_default_graph() || scan.repeats_variable() {
                    return None;
                }
                let position = (0..3).find(|&c| scan.slots[c].is_var(v))?;
                Some((v, position))
            })
            .collect();
        // Pairs of patterns: cancelled, the rest is left out, here or below, so the lists are
        // complete only for a run that isn't cancelled; the orderer that reads them reports
        // the cancellation. Asked per pattern: the pairs are n²/2.
        let cancelled = || {
            self.cancellation
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        };
        // The candidate pairs: two patterns on one variable, within OVERLAP_VALUES as planned
        // and by their patterns' own counts, the rows a read decodes (a filter's or a range's
        // share is read whole). The own counts are taken once each, only for pairs small as
        // planned.
        let most = plan::OVERLAP_VALUES;
        let mut own: Vec<Option<u64>> = vec![None; scans.len()];
        // The pairs are kept in a vector charged to the optional part, each growth charged
        // beside the storage it replaces (a reallocation holds both), and freed before its
        // charge is released: n patterns on one variable make n²/2 pairs, more than any
        // request's room. Refused, the BGP plans with its
        // counts alone, as for a pair the allowance leaves out. Made at the first pair: most
        // BGPs have none.
        let mut optional: Option<Arc<Budget>> = None;
        let mut pairs: Option<ChargedVec<(u64, usize, usize)>> = None;
        for i in 0..scans.len() {
            if cancelled() {
                return (out, Reads::default());
            }
            let Some((a, _)) = single[i] else {
                continue;
            };
            for j in i + 1..scans.len() {
                let Some((b, _)) = single[j] else {
                    continue;
                };
                if a != b || counts[i].saturating_add(counts[j]) > most {
                    continue;
                }
                let mut size = |k: usize| {
                    *own[k].get_or_insert_with(|| {
                        self.snapshot
                            .estimate_in(self.model, &scans[k].quad_pattern())
                    })
                };
                let both = size(i).saturating_add(size(j));
                if both > most {
                    continue;
                }
                let kept = pairs.get_or_insert_with(|| {
                    let part =
                        optional.get_or_insert_with(|| Arc::new(self.memory.optional_part()));
                    ChargedVec::new(Arc::clone(part))
                });
                if kept.push((both, i, j)).is_err() {
                    return (out, Reads::default());
                }
            }
        }
        // None (most BGPs): no list to read, nothing to charge, no plain plan made.
        let Some(mut pairs) = pairs else {
            return (out, Reads::default());
        };
        // The allowance: the plain plan's cost, at most OVERLAP_VALUES (NaN gives 0).
        let Some(cost) = plain_cost() else {
            return (out, Reads::default());
        };
        let allowance = cost.clamp(0.0, most as f64) as u64;
        pairs.sort_unstable();
        if cancelled() {
            return (out, Reads::default());
        }
        // The pairs admitted, and the lists they read, each counted once: at most MAX_LISTS
        // lists, so at most as many pairs as two of them make, plus one per list.
        let (mut lists, mut admitted, mut decoded) = (Vec::new(), Vec::new(), 0u64);
        for (n, &(_, i, j)) in pairs.iter().enumerate() {
            if n % 4096 == 4095 && cancelled() {
                return (out, Reads::default());
            }
            let new: Vec<usize> = [i, j].into_iter().filter(|k| !lists.contains(k)).collect();
            let more: u64 = new.iter().map(|&k| own[k].unwrap_or(0)).sum();
            if decoded.saturating_add(more) > allowance
                || lists.len() + new.len() > reads::MAX_LISTS
            {
                continue;
            }
            decoded += more;
            lists.extend(new);
            admitted.push((i, j));
        }
        // The candidates are freed, then their charge released, before a list is read.
        drop(pairs);
        // Planning can do without the lists: their charges go to an optional part, whose
        // refusals mark only itself, never the request.
        let optional = optional.expect("made with the first pair");
        let Some(mut reads) = Reads::with_room(&optional, lists.len()) else {
            return (out, Reads::default());
        };
        for &k in &lists {
            if cancelled() {
                break;
            }
            let (v, position) = single[k].expect("a listed pattern has one variable");
            if let Some(list) = self.read_list(&optional, &scans[k], k, v, position) {
                reads.keep(list);
            }
        }
        // A read the optional part refused: no list of this building counts, so no overlap
        // comes of a callee that went on past a refusal (a documented rule of use).
        // The buffer's refusal comes later and leaves the counts.
        if optional.refused() {
            return (out, Reads::default());
        }
        // The counts, and the shared values of the pair with the fewest: the likeliest start.
        // Each pair is merged once, its values written as they are counted; a pair's are
        // dropped as soon as another has fewer.
        let mut fewest: Option<(u64, Option<Buffer>)> = None;
        for &(i, j) in &admitted {
            let (Some(x), Some(y)) = (reads.list(i), reads.list(j)) else {
                continue;
            };
            let (both, buffer) = self.shared(&optional, x, y, (i, j));
            out[i].push((j, both));
            out[j].push((i, both));
            if fewest.as_ref().is_none_or(|(least, _)| both < *least) {
                fewest = Some((both, buffer));
            }
        }
        if let Some((_, Some(buffer))) = fewest {
            reads.set_buffer(buffer);
        }
        (out, reads)
    }

    /// Pattern `pattern`'s list (`scan`'s column of its one variable `v`, at `position`):
    /// the read the execution's [`Self::scan`] makes on the column path, sorted on `v`. The
    /// one place planning reads a list. It reads on `optional`, the optional part
    /// ([`nrese_exec::Envelope::optional_part`]): a
    /// refusal ends the read with its error and marks only that part, never the request
    /// ([`Budget::refused`]). The read qualifies: it ends complete or with the error.
    fn read_list(
        &self,
        optional: &Arc<Budget>,
        scan: &ScanPattern,
        pattern: usize,
        v: &Variable,
        position: usize,
    ) -> Option<List> {
        #[cfg(test)]
        LIST_READS.set(LIST_READS.get() + 1);
        // A column at a time where the index allows (a few ns a value; a quad at a time
        // took 50: LUBM-10 q11 0.06 → 0.18 ms). Only a column read is a list: charged
        // before it decodes, and complete or refused. Where the index can't give the pattern
        // so (an equality expansion, several runs, deletions) a read quad by quad would hold
        // it uncharged, and an expansion the budget stops would end as if complete
        // (D16-575): no list, as for a refusal; the plan goes without.
        let decoded = self.snapshot.scan_columns_in(
            self.model,
            &scan.quad_pattern(),
            scan.permutation_for(Some(v)),
            &[position],
            0..usize::MAX,
            optional,
            &self.read_stop(),
        );
        let (mut columns, held) = match decoded {
            Ok(Some(columns)) => columns.into_parts(),
            // Cancelled too: the orderer asks before it plans, and ends the query
            // ([`Self::with_sets`]).
            Ok(None) | Err(_) => return None,
        };
        Some(List {
            pattern,
            values: columns.pop()?,
            held: Reservation::adopt(Arc::clone(optional), held.transfer()),
        })
    }

    /// The values the sorted lists `x` and `y` of the patterns `pair` share: their count, and
    /// the values themselves, written in the same merge, as the pair's buffer. The buffer is
    /// reserved on `optional` for the smaller list's length (a length already held, at most
    /// [`reads::BUFFER_VALUES`]) before it is written, and what the count leaves unused is
    /// freed, then released. Where that length is past [`reads::BUFFER_VALUES`] or the
    /// reservation is refused, the pair is only counted: no buffer, no error, no refusal
    /// marked on the request.
    fn shared(
        &self,
        optional: &Arc<Budget>,
        x: &[u64],
        y: &[u64],
        pair: (usize, usize),
    ) -> (u64, Option<Buffer>) {
        let most = x.len().min(y.len());
        #[cfg(test)]
        if !BUFFERS.get() {
            return (sorted_overlap(x, y), None);
        }
        if most > reads::BUFFER_VALUES {
            return (sorted_overlap(x, y), None);
        }
        let mut held = Reservation::new(Arc::clone(optional));
        if held.charge(most * size_of::<u64>()).is_err() {
            return (sorted_overlap(x, y), None);
        }
        let mut values = Vec::with_capacity(most);
        let (mut a, mut b) = (0, 0);
        while a < x.len() && b < y.len() {
            match x[a].cmp(&y[b]) {
                std::cmp::Ordering::Less => a += 1,
                std::cmp::Ordering::Greater => b += 1,
                std::cmp::Ordering::Equal => {
                    // Counted once, as `sorted_overlap` counts it.
                    let value = x[a];
                    values.push(value);
                    while a < x.len() && x[a] == value {
                        a += 1;
                    }
                    while b < y.len() && y[b] == value {
                        b += 1;
                    }
                }
            }
        }
        values.shrink_to_fit();
        held.release((most - values.len()) * size_of::<u64>());
        let both = values.len() as u64;
        let buffer = Buffer { pair, values, held };
        (both, Some(buffer))
    }

    /// `scan` (with `count` matches) as part of a star on its subject (the variable with
    /// index `subject`): a variable subject and a constant predicate in the default graph.
    /// A constant object keeps the share of the predicate's statements it matches.
    fn star(&self, scan: &ScanPattern, count: u64, subject: usize) -> Option<plan::Star> {
        let (Slot::Var(_), Slot::Const(predicate)) = (&scan.slots[0], &scan.slots[1]) else {
            return None;
        };
        if !scan.in_default_graph() {
            return None;
        }
        let selectivity = match &scan.slots[2] {
            Slot::Var(_) => 1.0,
            _ => {
                let mut free = scan.clone();
                free.slots[2] = Slot::Var(Variable::new_unchecked("_star_object"));
                let all = self.snapshot.estimate_in(self.model, &free.quad_pattern());
                if all == 0 {
                    0.0
                } else {
                    count as f64 / all as f64
                }
            }
        };
        Some(plan::Star {
            subject,
            predicate: predicate.raw(),
            selectivity,
        })
    }

    /// Distinct values of `var` among `scan`'s `count` matches: the engine's statistics
    /// where an index order puts `var` right after the constants, else `count`; kept for the
    /// query (`distinct_counts`). Their walk stops with the query: then `count`,
    /// nothing kept, and the planner's next check of the cancellation ends the query.
    fn distinct(&self, scan: &ScanPattern, var: &Variable, count: u64) -> u64 {
        const CANDIDATES: [Permutation; 4] = [
            Permutation::Gspo,
            Permutation::Gpos,
            Permutation::Gosp,
            Permutation::Gpso,
        ];
        if !scan.in_default_graph() {
            return count;
        }
        let mut positions = (0..4).filter(|&c| scan.slots[c].is_var(var));
        let (Some(position), None) = (positions.next(), positions.next()) else {
            return count;
        };
        // `var` alone: each match has a value of its own.
        if !scan
            .slots
            .iter()
            .any(|s| matches!(s, Slot::Var(v) if v != var))
        {
            return count;
        }
        let bound = |c: usize| c == 3 || matches!(scan.slots[c], Slot::Const(_));
        CANDIDATES
            .iter()
            .find(|p| {
                let order = p.order();
                let prefix = order.iter().take_while(|&&c| bound(c)).count();
                order[prefix] == position && order[prefix + 1..].iter().all(|&c| !bound(c))
            })
            .and_then(|&p| {
                let key = (scan.quad_pattern(), p);
                if let Some(&kept) = self.distinct_counts.borrow().get(&key) {
                    return kept;
                }
                let going = |#[cfg_attr(not(test), expect(unused_variables))] units: u64| {
                    #[cfg(test)]
                    DISTINCT_ASKED.with_borrow(|asked| {
                        if let Some(asked) = asked {
                            asked(units);
                        }
                    });
                    !self
                        .cancellation
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                };
                let distinct = self
                    .snapshot
                    .distinct_estimate_in(self.model, &key.0, p, &going)
                    .ok()?;
                // Refused, nothing is kept: the next plan asks the snapshot again.
                let _ = self.distinct_counts.borrow_mut().insert(key, distinct);
                distinct
            })
            .map_or(count, |d| d.min(count))
    }

    /// `scans` as a worst-case-optimal join's patterns over their variables, if they are a
    /// cyclic BGP the executor joins so: at least three patterns, all in the default graph. `None`
    /// for a stopped request too, whose planning then ends it.
    fn cyclic_patterns(
        &self,
        scans: &[ScanPattern],
    ) -> Option<(Vec<Variable>, Vec<[wcoj::Pos; 3]>)> {
        if scans.len() < 3 || !scans.iter().all(ScanPattern::in_default_graph) {
            return None;
        }
        let mut vars: Vec<Variable> = Vec::new();
        for scan in scans {
            self.go_on().ok()?;
            for v in scan.vars() {
                if !vars.contains(&v) {
                    vars.push(v);
                }
            }
        }
        let patterns: Option<Vec<[wcoj::Pos; 3]>> = scans
            .iter()
            .map(|scan| {
                self.go_on().ok()?;
                // Default-graph patterns only: the graph is constant.
                Some([0, 1, 2].map(|c| match &scan.slots[c] {
                    Slot::Const(id) => wcoj::Pos::Const(id.raw()),
                    Slot::Var(v) => {
                        wcoj::Pos::Var(vars.iter().position(|x| x == v).expect("collected above"))
                    }
                    Slot::Merged => unreachable!("only the graph position is merged"),
                }))
            })
            .collect();
        let patterns = patterns?;
        wcoj::cyclic(&patterns, vars.len()).then_some((vars, patterns))
    }

    /// The rows of a cyclic BGP ([`Self::cyclic_patterns`]) by sampling its
    /// worst-case-optimal join ([`wcoj::Query::estimate`]): independence can't see a
    /// cycle closed by a correlated pattern (LUBM-10 q9, students taking a course of
    /// their advisor: 14 estimated for 2,540). `None` if the BGP isn't one.
    fn cyclic_estimate(&self, scans: &[ScanPattern], counts: &[u64]) -> Option<f64> {
        let (vars, patterns) = self.cyclic_patterns(scans)?;
        if counts.contains(&0) {
            return Some(0.0);
        }
        let patterns: Vec<[wcoj::Pos; 3]> = patterns
            .into_iter()
            .filter(|p| p.iter().any(|x| matches!(x, wcoj::Pos::Var(_))))
            .collect();
        let width = vars.len();
        let rows = wcoj::SAMPLE_ROWS;
        let query = wcoj::Query::new(&self.snapshot, self.model, patterns, width, rows);
        Some(query.estimate(&self.read_stop()))
    }

    /// A cyclic BGP by a worst-case-optimal join ([`wcoj`]); `None` if it isn't cyclic.
    /// `estimate` is EXPLAIN's.
    fn cyclic_bgp(
        &self,
        scans: &[ScanPattern],
        counts: &[u64],
        estimate: Option<u64>,
    ) -> NativeResult<Option<Solutions>> {
        let Some((vars, patterns)) = self.cyclic_patterns(scans) else {
            return Ok(None);
        };
        let width = vars.len();
        // A pattern without matches (constants-only ones included) empties the BGP.
        if counts.contains(&0) {
            return Ok(Some(Solutions {
                vars,
                table: IdTable::new(width),
                ordered: false,
            }));
        }
        let patterns: Vec<[wcoj::Pos; 3]> = patterns
            .into_iter()
            .filter(|p| p.iter().any(|x| matches!(x, wcoj::Pos::Var(_))))
            .collect();
        let mut query = wcoj::Query::new(
            &self.snapshot,
            self.model,
            patterns,
            width,
            self.max_rows(width),
        );
        let token = self.cancellation.clone();
        let cancelled = move || token.as_ref().is_some_and(CancellationToken::is_cancelled);
        let (rows, stats) = loop {
            let mut stats = wcoj::Stats::default();
            match query.run(&cancelled, &mut stats) {
                Ok(rows) => break (rows, stats),
                Err(wcoj::Stop::Cancelled) => return Err(QueryEvaluationError::Cancelled.into()),
                Err(wcoj::Stop::TooManyRows) if self.more_rows(width, query.max_rows) => {
                    query.max_rows = self.max_rows(width);
                }
                Err(wcoj::Stop::TooManyRows) => {
                    return Err(self.too_large(query.max_rows, None, width));
                }
            }
        };
        let mut table = IdTable::new(width);
        for row in rows.chunks_exact(width) {
            table.push_row(row);
        }
        self.wcoj_step(&vars, &stats, estimate, table.len() as u64);
        Ok(Some(self.produced(Solutions {
            vars,
            table,
            ordered: false,
        })?))
    }

    /// `COUNT(*)` of a BGP that is cyclic ([`Self::cyclic_patterns`]), by its
    /// worst-case-optimal join counting instead of producing its solutions
    /// ([`wcoj::Query::count_solutions`]); `None` if it isn't one. Past what a `u64` holds,
    /// [`QueryEvaluationError::CountBeyondRange`].
    fn cyclic_count(&self, triples: &[TriplePattern]) -> NativeResult<Option<u64>> {
        if triples
            .iter()
            .any(|t| search::is_search(t, triples) || self.is_spatial(t))
        {
            return Ok(None);
        }
        let Some(scans) = triples
            .iter()
            .map(|t| self.scan_pattern(t))
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        let Some((vars, patterns)) = self.cyclic_patterns(&scans) else {
            return Ok(None);
        };
        let start = Instant::now();
        let counts: Vec<u64> = scans
            .iter()
            .map(|s| self.snapshot.estimate_in(self.model, &s.quad_pattern()))
            .collect();
        let estimate = self
            .trace
            .as_ref()
            .and_then(|_| self.cyclic_estimate(&scans, &counts))
            .map(|rows| rows.round() as u64);
        let mut stats = wcoj::Stats::default();
        let count = if counts.contains(&0) {
            nrese_engine::Count::Exact(0)
        } else {
            let patterns: Vec<[wcoj::Pos; 3]> = patterns
                .into_iter()
                .filter(|p| p.iter().any(|x| matches!(x, wcoj::Pos::Var(_))))
                .collect();
            let query =
                wcoj::Query::new(&self.snapshot, self.model, patterns, vars.len(), usize::MAX);
            let token = self.cancellation.clone();
            let cancelled = move || token.as_ref().is_some_and(CancellationToken::is_cancelled);
            match query.count_solutions(&cancelled, &mut stats) {
                Ok(count) => count,
                Err(wcoj::Stop::Cancelled) => return Err(QueryEvaluationError::Cancelled.into()),
                Err(wcoj::Stop::TooManyRows) => unreachable!("a count keeps no rows"),
            }
        };
        if self.trace.is_some() {
            self.wcoj_step(&vars, &stats, estimate, count.at_least());
            let detail = triples.iter().map(ToString::to_string).collect::<Vec<_>>();
            let rows = count.at_least() as usize;
            self.note("wcoj", detail.join(" . "), estimate, rows, start);
        }
        exact_count(count).map(Some)
    }

    /// EXPLAIN's step for a worst-case-optimal join: its variable order with each one's
    /// candidates, its checks, and for a count the variables counted rather than bound.
    fn wcoj_step(&self, vars: &[Variable], stats: &wcoj::Stats, estimate: Option<u64>, rows: u64) {
        let Some(trace) = &self.trace else {
            return;
        };
        let load = |n: &AtomicUsize| n.load(AtomicOrdering::Relaxed);
        let order: Vec<String> = stats
            .order
            .iter()
            .zip(&stats.candidates)
            .map(|(&v, n)| format!("{} ({} candidates)", vars[v], load(n)))
            .collect();
        let counted = match stats.counted_after {
            Some(depth) if depth < stats.order.len() => {
                let rest: Vec<String> = stats.order[depth..]
                    .iter()
                    .map(|&v| vars[v].to_string())
                    .collect();
                format!(", {} counted as a forest", rest.join(", "))
            }
            _ => String::new(),
        };
        trace.borrow_mut().push(PlanStep {
            depth: self.depth.get() + 1,
            operator: "wcoj order".to_owned(),
            detail: format!(
                "{} | {} lookups ({} seeks, {} from the root), {} candidates skipped{counted}",
                order.join(", "),
                load(&stats.lookups),
                load(&stats.seeks),
                load(&stats.roots),
                load(&stats.skipped)
            ),
            estimated_rows: estimate,
            rows,
            micros: 0,
            cache: None,
        });
    }

    /// `DESCRIBE` (its answer is implementation-defined, §16.4): each term the solutions bind, once, with the
    /// statements of the default graph it is the subject of; a blank node such a statement
    /// has as its object is described in turn.
    fn describe(&self, solutions: &Solutions) -> NativeResult<Vec<nrese_rdf::Triple>> {
        #[cfg(test)]
        graph_tests::checkpoint();
        self.check()?;
        let (predicate, object) = (
            internal::variable("described", "predicate"),
            internal::variable("described", "object"),
        );
        let Some(graph) = self.graph_slot() else {
            return Ok(Vec::new());
        };
        let table = &solutions.table;
        let mut described = ChargedMap::new(&*self.budget);
        let mut todo = ChargedVec::new(&*self.budget);
        // The decoded payloads stay charged with the output, just as CONSTRUCT's do.
        // One thread, with no sibling payload grant: the whole spare.
        // Declared before `out` so the triples are freed before their payload charge.
        let mut kept = Grant::with_workers(&*self.budget, 1);
        let mut out = ChargedVec::new(&*self.budget);
        for row in 0..table.len() {
            self.check()?;
            for column in 0..table.width() {
                let id = table.get(row, column);
                if id != UNDEF
                    && computed_index(id).is_none()
                    && described
                        .get_or_insert_with(id, || ())
                        .map_err(QueryEvaluationError::MemoryLimit)?
                        .1
                {
                    todo.push(id).map_err(QueryEvaluationError::MemoryLimit)?;
                }
            }
            while let Some(node) = todo.last().copied() {
                todo.truncate(todo.len() - 1);
                self.check()?;
                let Some(subject) = self
                    .term(node)
                    .and_then(|t| nrese_rdf::NamedOrBlankNode::try_from(t).ok())
                else {
                    continue;
                };
                let scan = ScanPattern {
                    slots: [
                        Slot::Const(TermId::from_raw(node)),
                        Slot::Var(predicate.clone()),
                        Slot::Var(object.clone()),
                        graph.clone(),
                    ],
                };
                let statements = self.scan(&scan, None)?;
                let (p_column, o_column) = (
                    statements.column(&predicate).expect("scanned"),
                    statements.column(&object).expect("scanned"),
                );
                for r in 0..statements.table.len() {
                    if r % 256 == 0 {
                        self.check()?;
                    }
                    let o_id = statements.table.get(r, o_column);
                    let (Some(Term::NamedNode(p)), Some(o)) = (
                        self.term(statements.table.get(r, p_column)),
                        self.term(o_id),
                    ) else {
                        continue;
                    };
                    if o.is_blank_node()
                        && described
                            .get_or_insert_with(o_id, || ())
                            .map_err(QueryEvaluationError::MemoryLimit)?
                            .1
                    {
                        todo.push(o_id).map_err(QueryEvaluationError::MemoryLimit)?;
                    }
                    let triple = nrese_rdf::Triple::new(subject.clone(), p, o);
                    kept.take(triple_heap(&triple))
                        .map_err(QueryEvaluationError::MemoryLimit)?;
                    out.push(triple)
                        .map_err(QueryEvaluationError::MemoryLimit)?;
                }
                self.consumed(statements);
            }
        }
        self.check()?;
        let (out, capacity) = out.into_parts();
        capacity.transfer();
        kept.transfer();
        Ok(out)
    }

    /// The graph position of a triple pattern in the active graph; `None` if the graph
    /// holds nothing.
    fn graph_slot(&self) -> Option<Slot> {
        Some(match &*self.graph.borrow() {
            GraphScope::Default => Slot::Const(TermId::DEFAULT_GRAPH),
            GraphScope::Union => Slot::Merged,
            GraphScope::Named(id) => Slot::Const(*id),
            GraphScope::Variable(v) => Slot::Var(v.clone()),
            GraphScope::Missing => return None,
        })
    }

    fn scan_pattern(&self, triple: &TriplePattern) -> Option<ScanPattern> {
        let slot = |term: &TermPattern| -> Option<Slot> {
            Some(match term {
                TermPattern::Variable(v) => Slot::Var(v.clone()),
                TermPattern::BlankNode(b) => Slot::Var(internal::blank_variable(b)),
                TermPattern::NamedNode(n) => Slot::Const(self.lookup_const(n.as_ref().into())?),
                TermPattern::Literal(l) => Slot::Const(self.lookup_const(l.as_ref().into())?),
                TermPattern::Triple(t) => {
                    let term: Term = nrese_rdf::Triple::try_from(t.as_ref().clone()).ok()?.into();
                    Slot::Const(self.lookup_const(term.as_ref())?)
                }
            })
        };
        let predicate = match &triple.predicate {
            NamedNodePattern::Variable(v) => Slot::Var(v.clone()),
            NamedNodePattern::NamedNode(n) => Slot::Const(self.lookup_const(n.as_ref().into())?),
        };
        let graph = self.graph_slot()?;
        Some(ScanPattern {
            slots: [
                slot(&triple.subject)?,
                predicate,
                slot(&triple.object)?,
                graph,
            ],
        })
    }

    /// Scans one pattern into a table, sorted on `sort_var` first when some permutation can.
    fn scan(&self, scan: &ScanPattern, sort_var: Option<&Variable>) -> NativeResult<Solutions> {
        let permutation = scan.permutation_for(sort_var);
        let open = || self.quads(scan, permutation);
        self.scan_stage(scan, permutation, &mut Default::default(), open, usize::MAX)
    }

    /// The quads `scan` matches, in `permutation`'s order.
    fn quads(
        &self,
        scan: &ScanPattern,
        permutation: Permutation,
    ) -> impl Iterator<Item = nrese_engine::EncodedQuad> + use<'_, 'a> {
        self.snapshot
            .scan_sorted_in(self.model, &scan.quad_pattern(), permutation)
            .expect("permutation_for returns a usable permutation")
    }

    /// The next `most` rows of [`Self::scan`], behind those `read`: as a block where one run holds
    /// them, else from the quads that `open` gives, kept for the next stage. Asserted and inferred
    /// blocks are merged whole.
    fn scan_stage<I: Iterator<Item = nrese_engine::EncodedQuad>>(
        &self,
        scan: &ScanPattern,
        permutation: Permutation,
        (read, quads): &mut (Read, Option<I>),
        open: impl FnOnce() -> I,
        most: usize,
    ) -> NativeResult<Solutions> {
        let pattern = scan.quad_pattern();
        let vars = scan.vars();
        let merged = scan.merged();
        // Matches in one run, none deleted: whole columns, decoded a block at a time.
        if quads.is_none() && !merged && !scan.repeats_variable() {
            let mut components = [0usize; 4];
            let mut n_components = 0usize;
            for i in 0..4 {
                if matches!(scan.slots[i], Slot::Var(_)) {
                    components[n_components] = i;
                    n_components += 1;
                }
            }
            // Charged before they are decoded ([`Snapshot::scan_columns_in`]): the table
            // takes over their charge.
            let beside;
            let block = |rows, budget| {
                let (components, stop) = (&components[..n_components], &self.read_stop());
                let model = self.model;
                self.snapshot.scan_columns_in(
                    model,
                    &pattern,
                    permutation,
                    components,
                    rows,
                    budget,
                    stop,
                )
            };
            let rows = read.rows..read.rows.saturating_add(most);
            let part = block(rows, &*self.budget).map_err(part_stopped)?;
            // Two stacks give no part, but maybe the whole: on an optional part, as without room
            // for it the rows are read one by one below, a stage at a time.
            let whole = part.is_none() && most < usize::MAX;
            debug_assert!(part.is_some() || read.rows == 0, "the whole after a part");
            let decoded = if whole {
                beside = self.memory.optional_part();
                match block(0..usize::MAX, &beside) {
                    Err(PartStop::Refused(_)) => None,
                    decoded => decoded.map_err(part_stopped)?,
                }
            } else {
                part
            };
            if let Some(columns) = decoded {
                let rows = columns.columns().first().map_or(0, Vec::len);
                read.rows += rows;
                read.more = !whole && rows == most;
                #[cfg(test)]
                SCAN_READS.set(SCAN_READS.get() + 1);
                let sorted = sorted_columns(scan, permutation, &vars);
                if vars.is_empty() {
                    let rows = exact_count(self.snapshot.count_in(self.model, &pattern))? as usize;
                    let table = IdTable::from_rows(0, std::iter::repeat_n(&[][..], rows));
                    return self.produced(Solutions {
                        vars,
                        table: table.assume_sorted_by(sorted),
                        ordered: false,
                    });
                }
                let (columns, held) = columns.into_parts();
                let held = match whole {
                    true => held.moved_to(&*self.budget),
                    false => held,
                };
                return self.holding(
                    held,
                    Solutions {
                        vars,
                        table: IdTable::from_columns(columns).assume_sorted_by(sorted),
                        ordered: false,
                    },
                );
            }
        }
        if vars.is_empty() {
            return self.scan_without_columns(scan, permutation);
        }
        let columns_of: Vec<Vec<usize>> = vars
            .iter()
            .map(|v| (0..4).filter(|&i| scan.slots[i].is_var(v)).collect())
            .collect();
        // Rows known only as they are read: each column charged before it grows.
        let mut columns = scan_columns::Columns::new(&self.budget, vars.len());
        let mut row = vec![0u64; vars.len()];
        // One count a quad, as a second one shows in a long scan: those `left` until all rows
        // wanted may be there, or until the query is asked whether to stop.
        let (mut left, mut unasked) = (0usize, 0usize);
        debug_assert!(quads.is_some() || read.rows == 0, "opened after a part");
        let open = quads.get_or_insert_with(open);
        'quads: loop {
            if left == 0 {
                let wanted = most - columns.rows();
                read.more = wanted == 0;
                if read.more {
                    break;
                }
                if unasked == 0 {
                    self.check()?;
                    unasked = 1 << 16;
                }
                left = wanted.min(unasked);
                unasked -= left;
            }
            let Some(quad) = open.next() else { break };
            left -= 1;
            let components = quad.components();
            if merged {
                if let Some(graphs) = &self.merge_set
                    && !graphs.contains(&self.snapshot, self.model, &quad)
                {
                    continue;
                }
                // Graph-last order: the copies of a statement follow each other.
                // Blank nodes keep their identity: not §13.2's RDF merge (dataset.rs).
                let statement = [components[0], components[1], components[2]];
                if read.previous == Some(statement) {
                    continue;
                }
                read.previous = Some(statement);
            }
            for (slot, positions) in row.iter_mut().zip(&columns_of) {
                let value = components[positions[0]];
                // A variable used twice in one pattern must bind the same term.
                if positions[1..].iter().any(|&p| components[p] != value) {
                    continue 'quads;
                }
                *slot = value;
            }
            columns
                .push_row(&row)
                .map_err(QueryEvaluationError::MemoryLimit)?;
        }
        read.rows += columns.rows();
        // At its end it goes: it may hold more than its rows.
        *quads = quads.take().filter(|_| read.more);
        let (table, held) = columns
            .into_table()
            .map_err(QueryEvaluationError::MemoryLimit)?;
        let table = table.assume_sorted_by(sorted_columns(scan, permutation, &vars));
        self.holding(
            held,
            Solutions {
                vars,
                table,
                ordered: false,
            },
        )
    }

    /// [`Self::scan`] of a pattern without variables, matched quad by quad: its rows hold
    /// nothing until something makes a column of them, charged as such
    /// ([`IdTable::memory_bytes`]) once they are counted.
    fn scan_without_columns(
        &self,
        scan: &ScanPattern,
        permutation: Permutation,
    ) -> NativeResult<Solutions> {
        let pattern = scan.quad_pattern();
        let merged = scan.merged();
        let mut table = IdTable::new(0);
        let quads = self
            .snapshot
            .scan_sorted_in(self.model, &pattern, permutation)
            .expect("permutation_for returns a usable permutation");
        let mut previous: Option<[u64; 3]> = None;
        for (n, quad) in quads.enumerate() {
            if n % (1 << 16) == 0 {
                self.check()?;
            }
            if merged {
                if let Some(graphs) = &self.merge_set
                    && !graphs.contains(&self.snapshot, self.model, &quad)
                {
                    continue;
                }
                // Graph-last order: the copies of a statement follow each other.
                let components = quad.components();
                let statement = [components[0], components[1], components[2]];
                if previous == Some(statement) {
                    continue;
                }
                previous = Some(statement);
            }
            table.push_row(&[]);
        }
        self.produced(Solutions {
            vars: Vec::new(),
            table,
            ordered: false,
        })
    }

    /// `solutions`, whose table `held` holds the charge of (exactly its bytes, once
    /// resized): the charge handed on with them, never released and charged again. A
    /// cancelled query fails here, as at [`Self::produced`].
    fn holding(
        &self,
        mut held: Reservation<&Budget>,
        solutions: Solutions,
    ) -> NativeResult<Solutions> {
        self.check()?;
        held.resize(solutions.table.memory_bytes())
            .map_err(QueryEvaluationError::MemoryLimit)?;
        self.transfer_table_charge(held);
        Ok(solutions)
    }

    /// Scans `scan` over `ranges` of its object (the first free component of
    /// `permutation`), in increasing order, so the output is sorted like a full scan. `counted`
    /// are its rows, where planning counted them ([`Self::count_ranges`]).
    fn scan_ranges(
        &self,
        scan: &ScanPattern,
        permutation: Permutation,
        ranges: &[(TermId, TermId)],
        counted: Option<u64>,
    ) -> NativeResult<Solutions> {
        let pattern = scan.quad_pattern();
        let vars = scan.vars();
        let columns: Vec<usize> = vars
            .iter()
            .map(|v| {
                (0..4)
                    .find(|&i| scan.slots[i].is_var(v))
                    .expect("variable of the pattern")
            })
            .collect();
        // Many ranges (the terms a dictionary string test passed): one scan of the whole
        // pattern against a bitmap of them beats a seek per range.
        if ranges.len() >= MANY_RANGES
            && let Slot::Var(object) = &scan.slots[2]
        {
            let solutions = self.scan(scan, Some(object))?;
            let column = solutions
                .column(object)
                .expect("the pattern binds its object");
            let set = IdSet::new(ranges);
            return self.reshaped(solutions, 0, |mut solutions| {
                solutions
                    .table
                    .par_retain(|table, row| set.contains(table.get(row, column)));
                solutions
            });
        }
        // Each range into the table a block and a column at a time where the index can, else quad
        // by quad; the table charged before it grows, and held for `rows` first, where they are
        // given.
        let memory = QueryEvaluationError::MemoryLimit;
        let read = |budget, rows: Option<u64>| {
            let mut out = scan_columns::Columns::new(budget, vars.len());
            out.reserve(rows.unwrap_or(0) as usize).map_err(memory)?;
            let mut row = vec![0u64; vars.len()];
            for &(low, high) in ranges {
                self.check()?;
                let table = &mut out;
                let by_column = self.snapshot.scan_range_columns_into(
                    self.model,
                    &pattern,
                    permutation,
                    low,
                    high,
                    &columns,
                    move |rows| table.rooms(rows),
                    &self.read_stop(),
                );
                if by_column.map_err(part_stopped)? {
                    continue;
                }
                let Some(quads) =
                    self.snapshot
                        .scan_range_in(self.model, &pattern, permutation, low, high)
                else {
                    return Ok(None);
                };
                for (n, quad) in quads.enumerate() {
                    if n % (1 << 16) == 0 {
                        self.check()?;
                    }
                    let components = quad.components();
                    for (slot, &c) in row.iter_mut().zip(&columns) {
                        *slot = components[c];
                    }
                    out.push_row(&row).map_err(memory)?;
                }
            }
            Ok(Some(out.into_table().map_err(memory)?))
        };
        // First on an optional part, where a refusal marks nothing. Refused as the table grew,
        // once more with it held for exactly the rows to come (fewer than [`MANY_RANGES`] are
        // counted exactly): only a read near its limit pays for the count.
        let beside = self.memory.optional_part();
        let first = match read(&beside, counted) {
            Ok(None) => return self.scan(scan, None),
            Err(NativeError::Evaluation(QueryEvaluationError::MemoryLimit(_))) => None,
            first => first?.map(|(table, part)| (table, part.moved_to(&*self.budget))),
        };
        let (table, held) = match first {
            Some(read) => read,
            None => {
                self.check()?;
                let count = || self.count_ranges(scan, permutation, ranges);
                let rows = counted.unwrap_or_else(count);
                self.check()?;
                read(&self.budget, Some(rows))?.expect("ranges, as at first")
            }
        };
        let object = vars
            .iter()
            .position(|v| scan.slots[2].is_var(v))
            .expect("ranged object");
        self.holding(
            held,
            Solutions {
                vars,
                table: table.assume_sorted_by(vec![object]),
                ordered: false,
            },
        )
    }

    /// Pattern `scan`'s scan from a list read at planning ([`reads`]): `values`, its one
    /// variable's sorted column (the table the scan on that variable makes), with their
    /// charge `held` on the optional part. The table's rows are released on the request's
    /// own part ([`Self::consumed`]): a charge is released on the part it was taken on, so
    /// the bytes move there, held by the request throughout ([`Reservation::moved_to`]).
    fn read_solutions(
        &self,
        scan: &ScanPattern,
        values: Vec<u64>,
        optional: Reservation<Arc<Budget>>,
    ) -> NativeResult<Solutions> {
        let held = optional.moved_to(&*self.budget);
        let vars = scan.vars();
        let sorted = sorted_columns(scan, scan.permutation_for(vars.first()), &vars);
        self.holding(
            held,
            Solutions {
                vars,
                table: IdTable::from_columns(vec![values]).assume_sorted_by(sorted),
                ordered: false,
            },
        )
    }

    /// The index join of `result` with `scan` on `v`, from the pattern's list: the rows
    /// whose `v` is in it. `scan` has the one variable `v`, its other components fixed, so
    /// it holds each value of `v` at most once, and its probe keeps exactly these rows,
    /// without a seek. Rows with `v` unbound join as the probe's do, by the scan.
    fn member_join(
        &self,
        result: Solutions,
        scan: &ScanPattern,
        v: &Variable,
        list: List,
    ) -> NativeResult<Solutions> {
        let List { values, held, .. } = list;
        let column = result.column(v).expect("shared");
        if has_undef(&result.table, &[column]) {
            let scanned = self.read_solutions(scan, values, held)?;
            return self.join(result, scanned);
        }
        // The retained rows' mask, a byte a row, charged as growth.
        let rows = result.table.len();
        let kept = self.reshaped(result, rows, |mut solutions| {
            solutions
                .table
                .par_retain(|table, row| values.binary_search(&table.get(row, column)).is_ok());
            solutions
        });
        drop(values);
        drop(held);
        kept
    }

    /// EXPLAIN's detail of an index nested-loop join: the pattern, its seeks in the
    /// index's runs and how many of them searched from the root.
    fn probed_detail(&self, pattern: String) -> String {
        let seeks = self.probed.get();
        format!(
            "{pattern} | {} seeks, {} from the root",
            seeks.seeks, seeks.root_searches
        )
    }

    /// Whether a pattern of about `count` statements joins `rows` rows by probing the index
    /// once per row rather than by a scan ([`PROBE_FACTOR`], [`QueryOptions::index_joins`]).
    /// In a merged default graph both read every graph's copies of a statement.
    fn index_join(&self, rows: usize, count: u64) -> bool {
        self.index_joins
            .unwrap_or_else(|| (rows as u64).saturating_mul(PROBE_FACTOR) < count)
    }

    /// Joins `result` with `scan` by probing the index once per distinct key of `result`.
    fn probe_join(
        &self,
        mut result: Solutions,
        scan: &ScanPattern,
        shared: &[Variable],
    ) -> NativeResult<Solutions> {
        let mut shared = shared.to_vec();
        if !result.ordered {
            // The keys sorted in the order the index reads the probed pattern: the probes
            // then ascend, and its cursor reads each run forward ([`Probe`]).
            let mut shape = scan.clone();
            for slot in &mut shape.slots {
                if matches!(slot, Slot::Var(v) if shared.contains(v)) {
                    *slot = Slot::Const(TermId::DEFAULT_GRAPH);
                }
            }
            let order = shape.quad_pattern().read_order();
            shared.sort_by_key(|v| {
                (0..4)
                    .filter(|&i| scan.slots[i].is_var(v))
                    .filter_map(|i| order.iter().position(|&c| c == i))
                    .min()
            });
        }
        let shared = &shared[..];
        let key_columns: Vec<usize> = shared
            .iter()
            .map(|v| result.column(v).expect("shared"))
            .collect();
        if has_undef(&result.table, &key_columns) {
            let scanned = self.scan(scan, shared.first())?;
            return self.join(result, scanned);
        }
        if !result.ordered && !result.table.is_sorted_on(&key_columns) {
            let mut scratch = Reservation::new(&*self.budget);
            self.charge(&mut scratch, sort_scratch_bytes(&result.table))?;
            result.table.sort_by(&key_columns);
        }
        let new_vars: Vec<Variable> = scan
            .vars()
            .into_iter()
            .filter(|v| result.column(v).is_none())
            .collect();
        let mut vars = result.vars.clone();
        vars.extend(new_vars.iter().cloned());
        // Where each new variable sits in a matching quad (the shared ones become constants).
        let positions: Vec<Vec<usize>> = new_vars
            .iter()
            .map(|v| (0..4).filter(|&i| scan.slots[i].is_var(v)).collect())
            .collect();
        let shared_positions: Vec<Vec<usize>> = shared
            .iter()
            .map(|v| (0..4).filter(|&i| scan.slots[i].is_var(v)).collect())
            .collect();
        let rows = result.table.len();
        // The chunks' lists (their results, then their tables and their charges apart, then the
        // tables joined) and each chunk's own column list and row buffer, a column header and a
        // value a column, charged first: the chunks grow with the input's rows. None where the
        // join runs as one.
        type Chunk<'r> = Result<(IdTable, Reservation<&'r Budget>), PartStop<ProbeStop>>;
        let chunks = match rows < 2 * PROBE_CHUNK {
            true => 0,
            false => rows.div_ceil(PROBE_CHUNK),
        };
        let entry = size_of::<(Chunk<'_>, usize)>();
        let columns = vars.len() * (size_of::<Vec<u64>>() + size_of::<u64>());
        let lists = chunks.saturating_mul(4 * entry + columns);
        // Room for them and for the table it starts with, one chunk's at the least: the cache of
        // decoded terms lets go where that has none beside it. Asked only where the row limit,
        // whose rows have room twice, shows that it may be short.
        let first = if chunks == 0 { rows } else { PROBE_CHUNK };
        let least = lists.saturating_add(first.saturating_mul(8 * vars.len()));
        let mut max_rows = self.max_rows(vars.len());
        if max_rows.saturating_mul(16 * vars.len()) < least {
            self.charge(&mut Reservation::new(&*self.budget), least)?;
            // Charged, so the process's limit has been read, if it couldn't be before.
            self.room_unread.set(false);
            max_rows = self.max_rows(vars.len());
        }
        let mut probe = Probe {
            snapshot: &self.snapshot,
            model: self.model,
            table: &result.table,
            scan,
            key_columns: &key_columns,
            shared_positions: &shared_positions,
            positions: &positions,
            graphs: self.merge_set.as_ref().filter(|_| scan.merged()),
            width: vars.len(),
            max_rows,
            seeks: std::sync::Mutex::default(),
        };
        let token = self.cancellation.clone();
        let cancelled = move || token.as_ref().is_some_and(CancellationToken::is_cancelled);
        let probed = |probe: &Probe<'_>| {
            if chunks == 0 {
                let produced = Cell::new(0);
                let count = |rows: usize| {
                    produced.set(produced.get() + rows);
                    produced.get()
                };
                probe.rows(&self.snapshot, &self.budget, 0..rows, &cancelled, &count)
            } else {
                let mut held = Reservation::new(&*self.budget);
                match held.charge(lists) {
                    Err(exceeded) => Err(ProbeStop::Memory(exceeded)),
                    Ok(()) => {
                        // The chunks through [`Parts`]: their rows counted as their own, let go
                        // with them where they run again one at a time; each reads the index with a
                        // reader of its own, on the budget its run charges, whose refusal is the
                        // chunk's ([`Snapshot::reading_within`]); and their join into one table is
                        // judged with them ([`Parts::run_and`]).
                        let as_part = |stop| match stop {
                            ProbeStop::Cancelled => PartStop::Cancelled,
                            ProbeStop::Memory(exceeded) => PartStop::Refused(exceeded),
                            ProbeStop::TooManyRows => PartStop::Other(ProbeStop::TooManyRows),
                        };
                        let operator = &self.budget;
                        let parts =
                            Parts::sharing(chunks, operator, &cancelled).map_err(ProbeStop::Memory);
                        parts.and_then(|parts| {
                            let joined = parts.run_and(
                                |part| {
                                    let i = part.index();
                                    let range = i * PROBE_CHUNK..((i + 1) * PROBE_CHUNK).min(rows);
                                    let count = |rows| part.count_rows(rows);
                                    let budget = part.shared_budget(operator);
                                    let read = probe.snapshot.reading_within(budget)?;
                                    let out =
                                        probe.rows(&read, part.budget(), range, &cancelled, &count);
                                    // A read its reader refused may have stopped short: that
                                    // refusal is the chunk's stop, before whatever the chunk met
                                    // after it (its row limit) and whatever it made. A refused
                                    // match ends the only read its reader charges (one that
                                    // expands equality classes), so the reader's is earlier.
                                    match read.read_refused() {
                                        Some(refused) => Err(PartStop::Refused(refused)),
                                        None => out.map_err(as_part),
                                    }
                                },
                                |finish, parts| probe.concat(finish, parts).map_err(as_part),
                            );
                            joined.map_err(|stop| match stop {
                                PartStop::Cancelled => ProbeStop::Cancelled,
                                PartStop::Refused(exceeded) => ProbeStop::Memory(exceeded),
                                PartStop::Other(stop) => stop,
                            })
                        })
                    }
                }
            }
        };
        let out = loop {
            match probed(&probe) {
                Err(ProbeStop::TooManyRows) if self.more_rows(vars.len(), probe.max_rows) => {
                    probe.max_rows = self.max_rows(vars.len());
                    probe.seeks = std::sync::Mutex::default();
                }
                out => break out,
            }
        };
        let (out, held) = match out {
            Ok(out) => out,
            Err(ProbeStop::Cancelled) => return Err(QueryEvaluationError::Cancelled.into()),
            Err(ProbeStop::TooManyRows) => {
                return Err(self.too_large(probe.max_rows, None, vars.len()));
            }
            Err(ProbeStop::Memory(exceeded)) => {
                return Err(QueryEvaluationError::MemoryLimit(exceeded).into());
            }
        };
        self.probed
            .set(*probe.seeks.lock().unwrap_or_else(|e| e.into_inner()));
        let ordered = result.ordered;
        // The rows probed from freed, then the result keeps the charge it grew under.
        self.consumed(result);
        self.transfer_table_charge(held);
        let out = if ordered {
            out
        } else {
            out.assume_sorted_by(key_columns)
        };
        self.check()?;
        Ok(Solutions {
            vars,
            table: out,
            ordered,
        })
    }

    // --- joins ---------------------------------------------------------------------------

    fn join(&self, left: Solutions, right: Solutions) -> NativeResult<Solutions> {
        let joined = self.joined(&left, &right, usize::MAX)?;
        self.consumed(left);
        self.consumed(right);
        self.produced(joined.expect("no limit but the budget's"))
    }

    /// The rows of [`Self::join`], not charged yet; `None`, both sides as they were, where
    /// they are more than `most`, if that is a limit.
    fn joined(
        &self,
        left: &Solutions,
        right: &Solutions,
        most: usize,
    ) -> NativeResult<Option<Solutions>> {
        let (lk, rk) = shared_columns(left, right);
        let vars = joined_vars(left, right, &rk);
        let _hash_table = self.charge_hash_table(left.table.len().min(right.table.len()))?;
        let undef = has_undef(&left.table, &lk) || has_undef(&right.table, &rk);
        let joined = |limit: nrese_exec::RowLimit| match (undef, left.ordered) {
            (true, true) => {
                outer_join_with_undef(&left.table, &right.table, &lk, &rk, None, false, limit)
            }
            (true, false) => join_with_undef(&left.table, &right.table, &lk, &rk, limit),
            (false, true) => join_keeping_left_order(&left.table, &right.table, &lk, &rk, limit),
            (false, false) => join(&left.table, &right.table, &lk, &rk, limit),
        };
        let table = if most < usize::MAX {
            let mut limit = self.row_limit(vars.len());
            limit.max_rows = limit.max_rows.min(most);
            match joined(limit) {
                Err(JoinStop::Rows(_)) => {
                    self.check()?;
                    return Ok(None);
                }
                table => table.map_err(|e| self.join_stopped(e, vars.len()))?,
            }
        } else {
            self.within_rows(vars.len(), joined)?
        };
        Ok(Some(Solutions {
            vars,
            table,
            ordered: left.ordered,
        }))
    }

    fn left_join(
        &self,
        left: Solutions,
        right: Solutions,
        expression: Option<&Expression>,
    ) -> NativeResult<Solutions> {
        if let Some(expression) = expression
            && contains_any_exists(expression)
        {
            return self.left_join_with_exists(left, right, expression);
        }
        let (lk, rk) = shared_columns(&left, &right);
        // A variable that may be unbound on either side (from an earlier OPTIONAL) is
        // compatible with any value and takes it.
        let unbound_keys = has_undef(&left.table, &lk) || has_undef(&right.table, &rk);
        let vars = joined_vars(&left, &right, &rk);
        let hash_table = self.charge_hash_table(right.table.len())?;
        let accept = |row: &[u64]| {
            let binding = |v: &Variable| {
                let column = vars.iter().position(|x| x == v)?;
                self.term(row[column])
            };
            expression.is_none_or(|expression| self.evaluator.filter(expression, &binding))
        };
        let accept = expression
            .is_some()
            .then_some(&accept as &dyn Fn(&[u64]) -> bool);
        let table = self.within_rows(vars.len(), |limit| match unbound_keys {
            true => outer_join_with_undef(&left.table, &right.table, &lk, &rk, accept, true, limit),
            false => left_join(&left.table, &right.table, &lk, &rk, accept, limit),
        })?;
        drop(hash_table);
        let ordered = left.ordered;
        self.consumed(left);
        self.consumed(right);
        self.produced(Solutions {
            vars,
            table,
            ordered,
        })
    }

    /// The rows of both sides over the variables of either: a variable a side lacks is
    /// UNDEF in its rows. Every column of the result is made, for the rows of both sides,
    /// while they are held: charged before it is made, however many variables a side
    /// lacks.
    fn union(&self, left: Solutions, right: Solutions) -> NativeResult<Solutions> {
        let mut vars = left.vars.clone();
        // Where both sides carry the same rows, a variable stands in one place in both.
        for (i, v) in right.vars.iter().enumerate() {
            if left.vars.get(i) != Some(v) && !vars.contains(v) {
                vars.push(v.clone());
            }
        }
        let rows = left.table.len() + right.table.len();
        let growth = rows.saturating_mul(8).saturating_mul(vars.len());
        self.reshaped((left, right), growth, |(left, right)| {
            // No variables on either side: rows without columns, as many as there are.
            let table = if vars.is_empty() {
                IdTable::from_rows(0, std::iter::repeat_n(&[][..], rows))
            } else {
                let column = |(i, v): (usize, &Variable)| {
                    let mut column = Vec::with_capacity(rows);
                    for side in [&left, &right] {
                        let there = (side.vars.get(i) == Some(v)).then_some(i);
                        match there.or_else(|| side.column(v)) {
                            Some(c) => column.extend_from_slice(side.table.column(c)),
                            None => column.resize(column.len() + side.table.len(), UNDEF),
                        }
                    }
                    column
                };
                IdTable::from_columns(vars.iter().enumerate().map(column).collect())
            };
            Solutions {
                vars,
                table,
                ordered: false,
            }
        })
    }

    // --- filters -------------------------------------------------------------------------

    /// `pattern` if it is one triple pattern, optionally filtered and projected, evaluated
    /// until `limit` rows pass: the scan streams in chunks and stops early. `None` for other
    /// shapes.
    fn limited_scan(
        &self,
        pattern: &GraphPattern,
        limit: usize,
    ) -> NativeResult<Option<Solutions>> {
        let (projection, rest) = match pattern {
            GraphPattern::Project { inner, variables } => (Some(variables), &**inner),
            other => (None, other),
        };
        let (filter, bgp) = match rest {
            GraphPattern::Filter { expr, inner } if !contains_any_exists(expr) => {
                (Some(expr), &**inner)
            }
            other => (None, other),
        };
        let GraphPattern::Bgp { patterns } = bgp else {
            return Ok(None);
        };
        let [triple] = patterns.as_slice() else {
            return Ok(None);
        };
        if search::is_search(triple, patterns) || self.is_spatial(triple) {
            return Ok(None);
        }
        let vars = triple_variables(triple);
        let mut vars_unique: Vec<Variable> = Vec::new();
        for v in vars {
            if !vars_unique.contains(&v) {
                vars_unique.push(v);
            }
        }
        let width = vars_unique.len();
        let Some(scan) = self.scan_pattern(triple) else {
            let solutions = Solutions {
                vars: vars_unique,
                table: IdTable::new(width),
                ordered: false,
            };
            return Ok(Some(match projection {
                Some(variables) => self.project(solutions, variables)?,
                None => solutions,
            }));
        };
        let start = Instant::now();
        let places: Vec<Vec<usize>> = vars_unique
            .iter()
            .map(|v| (0..4).filter(|&i| scan.slots[i].is_var(v)).collect())
            .collect();
        // Both tables are charged before they grow; the result keeps its charge, which
        // whoever consumes it releases, as for a produced table.
        let memory = QueryEvaluationError::MemoryLimit;
        // (Each reservation before its table: locals drop in reverse, the table first.)
        let mut out_held = Reservation::new(Arc::clone(&self.budget));
        let mut chunk_held = Reservation::new(Arc::clone(&self.budget));
        let (mut out, mut chunk) = (IdTable::new(width), IdTable::new(width));
        // Without a filter, every row read is kept: no more than the limit are read at once.
        let chunk_rows = match filter {
            Some(_) => LIMIT_CHUNK,
            None => LIMIT_CHUNK.min(limit.max(1)),
        };
        reserve_rows(&mut chunk, &mut chunk_held, chunk_rows, chunk_rows).map_err(memory)?;
        let mut row = vec![0u64; width];
        // The query's stop is asked with each chunk of rows kept, and by the quads dropped.
        let mut dropped = 0usize;
        // The merged default graph is read in a graph-last order, where the copies of a
        // statement are adjacent, and all but the first are skipped (of a merge of listed
        // graphs, those in other graphs first). One of the two reads, unboxed.
        let merged = scan.merged().then(|| {
            let mut sorted = self
                .snapshot
                .scan_sorted_in(self.model, &scan.quad_pattern(), scan.permutation_for(None))
                .expect("permutation_for returns a usable permutation");
            let mut previous: Option<[u64; 3]> = None;
            let graphs = self.merge_set.as_ref();
            // A plain list is looked through here: most quads may be of graphs outside it.
            let (list, graphs) = match graphs {
                Some(crate::dataset::GraphSet::Only(list)) => (Some(&list[..]), None),
                other => (None, other),
            };
            let mut first = move |quad: &nrese_engine::EncodedQuad| {
                if list.is_some_and(|list| !list.contains(&quad.graph))
                    || graphs.is_some_and(|g| !g.contains(&self.snapshot, self.model, quad))
                {
                    return false;
                }
                let components = quad.components();
                let statement = [components[0], components[1], components[2]];
                let first = previous != Some(statement);
                previous = Some(statement);
                first
            };
            // Dropped until the stop is asked: the last of them ends the search as well.
            let mut left = 1usize << 16;
            std::iter::from_fn(move || {
                loop {
                    let quad = sorted.find(|quad| {
                        first(quad) || {
                            left -= 1;
                            left == 0
                        }
                    })?;
                    if left > 0 {
                        return Some(quad);
                    }
                    left = 1 << 16;
                    self.check().ok()?;
                }
            })
        });
        let own = (!scan.merged()).then(|| {
            self.snapshot
                .quads_for_pattern_in(self.model, &scan.quad_pattern())
        });
        let mut quads = merged
            .into_iter()
            .flatten()
            .chain(own.into_iter().flatten());
        loop {
            let more = quads.next();
            if let Some(quad) = more {
                let components = quad.components();
                let consistent = places.iter().zip(row.iter_mut()).all(|(p, slot)| {
                    *slot = components[p[0]];
                    p[1..].iter().all(|&i| components[i] == *slot)
                });
                if consistent {
                    chunk.push_row(&row);
                } else {
                    dropped += 1;
                    if dropped.is_multiple_of(1 << 16) {
                        self.check()?;
                    }
                }
            }
            if chunk.len() >= chunk_rows || (more.is_none() && !chunk.is_empty()) {
                self.check()?;
                if let Some(expression) = filter {
                    let part = Solutions {
                        vars: vars_unique.clone(),
                        table: chunk,
                        ordered: false,
                    };
                    let mask = self.filter_mask(&part, expression)?;
                    chunk = part.table;
                    chunk.retain_mask(&mask);
                }
                reserve_rows(&mut out, &mut out_held, chunk.len(), limit).map_err(memory)?;
                out.append(&chunk);
                chunk.slice(0, Some(0));
                if out.len() >= limit {
                    out.slice(0, Some(limit));
                    break;
                }
            }
            if more.is_none() {
                self.check()?;
                break;
            }
        }
        if self.trace.is_some() {
            let count = self.snapshot.estimate_in(self.model, &scan.quad_pattern()) as f64;
            let kept = filter.map_or(1.0, pushdown::selectivity);
            let estimate = Some(((count * kept).round() as u64).min(limit as u64));
            let detail = format!("{triple} until {limit} rows");
            self.note("limit pushdown", detail, estimate, out.len(), start);
        }
        fitted(&mut out, &mut out_held, SPARE_KEPT);
        let solutions = Solutions {
            vars: vars_unique,
            table: out,
            ordered: false,
        };
        // The result keeps the charge of exactly its bytes; a projection charges the columns
        // it makes before making them (`project`).
        out_held
            .resize(solutions.table.memory_bytes())
            .map_err(memory)?;
        self.transfer_table_charge(out_held);
        Ok(Some(match projection {
            Some(variables) => self.project(solutions, variables)?,
            None => solutions,
        }))
    }

    /// Which rows pass `expression`: the compiled id-level predicate where it decides
    /// ([`fast`]), the generic term evaluator for every other row.
    fn filter_mask(
        &self,
        solutions: &Solutions,
        expression: &Expression,
    ) -> NativeResult<Vec<bool>> {
        let compiled = fast::compile(expression, &self.snapshot, &self.evaluator);
        let rows = solutions.table.len();
        let mask = FilterMask {
            snapshot: &self.snapshot,
            evaluator: &self.evaluator,
            compiled: compiled.as_ref(),
            expression,
            solutions,
        };
        if rows < 2 * PARALLEL_EXPRESSION_ROWS {
            let term = |id: u64| self.term(id);
            let mut out = Vec::with_capacity(rows);
            for start in (0..rows).step_by(1 << 16) {
                self.check()?;
                out.extend(mask.rows(start..(start + (1 << 16)).min(rows), &term));
            }
            return Ok(out);
        }
        // Parallel: each task decodes through the snapshot with its own cache; the query's
        // computed terms are only read while the filter runs.
        let computed = self.computed.borrow();
        let computed: &[Term] = &computed;
        let token = self.cancellation.as_ref();
        let snapshot: &Snapshot = &self.snapshot;
        let (decodes, budget) = (&self.decodes, &self.budget);
        let parts: Vec<Option<Vec<bool>>> = (0..rows.div_ceil(PARALLEL_EXPRESSION_ROWS))
            .into_par_iter()
            .map(|i| {
                if token.is_some_and(CancellationToken::is_cancelled) {
                    return None;
                }
                let decoder = Decoder::new(snapshot, computed, decodes, budget);
                let range =
                    i * PARALLEL_EXPRESSION_ROWS..((i + 1) * PARALLEL_EXPRESSION_ROWS).min(rows);
                Some(mask.rows(range, &|id| decoder.term(id)))
            })
            .collect();
        let mut out = Vec::with_capacity(rows);
        for part in parts {
            let Some(part) = part else {
                return Err(QueryEvaluationError::Cancelled.into());
            };
            out.extend(part);
        }
        Ok(out)
    }

    fn filter(&self, mut solutions: Solutions, expression: &Expression) -> NativeResult<Solutions> {
        match expression {
            Expression::And(a, b) if contains_any_exists(expression) => {
                let solutions = self.filter(solutions, a)?;
                self.filter(solutions, b)
            }
            Expression::Exists(pattern) => self.exists(solutions, pattern, true),
            Expression::Not(inner) if matches!(**inner, Expression::Exists(_)) => {
                let Expression::Exists(pattern) = &**inner else {
                    unreachable!()
                };
                self.exists(solutions, pattern, false)
            }
            // EXISTS inside the expression: a column per EXISTS, which it reads.
            _ if contains_any_exists(expression) => {
                let (mut solutions, plain, added) = self.with_exists(solutions, expression)?;
                let mask = self.filter_mask(&solutions, &plain)?;
                solutions.table.retain_mask(&mask);
                self.drop_added(solutions, added)
            }
            _ => {
                let mask = self.filter_mask(&solutions, expression)?;
                solutions.table.retain_mask(&mask);
                Ok(solutions)
            }
        }
    }

    // --- modifiers -----------------------------------------------------------------------

    /// The columns of `variables` of a charged table: a bound variable's column moves,
    /// every other one is made (an unbound variable's UNDEF, a column projected again),
    /// charged before it is made, however many the query names. The result keeps the
    /// charge, of exactly its bytes.
    fn project(&self, solutions: Solutions, variables: &[Variable]) -> NativeResult<Solutions> {
        if solutions.vars == variables {
            self.check()?;
            return Ok(solutions);
        }
        // The input's columns that move: the first named by each variable, each once.
        let mut moved: Vec<usize> = variables
            .iter()
            .filter_map(|variable| solutions.vars.iter().position(|v| v == variable))
            .collect();
        moved.sort_unstable();
        moved.dedup();
        let made = variables.len() - moved.len();
        let growth = solutions.table.len().saturating_mul(8).saturating_mul(made);
        self.reshaped(solutions, growth, |solutions| {
            let mut table = solutions.table;
            let mut undef = None;
            let mut columns = Vec::with_capacity(variables.len());
            for variable in variables {
                columns.push(match solutions.vars.iter().position(|v| v == variable) {
                    Some(column) => column,
                    None => *undef.get_or_insert_with(|| {
                        table.push_column(vec![UNDEF; table.len()]);
                        table.width() - 1
                    }),
                });
            }
            Solutions {
                vars: variables.to_vec(),
                table: table.project(&columns),
                ordered: solutions.ordered,
            }
        })
    }

    /// Sorts by the ORDER BY keys. With `limit`, only the first `limit` rows are guaranteed to
    /// be in order (a partial sort), which is all `LIMIT` needs.
    /// A sort key per row of `column` whose integer order is the SPARQL `ORDER BY` order of the
    /// bound terms. Inline integers (and UNDEF) sort by id already (offset binary). Otherwise
    /// each distinct id is decoded once, the distinct terms are sorted, and every row gets its
    /// term's rank: equal-ordering terms (1 and 1.0) share a rank.
    /// Every aggregate of every group (`members` lists each group's rows), in parallel
    /// chunks of groups for large inputs ([`Parts`]: refused only where the chunks, run one
    /// at a time, are). The terms the aggregation keeps are charged as they are made
    /// ([`aggregate::Kept`]); with the results comes their charge, a reservation per chunk,
    /// which the caller drops once it let them go.
    fn aggregate_groups(
        &self,
        solutions: &Solutions,
        members: &[Vec<usize>],
        aggregates: &[(Variable, AggregateExpression)],
        first: u64,
    ) -> NativeResult<(Vec<Vec<Agg>>, Vec<Reservation>)> {
        let shared: &Arc<Budget> = &self.budget;
        // The aggregates of `groups`, with their results' charge; the refusal that ended
        // them, if one did.
        let aggregate = |aggregator: &Aggregator<'_>,
                         kept: &aggregate::Kept,
                         groups: &[Vec<usize>]|
         -> Result<Vec<Vec<Agg>>, BudgetExceeded> {
            let mut out = Vec::with_capacity(groups.len());
            for rows in groups {
                out.push(
                    aggregates
                        .iter()
                        .map(|(_, aggregate)| aggregator.aggregate(solutions, rows, aggregate))
                        .collect(),
                );
                if let Some(refused) = kept.refused() {
                    return Err(refused);
                }
            }
            Ok(out)
        };
        if solutions.table.len() < 2 * PARALLEL_EXPRESSION_ROWS || members.len() < 2 {
            let term = |id: u64| self.term(id);
            let kept = aggregate::Kept::new(&self.budget, rayon::current_num_threads());
            let aggregator = Aggregator {
                evaluator: &self.evaluator,
                term: &term,
                memo: RefCell::default(),
                numbers: RefCell::default(),
                kept: Some(&kept),
                first,
            };
            let out = aggregate(&aggregator, &kept, members)
                .map_err(QueryEvaluationError::MemoryLimit)?;
            drop(aggregator);
            return Ok((out, vec![kept.results()]));
        }
        // Chunks of groups holding about PARALLEL_EXPRESSION_ROWS rows each.
        let mut bounds = vec![0];
        let mut rows = 0;
        for (i, group) in members.iter().enumerate() {
            rows += group.len();
            if rows >= PARALLEL_EXPRESSION_ROWS {
                bounds.push(i + 1);
                rows = 0;
            }
        }
        if *bounds.last().expect("starts with 0") != members.len() {
            bounds.push(members.len());
        }
        let computed = self.computed.borrow();
        let computed: &[Term] = &computed;
        let token = self.cancellation.as_ref();
        let cancelled = || token.is_some_and(CancellationToken::is_cancelled);
        let (snapshot, evaluator): (&Snapshot, _) = (&self.snapshot, &self.evaluator);
        let decodes = &self.decodes;
        // A part's aggregates, then their charge (dropped in that order).
        let parts = Parts::sharing(bounds.len() - 1, shared, &cancelled)
            .map_err(QueryEvaluationError::MemoryLimit)?;
        let parts = parts.run(|part| {
            let (start, end) = (bounds[part.index()], bounds[part.index() + 1]);
            let budget = part.shared_budget(shared);
            let decoder = Decoder::sharing(snapshot, computed, decodes, &budget, part.shares());
            let term = |id: u64| decoder.term(id);
            let kept = aggregate::Kept::new(&budget, part.shares());
            let aggregator = Aggregator {
                evaluator,
                term: &term,
                memo: RefCell::default(),
                numbers: RefCell::default(),
                kept: Some(&kept),
                first,
            };
            let out = aggregate(&aggregator, &kept, &members[start..end]);
            drop(aggregator);
            // Refused, the part's charge goes with `kept`.
            Ok((out?, kept.results()))
        });
        let parts = parts.map_err(part_stopped)?;
        let (mut out, mut charges) = (
            Vec::with_capacity(members.len()),
            Vec::with_capacity(parts.len()),
        );
        for (part, held) in parts {
            out.extend(part);
            charges.push(held);
        }
        Ok((out, charges))
    }

    /// Ranks of `column`'s values in SPARQL's order. With `top = (k, descending)` only the
    /// `k` values that come first in that direction are told apart; the others share the
    /// rank that comes last (they cover at least `k` rows, so no row of the others is
    /// among the first `k`): a selection instead of a sort, for ORDER BY … LIMIT k.
    fn order_ranks(&self, column: &[u64], top: Option<(usize, bool)>) -> Vec<u64> {
        // Plain inline xsd:integers only: their lexical forms are canonical, so their value
        // is their place in the total order. Integers of derived datatypes of one value
        // (`"6"^^xsd:nonNegativeInteger` and `"6"^^xsd:integer`) differ there by datatype,
        // which the general path below takes into account (fuzz campaign, seed 2458).
        let integer = |id: u64| {
            let id = TermId::from_raw(id);
            match id.kind() {
                nrese_engine::TermKind::Integer => id.as_inline_integer(),
                _ => None,
            }
        };
        if column
            .iter()
            .all(|&id| id == UNDEF || integer(id).is_some())
        {
            // By value, above UNDEF, which sorts first in SPARQL.
            return column
                .iter()
                .map(|&id| match integer(id) {
                    Some(value) => (value + (1 << 62)) as u64 + 1,
                    None => 0,
                })
                .collect();
        }
        let mut distinct = column.to_vec();
        distinct.par_sort_unstable();
        distinct.dedup();
        // Stored terms are decoded and their values parsed on every core where there are
        // many (YAGO's 18 k populations, `"+4400"^^xsd:decimal`, are dictionary entries).
        let terms: Vec<value::Sortable> = if distinct.len() >= PARALLEL_RANKS
            && distinct.iter().all(|&id| computed_index(id).is_none())
        {
            let snapshot = &*self.snapshot;
            self.decodes
                .fetch_add(distinct.len() as u64, AtomicOrdering::Relaxed);
            distinct
                .par_iter()
                .map(|&id| {
                    let term = (id != UNDEF)
                        .then(|| snapshot.decode(TermId::from_raw(id)))
                        .flatten();
                    value::Sortable::new(term)
                })
                .collect()
        } else {
            distinct
                .iter()
                .map(|&id| value::Sortable::new(self.term(id)))
                .collect()
        };
        let mut by_term: Vec<usize> = (0..distinct.len()).collect();
        if let Some((k, descending)) = top
            && k > 0
            && k < distinct.len()
        {
            // The k first distinct values in the direction, in order; the rest last.
            let first = |a: &usize, b: &usize| match descending {
                false => terms[*a].order(&terms[*b]),
                true => terms[*b].order(&terms[*a]),
            };
            by_term.select_nth_unstable_by(k - 1, first);
            // Values equal to the k-th (other terms of the same value, `"0"` and `"00"`)
            // are among the first too: they tie in this key, so the next key decides
            // between their rows, as the full sort would.
            let kth = by_term[k - 1];
            let tail = &mut by_term[k..];
            let mut tied = 0;
            for i in 0..tail.len() {
                if terms[tail[i]].order(&terms[kth]).is_eq() {
                    tail.swap(tied, i);
                    tied += 1;
                }
            }
            by_term.truncate(k + tied);
            by_term.sort_by(first);
            let rest = match descending {
                false => k as u64 + 1,
                true => 0,
            };
            let mut ranks: HashMap<u64, u64> = HashMap::with_capacity(k);
            let mut rank = 0;
            for (i, &d) in by_term.iter().enumerate() {
                if i > 0 && terms[by_term[i - 1]].order(&terms[d]).is_ne() {
                    rank += 1;
                }
                // Ascending ranks follow the values: the first in a descending order are
                // the largest.
                let value_rank = match descending {
                    false => rank + 1,
                    true => k as u64 - rank,
                };
                ranks.insert(distinct[d], value_rank);
            }
            return column
                .iter()
                .map(|id| ranks.get(id).copied().unwrap_or(rest))
                .collect();
        }
        by_term.par_sort_by(|&a, &b| terms[a].order(&terms[b]));
        let mut rank_of = vec![0u64; distinct.len()];
        let mut rank = 0;
        for (i, &d) in by_term.iter().enumerate() {
            if i > 0 && terms[by_term[i - 1]].order(&terms[d]).is_ne() {
                rank += 1;
            }
            rank_of[d] = rank;
        }
        column
            .iter()
            .map(|id| rank_of[distinct.binary_search(id).expect("id is in the column")])
            .collect()
    }

    /// The values of the sort `keys` for `rows` of `solutions`, by position in `rows`, each
    /// key's charged to `held` before it is made (a term's strings as it is made), however
    /// many keys the query names. A key that is a variable sorts by rank
    /// ([`Self::order_ranks`]: inline integers by id, so no term is decoded); others are
    /// evaluated per row.
    fn sort_keys<'b>(
        &'b self,
        solutions: &Solutions,
        keys: &[OrderExpression],
        rows: &[usize],
        limit: Option<usize>,
        held: &mut Reservation<&'b Budget>,
    ) -> NativeResult<Vec<SortKey>> {
        let memory = QueryEvaluationError::MemoryLimit;
        let mut sort_keys = Vec::with_capacity(keys.len());
        for (i, key) in keys.iter().enumerate() {
            let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = key;
            if let Expression::Variable(v) = e
                && let Some(column) = solutions.column(v)
            {
                self.charge(held, rows.len().saturating_mul(8))?;
                let column = solutions.table.column(column);
                let values: Vec<u64> = rows.iter().map(|&row| column[row]).collect();
                // With a limit, the first key needs only its first values told apart
                // when it is the only key (later keys break its ties).
                let descending = matches!(key, OrderExpression::Desc(_));
                let top = limit
                    .filter(|_| i == 0 && keys.len() == 1)
                    .map(|k| (k, descending));
                sort_keys.push(SortKey::Ids(self.order_ranks(&values, top)));
                continue;
            }
            let slot = std::mem::size_of::<Option<Term>>();
            self.charge(held, rows.len().saturating_mul(slot))?;
            let mut terms = Vec::with_capacity(rows.len());
            // A term at a time through a grant (no budget call within its spare), its charge
            // then held with the keys'. One thread.
            let mut strings = Grant::with_workers(&*self.budget, 1);
            for &row in rows {
                let term = self.evaluator.eval(e, &self.binding(solutions, row));
                if let Some(term) = &term {
                    strings
                        .take(crate::cache::term_heap(term))
                        .map_err(memory)?;
                }
                terms.push(term);
            }
            held.absorb(strings.into_reservation());
            sort_keys.push(SortKey::Terms(terms));
        }
        Ok(sort_keys)
    }

    /// `solutions` (charged) in the order of `keys`; what that holds per key, and the
    /// reordered table, charged before they are made. Keys that order nothing are left out,
    /// however many the query names: a variable no row binds (unbound in every row, all rows
    /// tie, §15.1), and an expression an earlier key has (it only meets that key's ties,
    /// which it ties too), unless drawn per row (`RAND()`). An `EXISTS` in a key is a column
    /// while the keys are read ([`Self::with_exists`]).
    fn order_by(
        &self,
        mut solutions: Solutions,
        keys: &[OrderExpression],
        limit: Option<usize>,
    ) -> NativeResult<Solutions> {
        fn expression(key: &OrderExpression) -> &Expression {
            let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = key;
            e
        }
        let mut deciding: Vec<OrderExpression> = Vec::with_capacity(keys.len());
        for key in keys {
            let e = expression(key);
            let unbound = matches!(e, Expression::Variable(v) if solutions.column(v).is_none());
            let repeated = !pushdown::per_solution(e)
                && deciding.iter().any(|earlier| expression(earlier) == e);
            if !unbound && !repeated {
                deciding.push(key.clone());
            }
        }
        let mut added = 0;
        for key in &mut deciding {
            let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = key;
            if contains_any_exists(e) {
                let (with_columns, plain, columns) = self.with_exists(solutions, e)?;
                solutions = with_columns;
                *e = plain;
                added += columns;
            }
        }
        let keys = &deciding[..];
        let memory = QueryEvaluationError::MemoryLimit;
        let mut held = Reservation::new(&*self.budget);
        let n = solutions.table.len();
        // The order of positions `a` and `b` by `values` of `keys` (no tie-break).
        let by_keys = |keys: &[OrderExpression], values: &[SortKey], a: usize, b: usize| {
            for (key, values) in keys.iter().zip(values) {
                let ordering = match values {
                    SortKey::Ids(ids) => ids[a].cmp(&ids[b]),
                    SortKey::Terms(terms) => value::order(terms[a].as_ref(), terms[b].as_ref()),
                };
                let ordering = match key {
                    OrderExpression::Asc(_) => ordering,
                    OrderExpression::Desc(_) => ordering.reverse(),
                };
                if ordering.is_ne() {
                    return ordering;
                }
            }
            std::cmp::Ordering::Equal
        };
        // ORDER BY with LIMIT k and several keys: the first key alone decides which rows
        // can be among the first k (those up to the k-th row's value, ties included); the
        // other keys are computed for those only. Olympics q4 ranked 28 k athletes' IRIs
        // to break ties among the top 10 medal counts.
        // The rows' positions and their order: a word a row each.
        self.charge(&mut held, n.saturating_mul(16))?;
        let mut rows: Vec<usize> = (0..n).collect();
        if let Some(k) = limit
            && k > 0
            && k < n
            && keys.len() > 1
        {
            let before = held.bytes();
            self.charge(&mut held, n.saturating_mul(8))?;
            let first = self.sort_keys(&solutions, &keys[..1], &rows, Some(k), &mut held)?;
            let cmp = |a: &usize, b: &usize| by_keys(&keys[..1], &first, *a, *b);
            let mut positions = rows.clone();
            positions.select_nth_unstable_by(k - 1, cmp);
            let pivot = positions[k - 1];
            rows.retain(|row| cmp(row, &pivot).is_le());
            drop(positions);
            drop(first);
            // The first key and the positions are gone: so is their charge.
            held.resize(before).map_err(memory)?;
        }
        let key_values = self.sort_keys(&solutions, keys, &rows, limit, &mut held)?;
        let compare = |a: &usize, b: &usize| {
            by_keys(keys, &key_values, *a, *b).then_with(|| rows[*a].cmp(&rows[*b]))
        };
        let mut order: Vec<usize> = (0..rows.len()).collect();
        match limit {
            Some(k) if k < order.len() => {
                order.select_nth_unstable_by(k, compare);
                order.truncate(k);
                order.sort_unstable_by(compare);
            }
            _ => order.sort_unstable_by(compare),
        }
        let order: Vec<usize> = order.into_iter().map(|position| rows[position]).collect();
        drop(key_values);
        drop(rows);
        // Only the order is left of the scratch, and charged.
        held.resize(order.capacity().saturating_mul(8))
            .map_err(memory)?;
        let solutions = self.drop_added(solutions, added)?;
        // The rows in that order: a table made of the charged one.
        let width = solutions.table.width();
        let growth = order.len().saturating_mul(8).saturating_mul(width.max(1));
        let mut sorted = self.reshaped(solutions, growth, |mut solutions| {
            let columns: Vec<Vec<u64>> = solutions
                .table
                .columns()
                .iter()
                .map(|column| order.iter().map(|&row| column[row]).collect())
                .collect();
            solutions.table = if width == 0 {
                IdTable::from_rows(0, std::iter::repeat_n(&[][..], order.len()))
            } else {
                IdTable::from_columns(columns)
            };
            solutions
        })?;
        sorted.ordered = true;
        Ok(sorted)
    }

    // --- aggregation ---------------------------------------------------------------------

    /// GROUP BY: evaluated directly, or in morsels where the pattern's rows don't fit the
    /// query's memory ([`stream`]: as a retry after the direct evaluation ran out, its
    /// memory released first).
    fn group(
        &self,
        inner: &GraphPattern,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
        having: Option<&Expression>,
    ) -> NativeResult<Solutions> {
        let streamable = match self.as_written {
            true => None,
            false => stream::Plan::of(inner, aggregates, self.draws),
        };
        if let Some(plan) = &streamable
            && self.stream_rows.is_some()
        {
            return self.group_streamed(plan, variables, aggregates);
        }
        // A streamed retry starts from what the query held before the direct attempt.
        let point = streamable.is_some().then(|| self.save());
        match (
            self.group_direct(inner, variables, aggregates, having),
            point,
        ) {
            (Err(error), Some(point)) if stream::is_memory_limit(&error) => {
                self.restore(point);
                let plan = streamable.as_ref().expect("checked");
                self.group_streamed(plan, variables, aggregates)
            }
            (result, point) => {
                if let Some(point) = point {
                    self.keep(point);
                }
                result
            }
        }
    }

    /// The index's count of the quads `triple` matches, where that is its number of
    /// solutions: `None` in the merged default graph (a statement in several graphs is
    /// several quads there), with a repeated variable, and where the pattern can't match.
    fn index_count(&self, triple: &TriplePattern) -> NativeResult<Option<u64>> {
        match self.scan_pattern(triple) {
            Some(scan) if !scan.repeats_variable() && !scan.merged() => Ok(Some(exact_count(
                self.snapshot.count_in(self.model, &scan.quad_pattern()),
            )?)),
            _ => Ok(None),
        }
    }

    /// Row counts, alone or per `?k`, of one triple pattern under a FILTER that reads only
    /// its key `?k`: every row of a key gets the same verdict, so the counts are the index's
    /// group counts of the keys that pass ([`Snapshot::group_counts_in_range`] within the
    /// FILTER's range hints, else of the whole pattern), each key's term tested once. The
    /// walk reads at most the keys the general path's range scan reads rows. `None` for
    /// any other shape, or where the index can't walk the pattern (equality classes
    /// expanded): the general path answers.
    fn group_key_filtered(
        &self,
        inner: &GraphPattern,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
    ) -> NativeResult<Option<Solutions>> {
        let GraphPattern::Filter { expr, inner } = inner else {
            return Ok(None);
        };
        let GraphPattern::Bgp { patterns } = &**inner else {
            return Ok(None);
        };
        let [triple] = patterns.as_slice() else {
            return Ok(None);
        };
        let read = expression_variables(expr);
        let Some(key) = read.first() else {
            return Ok(None);
        };
        if read.iter().any(|v| v != key)
            || !(variables.is_empty() || variables == std::slice::from_ref(key))
            || aggregates.is_empty()
            || per_solution(expr)
            || contains_any_exists(expr)
            || search::is_search(triple, patterns)
            || self.is_spatial(triple)
        {
            return Ok(None);
        }
        let Some(scan) = self.scan_pattern(triple) else {
            return Ok(None);
        };
        let permutation = scan.permutation_for(Some(key));
        if scan.repeats_variable()
            || scan.merged()
            || !aggregates
                .iter()
                .all(|(_, aggregate)| counts_rows(aggregate, &scan))
            || (0..4)
                .find(|&c| scan.slots[c].is_var(key))
                .is_none_or(|component| scan.first_free(permutation) != Some(component))
        {
            return Ok(None);
        }
        let pattern = scan.quad_pattern();
        let hinted = ranges::hints(expr, &self.snapshot)
            .into_iter()
            .find(|hint| hint.variable == *key)
            .map(|hint| hint.ranges);
        // A text test on the key passes few of its terms: where the dictionary answers it
        // first (`bgp`'s string hints: an unhinted object in the default graph, the pass
        // worth its cost), its pass and a scan of those terms' rows beat testing every
        // key's text. A language alone passes most terms: the key count stays.
        let mut conjuncts = Vec::new();
        pushdown::conjuncts_of(expr, &mut conjuncts);
        if hinted.is_none()
            && scan.slots[2].is_var(key)
            && scan.in_default_graph()
            && strings::combined(conjuncts, key).is_some_and(|condition| {
                condition.tests_text()
                    && condition.worth_a_pass(
                        &self.snapshot,
                        self.snapshot.estimate_in(self.model, &pattern),
                    )
            })
        {
            return Ok(None);
        }
        let start = Instant::now();
        let memory = QueryEvaluationError::MemoryLimit;
        // The FILTER's ranges of `?k`, each walked apart; many, or none: the whole pattern
        // once (a seek per range would cost more than the walk).
        let ranges = hinted.filter(|ranges| ranges.len() < MANY_RANGES);
        let mut walks = Vec::new();
        match ranges {
            Some(ranges) => {
                for (low, high) in ranges {
                    self.check()?;
                    let Some(groups) = self
                        .snapshot
                        .group_counts_in_range(
                            self.model,
                            &pattern,
                            permutation,
                            low,
                            high,
                            &self.budget,
                        )
                        .map_err(memory)?
                    else {
                        return Ok(None);
                    };
                    walks.push(groups);
                }
            }
            None => match self
                .snapshot
                .group_counts_in(self.model, &pattern, permutation, &self.budget)
                .map_err(memory)?
            {
                Some(groups) => walks.push(groups),
                None => return Ok(None),
            },
        }
        // The ranges are increasing and apart: their groups, in turn, are in id order.
        let walked: usize = walks.iter().map(|groups| groups.len()).sum();
        let keys = self.made(walked.saturating_mul(8), || {
            let column = walks
                .iter()
                .flat_map(|groups| groups.iter().map(|(value, _)| value.raw()))
                .collect();
            Ok(Solutions {
                vars: vec![key.clone()],
                table: IdTable::from_columns(vec![column]).assume_sorted_by(vec![0]),
                ordered: false,
            })
        })?;
        // The keys' table and its charge go before an error returns, too.
        let pass = self.filter_mask(&keys, expr);
        self.consumed(keys);
        let pass = pass?;
        let passed = walks
            .iter()
            .flat_map(|groups| groups.iter())
            .zip(&pass)
            .filter(|&(_, &pass)| pass)
            .map(|(&group, _)| group);
        let mut vars = variables.to_vec();
        vars.extend(aggregates.iter().map(|(target, _)| target.clone()));
        let count_id = |n: u64| match TermId::inline_integer(n as i64) {
            Some(id) => Ok(id.raw()),
            None => self.id(&integer(n)),
        };
        let solutions = if variables.is_empty() {
            let mut total = 0u64;
            for (_, n) in passed {
                total = total
                    .checked_add(n)
                    .ok_or_else(|| QueryEvaluationError::CountBeyondRange { at_least: u64::MAX })?;
            }
            let row = vec![count_id(total)?; aggregates.len()];
            let mut table = IdTable::new(row.len());
            table.push_row(&row);
            self.produced(Solutions {
                vars,
                table,
                ordered: false,
            })?
        } else {
            let kept = pass.iter().filter(|&&pass| pass).count();
            self.made(kept.saturating_mul(8).saturating_mul(vars.len()), || {
                let mut columns = vec![Vec::with_capacity(kept), Vec::with_capacity(kept)];
                for (value, n) in passed {
                    columns[0].push(value.raw());
                    columns[1].push(count_id(n)?);
                }
                let counts = columns.pop().expect("two columns");
                columns.resize(vars.len(), counts);
                Ok(Solutions {
                    vars: vars.clone(),
                    table: IdTable::from_columns(columns).assume_sorted_by(vec![0]),
                    ordered: false,
                })
            })?
        };
        if self.trace.is_some() {
            self.note(
                "key count",
                format!("{key} of {triple} where {expr}"),
                None,
                walked,
                start,
            );
        }
        Ok(Some(solutions))
    }

    /// One row binding `target` to `count`, charged as the query's.
    fn count_row(&self, target: &Variable, count: u64) -> NativeResult<Solutions> {
        let mut table = IdTable::new(1);
        table.push_row(&[self.id(&integer(count))?]);
        self.produced(Solutions {
            vars: vec![target.clone()],
            table,
            ordered: false,
        })
    }

    fn group_direct(
        &self,
        inner: &GraphPattern,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
        having: Option<&Expression>,
    ) -> NativeResult<Solutions> {
        // COUNT(*) of one triple pattern without GROUP BY: the index knows the answer.
        if variables.is_empty()
            && let [(target, AggregateExpression::CountSolutions { distinct: false })] = aggregates
            && let GraphPattern::Bgp { patterns } = inner
            && let [triple] = patterns.as_slice()
            && !search::is_search(triple, patterns)
            && !self.is_spatial(triple)
        {
            let count = match self.index_count(triple)? {
                Some(count) => count,
                None => match self.scan_pattern(triple) {
                    Some(scan) => self.scan(&scan, None)?.table.len() as u64,
                    None => 0,
                },
            };
            return self.count_row(target, count);
        }
        // COUNT(*) of a cyclic BGP: its worst-case-optimal join counts the solutions
        // instead of producing them (4-cycles of a social graph: 19.2 M two-paths
        // checked → two lists of 2-paths per node).
        if variables.is_empty()
            && let [(target, AggregateExpression::CountSolutions { distinct: false })] = aggregates
            && let GraphPattern::Bgp { patterns } = inner
            && let Some(count) = self.cyclic_count(patterns)?
        {
            return self.count_row(target, count);
        }
        // COUNT(*) of an open closure (`?a p* ?b`, `?a p+ ?b`): from the closure's size
        // per node, without building its pairs. Its pairs are distinct, so DISTINCT counts
        // the same where the query names both ends.
        let begun = Instant::now();
        if variables.is_empty()
            && let [(target, AggregateExpression::CountSolutions { distinct })] = aggregates
            && let GraphPattern::Path {
                subject,
                path,
                object,
            } = inner
            && let (Ok(start), Ok(end)) = (self.path_end(subject)?, self.path_end(object)?)
            && start != end
            && !(*distinct && [&start, &end].into_iter().any(internal::is_variable))
            && let Some(count) = self
                .path_evaluator()?
                .count_open(&paths::Path::resolve(path, &self.snapshot))
                .map_err(QueryEvaluationError::MemoryLimit)?
        {
            if self.trace.is_some() {
                let detail = format!("COUNT of {path} from the closure's size per component");
                self.note("closure", detail, Some(1), 1, begun);
            }
            return self.count_row(target, count);
        }
        // GROUP BY one variable with only row counts, over one triple pattern: the index
        // counts each group by binary search (O(groups · log n)), without reading matches.
        if let [key] = variables
            && let GraphPattern::Bgp { patterns } = inner
            && let [triple] = patterns.as_slice()
            && !search::is_search(triple, patterns)
            && !self.is_spatial(triple)
            && let Some(scan) = self.scan_pattern(triple)
            && !scan.repeats_variable()
            && !scan.merged()
            && aggregates
                .iter()
                .all(|(_, aggregate)| counts_rows(aggregate, &scan))
            && let Some(component) = (0..4).find(|&c| scan.slots[c].is_var(key))
        {
            let permutation = scan.permutation_for(Some(key));
            let start = std::time::Instant::now();
            // The groups charged as they are found ([`Snapshot::group_counts_in`]).
            if scan.first_free(permutation) == Some(component)
                && let Some(groups) = self
                    .snapshot
                    .group_counts_in(self.model, &scan.quad_pattern(), permutation, &self.budget)
                    .map_err(QueryEvaluationError::MemoryLimit)?
            {
                if self.trace.is_some() {
                    let detail = format!("{key} of {triple}");
                    let count = self.snapshot.estimate_in(self.model, &scan.quad_pattern());
                    let estimate = Some(self.distinct(&scan, key, count));
                    self.note("group count", detail, estimate, groups.len(), start);
                }
                // The key's column and the counts' for each aggregate, however many the
                // query names, charged before they are made.
                let mut vars = vec![key.clone()];
                vars.extend(aggregates.iter().map(|(target, _)| target.clone()));
                let bytes = groups.len().saturating_mul(8).saturating_mul(vars.len());
                return self.made(bytes, || {
                    let mut columns = Vec::with_capacity(vars.len());
                    columns.push(groups.iter().map(|(value, _)| value.raw()).collect());
                    let mut counts = Vec::with_capacity(groups.len());
                    for &(_, n) in groups.iter() {
                        counts.push(match TermId::inline_integer(n as i64) {
                            Some(id) => id.raw(),
                            None => self.id(&integer(n))?,
                        });
                    }
                    columns.resize(vars.len(), counts);
                    let table = IdTable::from_columns(columns).assume_sorted_by(vec![0]);
                    Ok(Solutions {
                        vars,
                        table,
                        ordered: false,
                    })
                });
            }
        }
        if !self.as_written
            && let Some(solutions) = self.group_key_filtered(inner, variables, aggregates)?
        {
            return Ok(solutions);
        }
        if !self.as_written
            && !variables.is_empty()
            && let Some(solutions) = self.group_crossed(inner, variables, aggregates)?
        {
            return Ok(solutions);
        }
        // Aggregates that ignore duplicates let the pattern be evaluated as a set, and
        // OPTIONALs that only feed them be aggregated apart from the rest (`sets`).
        let solutions = match sets::insensitive_arguments(aggregates) {
            Some(arguments) if sets::joins(inner) && !self.as_written => {
                if !variables.is_empty()
                    && let Some(solutions) =
                        self.group_detached(inner, variables, aggregates, &arguments, having)?
                {
                    return Ok(solutions);
                }
                let mut needed = variables.to_vec();
                for variable in arguments.into_iter().flatten() {
                    if !needed.contains(&variable) {
                        needed.push(variable);
                    }
                }
                self.eval_set(inner, &needed)?
            }
            _ => self.eval(inner)?,
        };
        #[cfg(test)]
        self::pass_fallback_tests::direct_input(self)?;
        let grouped = self.group_solutions(solutions, variables, aggregates);
        #[cfg(test)]
        let grouped = self::pass_fallback_tests::direct_output(self, grouped);
        grouped
    }

    /// GROUP BY over a cross product: (filters over) a join of two patterns that share no
    /// variable, with every key bound by one side. The product is made in chunks of that
    /// side's rows, all rows of a key in the same chunk, and each chunk is filtered and
    /// grouped on its own: its groups are complete, and memory holds one chunk instead of
    /// the product. BSBM BI q4 crossed 2.5 k features with 63 k offers (155 M rows, 10 GB).
    /// `None` for other patterns.
    fn group_crossed(
        &self,
        inner: &GraphPattern,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
    ) -> NativeResult<Option<Solutions>> {
        let mut filters = Vec::new();
        let mut pattern = inner;
        while let GraphPattern::Filter { expr, inner } = pattern {
            filters.push(expr);
            pattern = inner;
        }
        let GraphPattern::Join { inputs } = pattern else {
            return Ok(None);
        };
        let [left, right] = inputs.as_slice() else {
            return Ok(None);
        };
        let (left_vars, right_vars) = (sets::in_scope(left), sets::in_scope(right));
        if sets::shares(&left_vars, &right_vars)
            || as_path(left).is_some()
            || as_path(right).is_some()
            || matches!(left, GraphPattern::Service { .. })
            || matches!(right, GraphPattern::Service { .. })
        {
            return Ok(None);
        }
        let (keyed, other) = if variables.iter().all(|v| left_vars.contains(v)) {
            (left, right)
        } else if variables.iter().all(|v| right_vars.contains(v)) {
            (right, left)
        } else {
            return Ok(None);
        };
        let keyed = self.eval(keyed)?;
        let other = self.eval(other)?;
        // Rows of the keyed side per chunk, so that a chunk's product has about
        // CROSS_CHUNK_ROWS rows.
        let per_chunk = (self.cross_chunk_rows / other.table.len().max(1)).max(1);
        // The keys' columns, each once: a key named again orders and splits nothing more,
        // and one in scope but never bound has no column (unbound in every row, it splits
        // no group).
        let (key_columns, _) = aggregate::bound_keys(&keyed, variables);
        let memory = QueryEvaluationError::MemoryLimit;
        // The keyed rows' order and the sort's buffer: a word a row each, charged before
        // they are made. Declared before `order`: dropped after it.
        let mut scratch = Reservation::new(&*self.budget);
        self.charge(&mut scratch, keyed.table.len().saturating_mul(16))?;
        let mut order: Vec<usize> = (0..keyed.table.len()).collect();
        if keyed.table.len() > per_chunk {
            // Stable: rows of a key keep their order, as the groups' members do.
            order.sort_by(|&a, &b| {
                key_columns
                    .iter()
                    .map(|&c| keyed.table.get(a, c).cmp(&keyed.table.get(b, c)))
                    .find(|ordering| ordering.is_ne())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        // The buffer is gone; the order is left, charged until the chunks are made.
        scratch
            .resize(order.capacity().saturating_mul(8))
            .map_err(memory)?;
        let same_key = |a: usize, b: usize| {
            key_columns
                .iter()
                .all(|&c| keyed.table.get(a, c) == keyed.table.get(b, c))
        };
        let mut parts = Vec::new();
        let mut start = 0;
        while start < order.len() {
            let mut end = (start + per_chunk).min(order.len());
            // A key's rows stay together.
            while end < order.len() && same_key(order[end - 1], order[end]) {
                end += 1;
            }
            let rows = &order[start..end];
            let columns: Vec<Vec<u64>> = keyed
                .table
                .columns()
                .iter()
                .map(|column| rows.iter().map(|&row| column[row]).collect())
                .collect();
            let chunk = self.produced(Solutions {
                vars: keyed.vars.clone(),
                table: if columns.is_empty() {
                    IdTable::from_rows(0, std::iter::repeat_n(&[][..], rows.len()))
                } else {
                    IdTable::from_columns(columns)
                },
                ordered: false,
            })?;
            let copy = self.produced(Solutions {
                vars: other.vars.clone(),
                table: other.table.clone(),
                ordered: false,
            })?;
            let mut crossed = self.join(chunk, copy)?;
            for filter in filters.iter().rev() {
                crossed = self.filter(crossed, filter)?;
            }
            parts.push(self.group_solutions(crossed, variables, aggregates)?);
            start = end;
        }
        drop(order);
        drop(scratch);
        self.consumed(keyed);
        self.consumed(other);
        let Some(first) = parts.first() else {
            // No keyed rows: no groups (with GROUP BY, an empty input has none).
            let mut vars = variables.to_vec();
            vars.extend(aggregates.iter().map(|(target, _)| target.clone()));
            return Ok(Some(Solutions {
                table: IdTable::new(vars.len()),
                vars,
                ordered: false,
            }));
        };
        let vars = first.vars.clone();
        let width = first.table.width();
        let growth = concat_growth(&parts);
        Ok(Some(self.reshaped(parts, growth, |parts| Solutions {
            vars,
            table: IdTable::concat(width, parts.into_iter().map(|p| p.table).collect()),
            ordered: false,
        })?))
    }

    /// Every aggregate of every group in one pass over the rows, where each is `COUNT(*)`,
    /// `COUNT` of a variable, `SUM` or `AVG` of an expression of one variable whose values
    /// are numbers, or `COUNT` of such an expression beside its `SUM` or `AVG` (none
    /// DISTINCT): each id's number is found once, and the rows are read in order instead of
    /// per group. `None` otherwise (and where a value isn't a number: the general path
    /// decides, durations included). BSBM BI q4: 154 M rows of
    /// `AVG(xsd:float(xsd:string(?price)))` at 80 ns a row per group, now a pass.
    /// Once it applies, and before it allocates, it calls `reserve` with what the pass
    /// holds at most ([`aggregate::pass_bytes`]). The numbers it finds are charged before
    /// they are found and remembered since the save point it runs in ([`Self::save`]): its
    /// caller keeps them or, where the pass is refused or declines, lets them go. A refusal
    /// ends it.
    fn numeric_pass(
        &self,
        solutions: &Solutions,
        group_of: &[u32],
        groups: usize,
        aggregates: &[(Variable, AggregateExpression)],
        reserve: &mut dyn FnMut(usize) -> Result<(), BudgetExceeded>,
    ) -> Result<Option<Vec<Vec<Agg>>>, BudgetExceeded> {
        enum Plan<'e> {
            Rows,
            Bound(usize),
            Total {
                column: usize,
                expr: &'e Expression,
                average: bool,
            },
            /// `COUNT` of a variable or an expression beside a `SUM` or `AVG` of it (that
            /// plan's index): that one's count, as a bound variable is a value, a term that
            /// is no number ends the pass, and an error counts in neither.
            CountOf(usize),
        }
        let mut plans = Vec::with_capacity(aggregates.len());
        let mut totals = 0;
        // `COUNT` of an expression: only beside a `SUM` or `AVG` of it, whose count it takes
        // (eager AVG's partial pair). A count of its own would remember numbers of its own:
        // the per-column path counts it.
        let mut counted = Vec::new();
        for (_, aggregate) in aggregates {
            plans.push(match aggregate {
                AggregateExpression::CountSolutions { distinct: false } => Plan::Rows,
                AggregateExpression::FunctionCall {
                    name: AggregateFunction::Count,
                    expr: Expression::Variable(variable),
                    distinct: false,
                } => match solutions.column(variable) {
                    Some(column) => Plan::Bound(column),
                    None => return Ok(None),
                },
                AggregateExpression::FunctionCall {
                    name: AggregateFunction::Count,
                    expr,
                    distinct: false,
                } => {
                    counted.push((plans.len(), expr));
                    Plan::Rows // its twin's, below
                }
                AggregateExpression::FunctionCall {
                    name: name @ (AggregateFunction::Sum | AggregateFunction::Avg),
                    expr,
                    distinct: false,
                } if !pushdown::per_solution(expr) => {
                    let mut columns: Vec<usize> = expression_variables(expr)
                        .iter()
                        .filter_map(|v| solutions.column(v))
                        .collect();
                    columns.sort_unstable();
                    columns.dedup();
                    let [column] = columns[..] else {
                        return Ok(None);
                    };
                    totals += 1;
                    Plan::Total {
                        column,
                        expr,
                        average: *name == AggregateFunction::Avg,
                    }
                }
                _ => return Ok(None),
            });
        }
        // Only worth it where a total is computed; counts alone take the other paths.
        if totals == 0 {
            return Ok(None);
        }
        let twinned = !counted.is_empty();
        for (a, expr) in counted {
            let twin = plans
                .iter()
                .position(|plan| matches!(plan, Plan::Total { expr: e, .. } if *e == expr));
            match twin {
                Some(twin) => plans[a] = Plan::CountOf(twin),
                None => return Ok(None),
            }
        }
        // A test's control: such a pass declines, its aggregates go a column at a time.
        #[cfg(test)]
        if twinned && self::pass_fallback_tests::twin_pass_off() {
            return Ok(None);
        }
        for a in 0..plans.len() {
            let Plan::Bound(column) = plans[a] else {
                continue;
            };
            let twin = plans.iter().position(|plan| {
                matches!(plan, Plan::Total { column: c, expr: Expression::Variable(_), .. } if *c == column)
            });
            if let Some(twin) = twin {
                plans[a] = Plan::CountOf(twin);
            }
        }
        #[derive(Clone, Copy)]
        struct State {
            count: u64,
            total: Option<Numeric>,
            error: bool,
        }
        const { assert!(std::mem::size_of::<State>() <= aggregate::STATE_BYTES) };
        reserve(aggregate::pass_bytes(groups, plans.len()))?;
        let width = plans.len();
        let table = &solutions.table;
        fn missing_numbers(
            column: &[u64],
            mut known: impl FnMut(u64) -> bool,
        ) -> nrese_exec::IdMap<usize> {
            let mut missing = nrese_exec::IdMap::default();
            for (row, &id) in column.iter().enumerate() {
                if !known(id) {
                    missing.entry(id).or_insert(row);
                }
            }
            missing
        }
        // Every id's number, found once per query: the chunks of a cross product
        // ([`Self::group_crossed`]) share their values.
        for plan in &plans {
            let Plan::Total { column, expr, .. } = plan else {
                continue;
            };
            // The expression and the variable it reads here: with another one bound, the
            // same id may give another value.
            let key = ((*expr).clone(), solutions.vars[*column].clone());
            let missing = {
                let (numbers, since) = (self.numbers.borrow(), self.since.borrow());
                let mut known = remembered(&numbers, &since, &key);
                let column = table.column(*column);
                // Choose the lookup once. Only a mixed chunk searches layers per row.
                match (known.next(), known.next()) {
                    (None, _) => missing_numbers(column, |_| false),
                    (Some(map), None) => missing_numbers(column, |id| map.contains_key(&id)),
                    (Some(first), Some(second)) => {
                        let maps = [first, second].into_iter().chain(known);
                        missing_numbers(column, |id| maps.clone().any(|map| map.contains_key(&id)))
                    }
                }
            };
            if missing.is_empty() {
                continue;
            }
            let missing: Vec<(u64, usize)> = missing.into_iter().collect();
            // Each number found is remembered: charged before (`number_bytes`), however many
            // expressions the query sums.
            self.since
                .borrow_mut()
                .last_mut()
                .expect("a numeric pass runs in a save point")
                .held
                .charge(missing.len().saturating_mul(number_bytes()))?;
            let number = |aggregator: &Aggregator<'_>, row: usize| {
                let binding = aggregator.binding(solutions, row);
                match aggregator.evaluator.eval(expr, &binding) {
                    None => Number::Error,
                    Some(term) => match Numeric::of(&Value::of(&term)) {
                        Some(number) => Number::Value(number),
                        None => Number::Other,
                    },
                }
            };
            // By chunk: joined into one list first, each number would be moved once more, on one
            // thread.
            let new: Vec<Vec<(u64, Number)>> = if missing.len() < 2 * PARALLEL_EXPRESSION_ROWS {
                let serial = |term: &dyn Fn(u64) -> Option<Term>| -> Vec<(u64, Number)> {
                    let aggregator = Aggregator {
                        evaluator: &self.evaluator,
                        term,
                        memo: RefCell::default(),
                        numbers: RefCell::default(),
                        kept: None,
                        first: 0,
                    };
                    missing
                        .iter()
                        .map(|&(id, row)| (id, number(&aggregator, row)))
                        .collect()
                };
                if twinned {
                    // With a `COUNT` of an expression, into a cache of its own, as the
                    // per-column route decodes: none of its terms stays charged after it.
                    let computed = self.computed.borrow();
                    let decoder =
                        Decoder::new(&self.snapshot, &computed, &self.decodes, &self.budget);
                    vec![serial(&|id| decoder.term(id))]
                } else {
                    vec![serial(&|id| self.term(id))]
                }
            } else {
                let computed = self.computed.borrow();
                let computed: &[Term] = &computed;
                let (snapshot, evaluator): (&Snapshot, _) = (&self.snapshot, &self.evaluator);
                let (decodes, budget) = (&self.decodes, &self.budget);
                missing
                    .par_chunks(PARALLEL_EXPRESSION_ROWS)
                    .map(|part| {
                        let decoder = Decoder::new(snapshot, computed, decodes, budget);
                        let term = |id: u64| decoder.term(id);
                        let aggregator = Aggregator {
                            evaluator,
                            term: &term,
                            memo: RefCell::default(),
                            numbers: RefCell::default(),
                            kept: None,
                            first: 0,
                        };
                        part.iter()
                            .map(|&(id, row)| (id, number(&aggregator, row)))
                            .collect()
                    })
                    .collect()
            };
            let mut since = self.since.borrow_mut();
            let since = since
                .last_mut()
                .expect("a numeric pass runs in a save point");
            let numbers = since.numbers.entry(key).or_default();
            numbers.reserve(missing.len());
            for part in new {
                numbers.extend(part);
            }
        }
        /// Every group's states, from every row in order, total `a`'s number of id `id` read
        /// by `known(a, id)`; `None` once a value isn't a number.
        fn states<'n>(
            plans: &[Plan<'_>],
            table: &IdTable,
            group_of: &[u32],
            groups: usize,
            known: impl Fn(usize, u64) -> Option<&'n Number> + Sync,
        ) -> Option<Vec<State>> {
            let width = plans.len();
            // The states of groups `range`.
            let pass = |range: std::ops::Range<usize>| {
                let start = State {
                    count: 0,
                    total: Some(Numeric::Integer(Integer::from(0))),
                    error: false,
                };
                let mut states = vec![start; range.len() * width];
                for (row, &group) in group_of.iter().enumerate() {
                    let group = group as usize;
                    if !range.contains(&group) {
                        continue;
                    }
                    let at = (group - range.start) * width;
                    for (a, plan) in plans.iter().enumerate() {
                        let state = &mut states[at + a];
                        match plan {
                            Plan::Rows => state.count += 1,
                            Plan::Bound(column) => {
                                if table.get(row, *column) != UNDEF {
                                    state.count += 1;
                                }
                            }
                            Plan::Total { column, .. } => {
                                let id = table.get(row, *column);
                                match known(a, id) {
                                    Some(Number::Value(number)) => {
                                        state.count += 1;
                                        state.total =
                                            state.total.and_then(|total| total.add(*number));
                                    }
                                    Some(Number::Error) => state.error = true,
                                    Some(Number::Other) | None => return None,
                                }
                            }
                            Plan::CountOf(_) => {}
                        }
                    }
                }
                Some(states)
            };
            // Parts of the groups on every core where there are many rows: each part reads the
            // rows in order, so every group adds its values in the order the general path does.
            let parts = rayon::current_num_threads().min(groups).max(1);
            if group_of.len() < 2 * PARALLEL_EXPRESSION_ROWS || parts < 2 {
                return pass(0..groups);
            }
            let done: Vec<Option<Vec<State>>> = (0..parts)
                .into_par_iter()
                .map(|part| pass(part * groups / parts..(part + 1) * groups / parts))
                .collect();
            let mut states = Vec::with_capacity(groups * width);
            for part in done {
                states.extend(part?);
            }
            Some(states)
        }
        let (numbers, since) = (self.numbers.borrow(), self.since.borrow());
        // Per total, the maps that hold its numbers, read in place: the query's memo and
        // those since each open save point.
        let layers: Vec<Vec<&nrese_exec::IdMap<Number>>> = plans
            .iter()
            .map(|plan| match plan {
                Plan::Total { expr, column, .. } => {
                    let key = ((*expr).clone(), solutions.vars[*column].clone());
                    let mut maps: Vec<_> = remembered(&numbers, &since, &key).collect();
                    // Most rows of a chunk ([`Self::group_crossed`]) have their numbers in one
                    // of several maps: the one with the middle row's is looked in first.
                    let middle = table.column(*column).get(table.len() / 2);
                    maps.sort_by_key(|map| !middle.is_some_and(|id| map.contains_key(id)));
                    maps
                }
                _ => Vec::new(),
            })
            .collect();
        let first: Vec<Option<&nrese_exec::IdMap<Number>>> =
            layers.iter().map(|maps| maps.first().copied()).collect();
        let in_first = |a: usize, id: u64| first[a].and_then(|map| map.get(&id));
        let states = if layers.iter().all(|maps| maps.len() < 2) {
            states(&plans, table, group_of, groups, in_first)
        } else {
            states(&plans, table, group_of, groups, |a, id| {
                let others = || layers[a].iter().skip(1).find_map(|map| map.get(&id));
                in_first(a, id).or_else(others)
            })
        };
        let Some(states) = states else {
            return Ok(None);
        };
        drop(layers);
        drop((numbers, since));
        // A pass with a `COUNT` of an expression, which the per-column path counts keeping
        // nothing after it, keeps nothing either: the numbers it found go when it ends, then
        // their charge (the fields drop in order); the ones found before it stay.
        if twinned {
            let mut since = self.since.borrow_mut();
            let found = since
                .last_mut()
                .expect("a numeric pass runs in a save point");
            drop(std::mem::replace(
                found,
                Remembered {
                    numbers: Numbers::new(),
                    held: Reservation::new(Arc::clone(&self.budget)),
                },
            ));
        }
        Ok(Some(
            (0..groups)
                .map(|group| {
                    plans
                        .iter()
                        .enumerate()
                        .map(|(a, plan)| {
                            let state = states[group * width + a];
                            match plan {
                                Plan::Rows | Plan::Bound(_) => integer_agg(state.count as i64),
                                Plan::CountOf(total) => {
                                    integer_agg(states[group * width + total].count as i64)
                                }
                                Plan::Total { average, .. } => {
                                    finish_total(state.total, state.error, state.count, *average)
                                }
                            }
                        })
                        .collect()
                })
                .collect(),
        ))
    }

    /// Keeps the numbers remembered since a save point ([`Self::keep`]) for the query's next
    /// chunks ([`Self::group_crossed`]), with their charge, while an expression's are few: a
    /// GROUP BY over many distinct values would hold all their numbers to the end of the
    /// query.
    fn keep_numbers(&self, found: Remembered) {
        let mut numbers = self.numbers.borrow_mut();
        merge_numbers(&mut numbers, found.numbers);
        let mut kept = self.kept.borrow_mut();
        kept.absorb(found.held);
        let let_go = past_limit(&mut numbers, |_| 0);
        kept.release(let_go.saturating_mul(number_bytes()));
    }

    /// GROUP BY over evaluated `solutions` (charged). The groups' table, a column per key
    /// and per aggregate however many the query names, is charged before it is made, beside
    /// the rows it is made of.
    fn group_solutions(
        &self,
        solutions: Solutions,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
    ) -> NativeResult<Solutions> {
        let (groups, positions) = aggregate::groups_of(&solutions, variables)?;
        let group_count = groups.len();
        let mut vars: Vec<Variable> = variables.to_vec();
        vars.extend(aggregates.iter().map(|(target, _)| target.clone()));
        let bytes = group_count
            .saturating_mul(8)
            .saturating_mul(vars.len().max(1));
        let grouped = self.made(bytes, || {
            let mut columns = aggregate::key_columns(&groups, &positions, None);
            let values =
                self.aggregate_columns(&solutions, &groups.group_of, group_count, aggregates)?;
            columns.extend(values);
            let table = if columns.is_empty() {
                IdTable::from_rows(0, std::iter::repeat_n(&[][..], group_count))
            } else {
                IdTable::from_columns(columns)
            };
            Ok(Solutions {
                vars,
                table,
                ordered: false,
            })
        });
        self.consumed(solutions);
        grouped
    }
}

/// A pattern's ranged scan: the permutation that sorts on its object, and the object's
/// id ranges from a range hint.
type RangedScan<'a> = (Permutation, &'a [(TermId, TermId)]);

/// One ORDER BY key's values per row: ids where id order is value order, else terms.
enum SortKey {
    Ids(Vec<u64>),
    Terms(Vec<Option<Term>>),
}

/// True if `aggregate` counts the rows of a pattern: `COUNT(*)`, or `COUNT(?v)` for a
/// variable the pattern always binds.
/// An operator's name and details for EXPLAIN.
fn describe(pattern: &GraphPattern) -> (&'static str, String) {
    let list = |vars: &[Variable]| {
        vars.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    match pattern {
        GraphPattern::Bgp { patterns } => ("bgp", format!("{} patterns", patterns.len())),
        GraphPattern::Path {
            subject,
            path,
            object,
        } => ("path", format!("{subject} {path} {object}")),
        GraphPattern::Join { .. } => ("join", String::new()),
        GraphPattern::LeftJoin { expression, .. } => (
            "optional",
            expression
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
        ),
        GraphPattern::Filter { expr, .. } => ("filter", expr.to_string()),
        GraphPattern::Union { .. } => ("union", String::new()),
        GraphPattern::Extend { bindings, .. } => (
            "bind",
            bindings
                .iter()
                .map(|(variable, expression)| format!("{expression} AS {variable}"))
                .collect::<Vec<_>>()
                .join(", "),
        ),
        GraphPattern::Minus { .. } => ("minus", String::new()),
        GraphPattern::Values { variables, .. } => ("values", list(variables)),
        GraphPattern::OrderBy { expression, .. } => (
            "order by",
            expression
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        GraphPattern::Project { variables, .. } => ("project", list(variables)),
        GraphPattern::Distinct { .. } => ("distinct", String::new()),
        GraphPattern::Reduced { .. } => ("reduced", String::new()),
        GraphPattern::Slice { start, length, .. } => (
            "slice",
            match length {
                Some(length) => format!("offset {start} limit {length}"),
                None => format!("offset {start}"),
            },
        ),
        GraphPattern::Group { variables, .. } => ("group", list(variables)),
        GraphPattern::Graph { name, .. } => ("graph", name.to_string()),
        GraphPattern::Service { name, .. } => ("service", name.to_string()),
        GraphPattern::Lateral { .. } => ("lateral", String::new()),
    }
}

/// Rows per parallel task of a filter or aggregation; smaller inputs run on one thread.
const PARALLEL_EXPRESSION_ROWS: usize = 1 << 13;

/// Decoded terms a [`Decoder`] keeps.
const DECODER_CACHE_ENTRIES: usize = 1 << 12;

/// Term decoding for one task of a parallel operator: the snapshot, the query's computed
/// terms (read-only meanwhile), and a small cache of its own, charged to the query's budget
/// while kept ([`decode_cache`]).
struct Decoder<'a> {
    snapshot: &'a Snapshot,
    computed: &'a [Term],
    cache: RefCell<decode_cache::DecodeCache>,
    /// The query's count of decoded terms ([`Context::decodes`]).
    decodes: &'a AtomicU64,
}

impl<'a> Decoder<'a> {
    fn new(
        snapshot: &'a Snapshot,
        computed: &'a [Term],
        decodes: &'a AtomicU64,
        budget: &Arc<Budget>,
    ) -> Self {
        // As many fill theirs at once as the pool has threads.
        Self::sharing(
            snapshot,
            computed,
            decodes,
            budget,
            rayon::current_num_threads(),
        )
    }

    /// As [`Self::new`], for one of `workers` filling theirs at once.
    fn sharing(
        snapshot: &'a Snapshot,
        computed: &'a [Term],
        decodes: &'a AtomicU64,
        budget: &Arc<Budget>,
        workers: usize,
    ) -> Self {
        Self {
            snapshot,
            computed,
            cache: RefCell::new(decode_cache::DecodeCache::new(
                budget,
                DECODER_CACHE_ENTRIES,
                workers,
            )),
            decodes,
        }
    }

    fn term(&self, id: u64) -> Option<Term> {
        if let Some(term) = self.cache.borrow().get(id) {
            return term.clone();
        }
        if id != UNDEF && computed_index(id).is_none() {
            self.decodes.fetch_add(1, AtomicOrdering::Relaxed);
        }
        let term = decode(self.snapshot, self.computed, id);
        self.cache.borrow_mut().keep(id, &term);
        term
    }
}

/// A FILTER over a table: the id-level fast path where it decides, the evaluator otherwise.
/// Thread-safe; the caller supplies term decoding.
struct FilterMask<'a> {
    snapshot: &'a Snapshot,
    evaluator: &'a Evaluator,
    compiled: Option<&'a fast::Fast>,
    expression: &'a Expression,
    solutions: &'a Solutions,
}

impl FilterMask<'_> {
    /// Whether each row of `rows` passes. Compiled filters read the dictionary under one
    /// read lock for all the rows ([`Snapshot::with_views_and_components`]), not one per row.
    fn rows(&self, rows: Range<usize>, term: &dyn Fn(u64) -> Option<Term>) -> Vec<bool> {
        let table = &self.solutions.table;
        self.snapshot.with_views_and_components(|view, components| {
            let with = fast::Lookups {
                components,
                snapshot: self.snapshot,
                evaluator: self.evaluator,
            };
            rows.map(|row| {
                let decided = self.compiled.map(|fast| {
                    let value = |v: &Variable| {
                        self.solutions
                            .column(v)
                            .map_or(UNDEF, |c| table.get(row, c))
                    };
                    fast.eval(&value, view, &with)
                });
                match decided {
                    Some(fast::Tri::True) => true,
                    Some(fast::Tri::False | fast::Tri::Error) => false,
                    Some(fast::Tri::Unknown) | None => {
                        let binding =
                            |v: &Variable| term(table.get(row, self.solutions.column(v)?));
                        self.evaluator.filter(self.expression, &binding)
                    }
                }
            })
            .collect()
        })
    }
}

/// An index nested-loop join of a key-sorted `table` with `scan`: the index is probed once
/// per distinct key. Holds only thread-safe state, so chunks of rows run in parallel.
struct Probe<'a> {
    snapshot: &'a Snapshot,
    model: ReadModel,
    table: &'a IdTable,
    scan: &'a ScanPattern,
    key_columns: &'a [usize],
    /// The scan positions of each key column's variable.
    shared_positions: &'a [Vec<usize>],
    /// The scan positions of each new variable.
    positions: &'a [Vec<usize>],
    /// For a merged default graph of listed graphs, the graphs ([`Context::merge_set`]):
    /// the index's matches in other graphs are skipped.
    graphs: Option<&'a crate::dataset::GraphSet>,
    width: usize,
    /// Output rows allowed in total (the query's memory budget).
    max_rows: usize,
    /// The index seeks of all chunks.
    seeks: std::sync::Mutex<nrese_engine::SeekStats>,
}

/// Why an index nested-loop join stopped early.
enum ProbeStop {
    Cancelled,
    TooManyRows,
    Memory(BudgetExceeded),
}

impl Probe<'_> {
    /// The joined rows for `table` rows `rows`, in order. One probe cursor reads the index
    /// for all of them: the keys ascend in its order (`probe_join`), so each probe seeks
    /// forward from the last instead of searching every run from the root. The matches
    /// of a key are kept flat, `positions.len()` values each: nothing is allocated per
    /// match. The rows come with their charge, to `budget`; `produced` adds rows to the
    /// join's count of them and gives the count then.
    fn rows<'r>(
        &self,
        snapshot: &Snapshot,
        budget: &'r Budget,
        rows: Range<usize>,
        cancelled: &(dyn Fn() -> bool + Sync),
        produced: &dyn Fn(usize) -> usize,
    ) -> Result<(IdTable, Reservation<&'r Budget>), ProbeStop> {
        let table = self.table;
        let width = table.width();
        let stride = self.positions.len();
        // The reservation before the table: locals drop in reverse, the table first.
        let mut held = Reservation::new(budget);
        let mut out = IdTable::new(self.width);
        let mut cursor = snapshot.probe_cursor(self.model);
        // The new variables' values of each match of the current key, and their number
        // (a pattern binding nothing new matches without values).
        let mut matches = ChargedVec::new(budget);
        let mut refused = None;
        let mut found = 0usize;
        // A key's distinct records of several values in a merged default graph
        // ([`distinct`]): scratch kept from key to key, charged only when it grows.
        let mut scratch = (self.scan.merged() && stride > 1)
            .then(|| (ChargedVec::new(budget), ChargedVec::new(budget)));
        let grow = |rows: usize| self.within_rows(produced(rows));
        // The rows `out` has room for: below it, a key's matches need no charge. A row a
        // key to start with.
        reserve_rows(&mut out, &mut held, rows.len(), usize::MAX).map_err(ProbeStop::Memory)?;
        let mut room = rows.len();
        let mut row = vec![0u64; self.width];
        let mut bound = self.scan.clone();
        let first = rows.start;
        let mut counted = 0;
        let finish = |cursor: &nrese_engine::ProbeCursor<'_>| {
            let mut seeks = self.seeks.lock().unwrap_or_else(|e| e.into_inner());
            seeks.add(cursor.stats());
        };
        for r in rows {
            if (r - first).is_multiple_of(4096) {
                if cancelled() {
                    return Err(ProbeStop::Cancelled);
                }
                grow(out.len() - counted)?;
                counted = out.len();
            }
            let same_key = r > first
                && self
                    .key_columns
                    .iter()
                    .all(|&k| table.get(r, k) == table.get(r - 1, k));
            if !same_key {
                matches.clear();
                found = 0;
                for (slots, &k) in self.shared_positions.iter().zip(self.key_columns) {
                    let id = TermId::from_raw(table.get(r, k));
                    for &i in slots {
                        bound.slots[i] = Slot::Const(id);
                    }
                }
                // A refused match ends a read that expands equality classes, the one read
                // that charges as it goes: nothing it would make after is made or charged.
                let stopped = Cell::new(false);
                let visit = |quad: nrese_engine::EncodedQuad| {
                    if refused.is_some()
                        || self.graphs.is_some_and(|graphs| {
                            !graphs.contains(self.snapshot, self.model, &quad)
                        })
                    {
                        return;
                    }
                    let components = quad.components();
                    let start = matches.len();
                    for places in self.positions {
                        let value = components[places[0]];
                        if places[1..].iter().any(|&p| components[p] != value) {
                            matches.truncate(start);
                            return;
                        }
                        if let Err(exceeded) = matches.push(value) {
                            refused = Some(exceeded);
                            stopped.set(true);
                            return;
                        }
                    }
                    found += 1;
                };
                cursor.for_each_until(&bound.quad_pattern(), visit, || stopped.get());
                if let Some(exceeded) = refused.take() {
                    return Err(ProbeStop::Memory(exceeded));
                }
                if self.scan.merged() && found > 1 {
                    found = distinct(&mut matches, scratch.as_mut(), stride)
                        .map_err(ProbeStop::Memory)?;
                }
            }
            if out.len() + found > room {
                // Rows past the limit stop the join before its table grows for them.
                self.within_rows(produced(out.len() - counted).saturating_add(found))?;
                counted = out.len();
                room = grown_room(&mut out, &mut held, found).map_err(ProbeStop::Memory)?;
            }
            for m in 0..found {
                for (c, slot) in row.iter_mut().enumerate().take(width) {
                    *slot = table.get(r, c);
                }
                row[width..].copy_from_slice(&matches[m * stride..(m + 1) * stride]);
                out.push_row(&row);
            }
            // One key can match a whole index range: check within large fan-outs too.
            if out.len() - counted > 1 << 16 {
                grow(out.len() - counted)?;
                counted = out.len();
            }
        }
        finish(&cursor);
        grow(out.len() - counted)?;
        fitted(&mut out, &mut held, SPARE_KEPT);
        Ok((out, held))
    }

    /// The chunks' rows as one table, charged before they are copied, through `finish` (on the
    /// query's budget); each chunk's charge goes with it.
    fn concat<'f>(
        &self,
        finish: Finish<'f>,
        parts: Vec<(IdTable, Reservation<&Budget>)>,
    ) -> Result<(IdTable, Reservation<&'f Budget>), ProbeStop> {
        let rows: usize = parts.iter().map(|(part, _)| part.len()).sum();
        let mut held = finish
            .reserve(rows.saturating_mul(8 * self.width))
            .map_err(ProbeStop::Memory)?;
        let (parts, charges): (Vec<IdTable>, Vec<_>) = parts.into_iter().unzip();
        let out = IdTable::concat(self.width, parts);
        drop(charges);
        // An allocator may hand out more than asked: held too.
        let actual = out.memory_bytes();
        match actual.checked_sub(held.bytes()) {
            Some(more) => finish.charge(&mut held, more).map_err(ProbeStop::Memory)?,
            None => held.release(held.bytes() - actual),
        }
        Ok((out, held))
    }

    /// Whether the join's `total` rows are within its rows allowed.
    fn within_rows(&self, total: usize) -> Result<(), ProbeStop> {
        if total > self.max_rows {
            return Err(ProbeStop::TooManyRows);
        }
        Ok(())
    }
}

/// The graphs [`bind_graph`] binds: one for every row, or each row's own.
enum RowGraphs {
    One(u64),
    Each(Vec<u64>),
}

impl RowGraphs {
    fn of(&self, row: usize) -> u64 {
        match self {
            Self::One(graph) => *graph,
            Self::Each(graphs) => graphs[row],
        }
    }
}

/// `solutions`, a pattern's rows in named graphs, joined with `variable` bound to each row's
/// graph, as SPARQL 1.1 §18.6 evaluates `GRAPH ?g { P }`: where the pattern binds `variable`
/// itself, only the rows whose value is their graph (or unbound) stay, the graph written
/// into its column in place (the column keeps its capacity, so what was charged for it is
/// what [`Context::consumed`] releases); else the graphs become `variable`'s column. One
/// rule for every evaluation of a graph variable: graph by graph ([`Context::graph`]) and a
/// search's rows across graphs ([`search`]).
fn bind_graph(mut solutions: Solutions, variable: &Variable, graphs: RowGraphs) -> Solutions {
    let rows = solutions.table.len();
    if let RowGraphs::Each(each) = &graphs {
        debug_assert_eq!(each.len(), rows);
    }
    let mut columns = std::mem::take(&mut solutions.table).into_columns();
    match solutions.column(variable) {
        Some(column) => {
            let mask: Vec<bool> = columns[column]
                .iter()
                .enumerate()
                .map(|(row, &id)| id == graphs.of(row) || id == UNDEF)
                .collect();
            for (row, value) in columns[column].iter_mut().enumerate() {
                *value = graphs.of(row);
            }
            solutions.table = IdTable::from_columns(columns);
            solutions.table.retain_mask(&mask);
        }
        None => {
            columns.push(match graphs {
                RowGraphs::One(graph) => vec![graph; rows],
                RowGraphs::Each(graphs) => graphs,
            });
            solutions.vars.push(variable.clone());
            solutions.table = IdTable::from_columns(columns);
        }
    }
    solutions
}

/// Columns of the variables `left` and `right` share, pairwise.
fn shared_columns(left: &Solutions, right: &Solutions) -> (Vec<usize>, Vec<usize>) {
    left.vars
        .iter()
        .enumerate()
        .filter_map(|(l, v)| Some((l, right.column(v)?)))
        .unzip()
}

fn joined_vars(left: &Solutions, right: &Solutions, right_keys: &[usize]) -> Vec<Variable> {
    let mut vars = left.vars.clone();
    vars.extend(
        right
            .vars
            .iter()
            .enumerate()
            .filter(|(c, _)| !right_keys.contains(c))
            .map(|(_, v)| v.clone()),
    );
    vars
}

/// `solutions` without its last `count` columns.
/// What a computed term holds once [`Context::id`] keeps it: a copy in the list and one as
/// the map's key (their strings, [`crate::cache::term_heap`]), with each container's room
/// for it counted at its most, twice the slot (a vector doubles; a map doubles at
/// seven-eighths full, with a control byte and the id per entry).
fn computed_bytes(term: &Term) -> usize {
    let slot = std::mem::size_of::<Term>();
    let entry = slot + std::mem::size_of::<u64>() + 1;
    let heap = crate::cache::term_heap(term);
    (2 * slot)
        .saturating_add(2 * entry * 8 / 7 + 2)
        .saturating_add(heap.saturating_mul(2))
}

/// Both alias maps and the one possible canonical child's name-map copy (late.rs);
/// that child has late expansion disabled and lives within this query. Four slots per
/// entry and two control words per slot cover growth and the first allocation.
/// Size without formatting.
fn alias_bytes(alias: &str, term: &Term) -> usize {
    fn heap(term: &Term) -> usize {
        match term {
            Term::NamedNode(n) => n.as_str().len(),
            Term::BlankNode(b) => b.as_str().len(),
            Term::Literal(l) => {
                l.value().len() + l.datatype().as_str().len() + l.language().map_or(0, str::len)
            }
            Term::Triple(t) => {
                let subject = match &t.subject {
                    nrese_rdf::NamedOrBlankNode::NamedNode(n) => n.as_str().len(),
                    nrese_rdf::NamedOrBlankNode::BlankNode(b) => b.as_str().len(),
                };
                std::mem::size_of::<nrese_rdf::Triple>()
                    + subject
                    + t.predicate.as_str().len()
                    + heap(&t.object)
            }
        }
    }
    let slots = 2 * std::mem::size_of::<(String, Alias)>()
        + std::mem::size_of::<(String, Term)>()
        + 6 * std::mem::size_of::<usize>();
    alias
        .len()
        .saturating_mul(3)
        .saturating_add(slots * 4)
        .saturating_add(heap(term))
}

/// The numbers of an expression by the variable it reads. An expression is looked up some five times
/// a grouping and may list hundreds of values: so not with the standard library's slower hash.
type Numbers = hashbrown::HashMap<(Expression, Variable), nrese_exec::IdMap<Number>>;

/// The numbers [`Context::numeric_pass`] remembered since a save point, by expression and
/// the variable it reads, and their charge: the maps go before it.
struct Remembered {
    numbers: Numbers,
    held: Reservation,
}

/// The numbers remembered for `key`: the query's, then those since each open save point.
fn remembered<'m>(
    numbers: &'m Numbers,
    since: &'m [Remembered],
    key: &(Expression, Variable),
) -> impl Iterator<Item = &'m nrese_exec::IdMap<Number>> + Clone {
    std::iter::once(numbers.get(key))
        .chain(since.iter().map(move |since| since.numbers.get(key)))
        .flatten()
}

/// `added` into `into`: an expression's map moved where `into` has none for it.
fn merge_numbers(into: &mut Numbers, added: Numbers) {
    if into.is_empty() {
        *into = added;
        return;
    }
    for (key, new) in added {
        match into.entry(key) {
            hashbrown::hash_map::Entry::Occupied(mut known) => known.get_mut().extend(new),
            hashbrown::hash_map::Entry::Vacant(place) => {
                place.insert(new);
            }
        }
    }
}

/// Lets go of the numbers of each expression in `numbers` that, with the `held` elsewhere
/// for it, are more than [`NUMBER_MEMO_ENTRIES`]: a GROUP BY over many distinct values
/// would hold all their numbers to the end of the query. How many were let go.
fn past_limit(numbers: &mut Numbers, held: impl Fn(&(Expression, Variable)) -> usize) -> usize {
    let mut let_go = 0usize;
    numbers.retain(|key, known| {
        let keep = held(key).saturating_add(known.len()) <= NUMBER_MEMO_ENTRIES;
        if !keep {
            let_go = let_go.saturating_add(known.len());
        }
        keep
    });
    let_go
}

/// An open save point ([`Context::save`]) and the query state at its start.
#[must_use = "a save point is closed by `keep` or `restore`"]
struct SavePoint {
    terms: usize,
    aliases: usize,
    decoded: usize,
    tables: Option<usize>,
    depth: usize,
    aliases_refused: bool,
}

/// What a number [`Context::numeric_pass`] remembers holds in its map: the id and the
/// number, a control byte, the map's room for it counted at its most (it doubles at
/// seven-eighths full).
fn number_bytes() -> usize {
    let entry = std::mem::size_of::<(u64, Number)>() + 1;
    2 * entry * 8 / 7 + 2
}

fn drop_last_columns(mut solutions: Solutions, count: usize) -> Solutions {
    if count == 0 {
        return solutions;
    }
    let rows = solutions.table.len();
    let mut columns = std::mem::take(&mut solutions.table).into_columns();
    columns.truncate(columns.len() - count);
    solutions.vars.truncate(solutions.vars.len() - count);
    solutions.table = if columns.is_empty() {
        IdTable::from_rows(0, std::iter::repeat_n(&[][..], rows))
    } else {
        IdTable::from_columns(columns)
    };
    solutions
}

/// The distinct values two sorted lists have in common: one merge.
fn sorted_overlap(a: &[u64], b: &[u64]) -> u64 {
    let (mut i, mut j, mut both) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                let value = a[i];
                both += 1;
                while i < a.len() && a[i] == value {
                    i += 1;
                }
                while j < b.len() && b[j] == value {
                    j += 1;
                }
            }
        }
    }
    both
}

/// The distinct matches of a key in a merged default graph, records of `stride` values
/// each, left in `matches`, and their number: a statement in several graphs matched once
/// per graph, its values the same each time. One value a record is sorted in place; longer
/// records through `scratch` (an order and the distinct records), the caller's, kept from
/// key to key: it grows (charged first) only past the largest key.
#[allow(clippy::type_complexity)]
fn distinct<B: std::ops::Deref<Target = Budget>>(
    matches: &mut ChargedVec<u64, B>,
    scratch: Option<&mut (ChargedVec<usize, B>, ChargedVec<u64, B>)>,
    stride: usize,
) -> Result<usize, BudgetExceeded> {
    match (stride, scratch) {
        (0, _) => Ok(1),
        (1, _) => {
            matches.sort_unstable();
            let mut kept = 0;
            for i in 0..matches.len() {
                if kept == 0 || matches[i] != matches[kept - 1] {
                    matches[kept] = matches[i];
                    kept += 1;
                }
            }
            matches.truncate(kept);
            Ok(kept)
        }
        (_, Some((order, unique))) => {
            let found = matches.len() / stride;
            order.clear();
            order.extend_bounded(found, 0..found)?;
            let record = |i: usize| &matches[i * stride..(i + 1) * stride];
            order.sort_unstable_by(|&a, &b| record(a).cmp(record(b)));
            unique.clear();
            unique.reserve(found * stride)?;
            let mut last = None;
            for &i in order.iter() {
                if last.is_none_or(|last| record(last) != record(i)) {
                    unique.extend_from_slice(record(i))?;
                    last = Some(i);
                }
            }
            std::mem::swap(matches, unique);
            Ok(matches.len() / stride)
        }
        (_, None) => unreachable!("scratch for records of several values"),
    }
}

/// The most a sort of `table` ([`IdTable::sort_by`]) holds beside it, per row: (value, row)
/// pairs, then the rows' order, and each column gathered anew (all at once in parallel).
fn sort_scratch_bytes(table: &IdTable) -> usize {
    table.len().saturating_mul(4 + 16.max(8 * table.width()))
}

/// Room in `table` for `rows` more rows, charged to `held` (which holds exactly `table`'s
/// capacity) before the columns grow: the capacity doubles, up to `most` rows, where the
/// budget has room, else grows by what is asked. The old capacity and the new are both
/// held while the columns move.
fn reserve_rows<B: std::ops::Deref<Target = Budget>>(
    table: &mut IdTable,
    held: &mut Reservation<B>,
    rows: usize,
    most: usize,
) -> Result<(), BudgetExceeded> {
    // What room for so many rows counts is the table's to say: without columns, its rows
    // after the first ([`IdTable::bytes_for_rows`]).
    let needed = table.len().saturating_add(rows);
    let room = table.len() + table.spare_rows();
    if needed <= room {
        return Ok(());
    }
    let doubled = room.saturating_mul(2).min(most).max(needed);
    let mut grow = |capacity: usize| -> Result<(), BudgetExceeded> {
        let old = held.bytes();
        held.charge(table.bytes_for_rows(capacity))?;
        table.reserve_exact(capacity - table.len());
        held.release(old);
        // An allocator may hand out more than asked: held too.
        let actual = table.memory_bytes();
        if actual > held.bytes() {
            held.charge(actual - held.bytes())?;
        }
        Ok(())
    };
    grow(doubled).or_else(|_| grow(needed))
}

/// The most spare room, in bytes, a finished table keeps ([`fitted`]) where moving the columns
/// for less costs a small query more than the room is worth.
const SPARE_KEPT: usize = 1 << 10;

/// The finished `table` without its spare room, where that is more than `kept` bytes, so that
/// the step after it finds as much room as where the table couldn't double ([`reserve_rows`]).
/// Column by column, each one's old room released before the next moves, as far as the budget has
/// room for one column twice; `held` holds exactly the table's capacity throughout.
#[inline(always)]
fn fitted<B: std::ops::Deref<Target = Budget>>(
    table: &mut IdTable,
    held: &mut Reservation<B>,
    kept: usize,
) {
    let spare = held.bytes() - table.bytes_for_rows(table.len());
    if spare > kept && table.width() > 0 {
        moved_to_fit(table, held);
    }
}

/// [`fitted`]'s move, apart from its question: most tables of a small query have nothing to give
/// back, and a call for each cost it more than the question.
#[cold]
#[inline(never)]
fn moved_to_fit<B: std::ops::Deref<Target = Budget>>(
    table: &mut IdTable,
    held: &mut Reservation<B>,
) {
    let mut columns = std::mem::take(table).into_columns();
    for column in columns.iter_mut().filter(|c| c.capacity() > c.len()) {
        if held.charge_unrecorded(size_of_val(&column[..])).is_err() {
            break;
        }
        let old = column.capacity() * size_of::<u64>();
        // A copy: an allocator may shrink a block in place and keep all of it.
        *column = column.to_vec();
        held.release(old);
    }
    *table = IdTable::from_columns(columns);
}

/// [`reserve_rows`] for `rows` more rows, then the rows `table` has room for: the index
/// join probe's rare growth, kept out of its loop over rows (PR #84's timing: with it inlined
/// there, the probe took more cycles at the same instruction count).
#[cold]
#[inline(never)]
fn grown_room<B: std::ops::Deref<Target = Budget>>(
    table: &mut IdTable,
    held: &mut Reservation<B>,
    rows: usize,
) -> Result<usize, BudgetExceeded> {
    reserve_rows(table, held, rows, usize::MAX)?;
    Ok(table.len() + table.spare_rows())
}

fn has_undef(table: &IdTable, columns: &[usize]) -> bool {
    columns.iter().any(|&c| table.column(c).contains(&UNDEF))
}

/// True if every conjunct of `expr` is applied while the joins of `patterns` run: it can
/// move (no EXISTS, no draws per row) and the patterns bind all its variables.
fn placed_in(expr: &Expression, patterns: &[TriplePattern]) -> bool {
    let bound: Vec<Variable> = patterns.iter().flat_map(triple_variables).collect();
    let mut conjuncts = Vec::new();
    pushdown::conjuncts_of(expr, &mut conjuncts);
    conjuncts.into_iter().all(|conjunct| {
        !contains_any_exists(conjunct)
            && pushdown::movable(conjunct)
            && expression_variables(conjunct)
                .iter()
                .all(|v| bound.contains(v))
    })
}

/// Sorted, disjoint id ranges for membership tests: ranges of at most 64 ids of one kind in
/// a bitmap over their payloads, the wider ones in a sorted list searched by their ends.
/// A string test's passing terms can merge into thousands of wide runs (3,114 of 737,454
/// ranges for a broad prefix over input-order ids), so the list is never walked.
struct IdSet {
    /// Per kind tag: a bitmap over payloads, if the kind has single ids.
    bits: Vec<Vec<u64>>,
    /// Inclusive raw ranges, increasing and apart.
    wide: Vec<(u64, u64)>,
}

impl IdSet {
    fn new(ranges: &[(TermId, TermId)]) -> Self {
        let mut set = IdSet {
            bits: vec![Vec::new(); 16],
            wide: Vec::new(),
        };
        for &(low, high) in ranges {
            if low.kind() != high.kind() || high.payload() - low.payload() >= 64 {
                set.wide.push((low.raw(), high.raw()));
                continue;
            }
            let bits = &mut set.bits[low.kind() as usize];
            for payload in low.payload()..=high.payload() {
                let word = (payload / 64) as usize;
                if bits.len() <= word {
                    bits.resize(word + 1, 0);
                }
                bits[word] |= 1 << (payload % 64);
            }
        }
        debug_assert!(
            set.wide.windows(2).all(|w| w[0].1 < w[1].0),
            "sorted, disjoint"
        );
        set
    }

    #[inline]
    fn contains(&self, id: u64) -> bool {
        let term = TermId::from_raw(id);
        let payload = term.payload();
        let in_bits = self.bits[term.kind() as usize]
            .get((payload / 64) as usize)
            .is_some_and(|word| word & (1 << (payload % 64)) != 0);
        // The first wide range not ending below `id` is the only one that can hold it.
        let at = self.wide.partition_point(|&(_, high)| high < id);
        in_bits || self.wide.get(at).is_some_and(|&(low, _)| low <= id)
    }
}

/// The columns (indexes into `vars`) a scan of `scan` in `permutation` is sorted on: its
/// free components in permutation order.
fn sorted_columns(scan: &ScanPattern, permutation: Permutation, vars: &[Variable]) -> Vec<usize> {
    let mut sorted = Vec::new();
    for &component in permutation.order().iter() {
        if let Slot::Var(v) = &scan.slots[component]
            && let Some(column) = vars.iter().position(|x| x == v)
            && !sorted.contains(&column)
        {
            sorted.push(column);
        }
    }
    sorted
}

fn triple_variables(triple: &TriplePattern) -> Vec<Variable> {
    let term = |t: &TermPattern| match t {
        TermPattern::Variable(v) => Some(v.clone()),
        TermPattern::BlankNode(b) => Some(internal::blank_variable(b)),
        _ => None,
    };
    let predicate = match &triple.predicate {
        NamedNodePattern::Variable(v) => Some(v.clone()),
        NamedNodePattern::NamedNode(_) => None,
    };
    [term(&triple.subject), predicate, term(&triple.object)]
        .into_iter()
        .flatten()
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    Var(Variable),
    Const(TermId),
    /// The graph position of a pattern in the merged default graph: any graph, and a
    /// statement that several graphs hold counts once. Reads in this scope use a
    /// graph-last order, where the copies of a statement are adjacent, and drop them.
    Merged,
}

impl Slot {
    fn is_var(&self, variable: &Variable) -> bool {
        matches!(self, Slot::Var(v) if v == variable)
    }
}

/// A triple pattern with constants resolved to ids, in a graph: `slots[3]` is the default
/// graph, a named graph, a graph variable (any named graph, inside `GRAPH ?g`), or
/// [`Slot::Merged`].
#[derive(Clone, Debug)]
struct ScanPattern {
    slots: [Slot; 4],
}

impl ScanPattern {
    fn quad_pattern(&self) -> QuadPattern {
        let constant = |slot: &Slot| match slot {
            Slot::Const(id) => Some(*id),
            Slot::Var(_) | Slot::Merged => None,
        };
        QuadPattern {
            subject: constant(&self.slots[0]),
            predicate: constant(&self.slots[1]),
            object: constant(&self.slots[2]),
            graph: match &self.slots[3] {
                Slot::Const(id) => GraphSelector::Exact(*id),
                Slot::Var(_) => GraphSelector::AnyNamed,
                Slot::Merged => GraphSelector::Any,
            },
        }
    }

    /// True if the pattern is in the default graph (statistics, ranges and the
    /// worst-case-optimal join assume it).
    fn in_default_graph(&self) -> bool {
        matches!(self.slots[3], Slot::Const(id) if id == TermId::DEFAULT_GRAPH)
    }

    /// True if the pattern reads the merged default graph: index reads may then return a
    /// statement once per graph that holds it, and the reader drops the copies.
    fn merged(&self) -> bool {
        matches!(self.slots[3], Slot::Merged)
    }

    /// Distinct variables in subject, predicate, object, graph order.
    fn vars(&self) -> Vec<Variable> {
        let mut vars: Vec<Variable> = Vec::new();
        for slot in &self.slots {
            if let Slot::Var(v) = slot
                && !vars.contains(v)
            {
                vars.push(v.clone());
            }
        }
        vars
    }

    /// The first component of `permutation`'s order that this pattern leaves unbound.
    fn first_free(&self, permutation: Permutation) -> Option<usize> {
        permutation
            .order()
            .into_iter()
            .find(|&c| matches!(self.slots[c], Slot::Var(_)))
    }

    fn repeats_variable(&self) -> bool {
        for i in 0..self.slots.len() {
            let Slot::Var(a) = &self.slots[i] else {
                continue;
            };
            for slot in &self.slots[i + 1..] {
                if let Slot::Var(b) = slot
                    && a == b
                {
                    return true;
                }
            }
        }
        false
    }

    /// A permutation whose free part starts with `sort_var`, if one exists; any usable one
    /// otherwise. A constant graph takes a graph-first order; a graph variable and the
    /// merged default graph take a graph-last one (their graphs are not a prefix, and in a
    /// graph-last order the copies of a statement are adjacent).
    fn permutation_for(&self, sort_var: Option<&Variable>) -> Permutation {
        const GRAPH_FIRST: [Permutation; 4] = [
            Permutation::Gspo,
            Permutation::Gpos,
            Permutation::Gosp,
            Permutation::Gpso,
        ];
        const GRAPH_LAST: [Permutation; 3] =
            [Permutation::Spog, Permutation::Posg, Permutation::Ospg];
        let candidates: &[Permutation] = match self.slots[3] {
            Slot::Const(_) => &GRAPH_FIRST,
            Slot::Var(_) | Slot::Merged => &GRAPH_LAST,
        };
        let bound = |component: usize| matches!(self.slots[component], Slot::Const(_));
        let usable = |p: &Permutation| {
            let order = p.order();
            let prefix = order.iter().take_while(|&&c| bound(c)).count();
            order[prefix..].iter().all(|&c| !bound(c))
        };
        let first_free = |p: &Permutation| p.order().into_iter().find(|&c| !bound(c));
        let wanted = sort_var.and_then(|v| (0..4).find(|&c| self.slots[c].is_var(v)));
        candidates
            .iter()
            .copied()
            .filter(usable)
            .find(|p| wanted.is_none() || first_free(p) == wanted)
            .or_else(|| candidates.iter().copied().find(usable))
            .expect("GSPO or SPOG/POSG/OSPG answer every pattern with a bound prefix")
    }
}

/// An `INSERT` template's term with the row's values: template blank nodes fresh per row
/// (`fresh` maps their labels), triple terms filled part by part. `None` if a variable is
/// unbound or a triple term would get a subject that is no IRI or blank node; the refusal
/// where a triple term would nest past the ceiling (the update fails whole).
fn fill_template(
    t: &TermPattern,
    value: &dyn Fn(&Variable) -> Option<Term>,
    fresh: &mut HashMap<String, nrese_rdf::BlankNode>,
) -> Result<Option<Term>, nrese_rdf::TermTooDeep> {
    Ok(Some(match t {
        TermPattern::NamedNode(n) => n.clone().into(),
        TermPattern::Literal(l) => l.clone().into(),
        TermPattern::BlankNode(b) => fresh
            .entry(b.as_str().to_owned())
            .or_default()
            .clone()
            .into(),
        TermPattern::Variable(v) => match value(v) {
            Some(term) => term,
            None => return Ok(None),
        },
        TermPattern::Triple(t) => {
            let subject = match fill_template(&t.subject, value, fresh)? {
                Some(Term::NamedNode(n)) => nrese_rdf::NamedOrBlankNode::from(n),
                Some(Term::BlankNode(b)) => b.into(),
                _ => return Ok(None),
            };
            let predicate = match &t.predicate {
                NamedNodePattern::NamedNode(n) => n.clone(),
                NamedNodePattern::Variable(v) => match value(v) {
                    Some(Term::NamedNode(n)) => n,
                    _ => return Ok(None),
                },
            };
            let Some(object) = fill_template(&t.object, value, fresh)? else {
                return Ok(None);
            };
            expr::triple_within(subject, predicate, object)?
        }
    }))
}

/// A `DELETE` template's term with the row's values; `None` if a variable is unbound or a
/// triple term would get a subject that is no IRI or blank node; the refusal past the ceiling,
/// as [`fill_template`]'s.
fn fill_ground(
    t: &nrese_sparql_syntax::term::GroundTermPattern,
    value: &dyn Fn(&Variable) -> Option<Term>,
) -> Result<Option<Term>, nrese_rdf::TermTooDeep> {
    Ok(Some(match t {
        nrese_sparql_syntax::term::GroundTermPattern::NamedNode(n) => Term::from(n.clone()),
        nrese_sparql_syntax::term::GroundTermPattern::Literal(l) => Term::from(l.clone()),
        nrese_sparql_syntax::term::GroundTermPattern::Variable(v) => match value(v) {
            Some(term) => term,
            None => return Ok(None),
        },
        nrese_sparql_syntax::term::GroundTermPattern::Triple(t) => {
            let subject = match fill_ground(&t.subject, value)? {
                Some(Term::NamedNode(n)) => nrese_rdf::NamedOrBlankNode::from(n),
                Some(Term::BlankNode(b)) => b.into(),
                _ => return Ok(None),
            };
            let predicate = match &t.predicate {
                nrese_sparql_syntax::term::NamedNodePattern::NamedNode(n) => n.clone(),
                nrese_sparql_syntax::term::NamedNodePattern::Variable(v) => {
                    match value(&v.clone()) {
                        Some(Term::NamedNode(n)) => n,
                        _ => return Ok(None),
                    }
                }
            };
            let Some(object) = fill_ground(&t.object, value)? else {
                return Ok(None);
            };
            expr::triple_within(subject, predicate, object)?
        }
    }))
}
