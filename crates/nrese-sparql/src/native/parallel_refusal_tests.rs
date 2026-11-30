//! Parallel operators under a per-query memory limit. Spec (`docs/limits.md`, "Memory and
//! stopping"): parallel scheduling never causes a refusal: a query is refused only where it
//! would also be refused with its parallel parts run one at a time.
//!
//! Each test finds, through the public evaluator, the least limit under which a query answers
//! on a pool of one worker, and on a pool of eight trial after trial, and holds the second to
//! the first ([`many_never_above_one`]). A pool of one runs a parallel operator's parts one
//! after another, in order. One test per operator whose parallel parts charge the query's
//! budget.

use super::pass_fallback_tests::{grouped, options, repeated, snapshot};
use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad};
use nrese_sparql_syntax::SparqlParser;

/// Whether a query answers under a limit, in bytes, on a pool (false where its memory limit
/// refuses it).
type Answers<'a> = dyn Fn(usize, &rayon::ThreadPool) -> bool + 'a;

/// The rows `query` answers on `snapshot` under `options` on `pool`; `None` where its memory
/// limit refuses it. Any other error fails the test.
fn rows_under(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
    pool: &rayon::ThreadPool,
) -> Option<Vec<crate::QuerySolution>> {
    let refused = |error: QueryEvaluationError| match error {
        QueryEvaluationError::MemoryLimit(_) => None,
        other => panic!("{other:?}"),
    };
    pool.install(|| match crate::evaluate_query(snapshot, query, options) {
        Ok(crate::QueryResults::Solutions(rows)) => rows
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_or_else(refused, Some),
        Ok(_) => panic!("not solutions"),
        Err(error) => refused(error),
    })
}

/// The least limit, to the byte, under which `answers` answers on `pool` in each of three
/// runs, between `refused`, where it doesn't, and `fits`, where it does.
fn least_answering(
    answers: &Answers<'_>,
    pool: &rayon::ThreadPool,
    (mut refused, mut fits): (usize, usize),
) -> usize {
    let always = |limit| (0..3).all(|_| answers(limit, pool));
    while fits - refused > 1 {
        let mid = refused + (fits - refused) / 2;
        if always(mid) {
            fits = mid;
        } else {
            refused = mid;
        }
    }
    fits
}

fn pool(threads: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .expect("a pool")
}

/// Spec: see the module. The least limit under which `answers` answers on one worker, found
/// in `bracket` (refused at its lower end, answered at its upper); then on eight workers, in
/// each of 10 trials, the least limit under which it answers, which must not be above it.
fn many_never_above_one(answers: &Answers<'_>, (low, high): (usize, usize)) {
    let one_worker = pool(1);
    assert!(!answers(low, &one_worker), "refused at {low}");
    assert!(answers(high, &one_worker), "answers at {high}");
    let one = least_answering(answers, &one_worker, (low, high));
    let many = pool(8);
    let figures: Vec<usize> = (0..10)
        .map(|_| {
            if !(0..3).all(|_| answers(one, &many)) {
                return least_answering(answers, &many, (one, high));
            }
            match answers(one / 2, &many) {
                // At most this (an answer one worker can't give: allowed).
                true => one / 2,
                false => least_answering(answers, &many, (one / 2, one)),
            }
        })
        .collect();
    let above: Vec<usize> = figures.iter().copied().filter(|&f| f > one).collect();
    assert!(
        above.is_empty(),
        "one worker answers from {one} bytes; eight needed {above:?} (all: {figures:?})"
    );
}

fn node(iri: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{iri}"))
}

/// A store of `quads` (subject, predicate, object) in the default graph.
fn store(quads: impl IntoIterator<Item = (NamedNode, NamedNode, Term)>) -> Engine {
    let config = EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    };
    let engine = Engine::new(config).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o) in quads {
        tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// Spec: see the module. `AVG(?v * 2)` over [`repeated`] (20,480 rows in 4,096 groups) is
/// aggregated in three parallel parts of groups ([`Context::aggregate_groups`]) where its
/// one pass doesn't fit.
#[test]
fn grouped_parts_on_many_workers_are_refused_only_where_one_worker_is() {
    let snapshot = snapshot();
    let text = grouped(&repeated(), "(AVG(?v * 2) AS ?t)");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        rows_under(&snapshot, &query, &options(Some(limit)), pool)
            .inspect(|rows| assert_eq!(rows.len(), 4_096, "a row a group"))
            .is_some()
    };
    many_never_above_one(&answers, (200_000, 6_000_000));
}

/// Spec: see the module. An index join of 8,192 rows probed in two chunks
/// ([`Context::probe_join`]) whose outputs differ: each of the first 4,096 keys matches eight
/// statements, each of the others one. A chunk's output doubles where the budget has room,
/// so what it keeps, and the cost of joining the chunks, follow the order they ran in.
#[test]
fn index_join_chunks_on_many_workers_are_refused_only_where_one_worker_is() {
    let marked = (0..8_192).map(|i| (node(&format!("s{i}")), node("k"), node("yes").into()));
    let matches = (0..8_192).flat_map(|i| {
        let fanout = if i < 4_096 { 8 } else { 1 };
        (0..fanout).map(move |j| {
            (
                node(&format!("s{i}")),
                node("p"),
                node(&format!("o{i}-{j}")).into(),
            )
        })
    });
    let engine = store(marked.chain(matches));
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?o WHERE { ?s <urn:k> <urn:yes> . ?s <urn:p> ?o }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        let options = QueryOptions {
            index_joins: Some(true),
            ..options(Some(limit))
        };
        rows_under(&snapshot, &query, &options, pool)
            .inspect(|rows| assert_eq!(rows.len(), 4_096 * 8 + 4_096, "every match"))
            .is_some()
    };
    many_never_above_one(&answers, (10_000, 64 << 20));
}

/// Spec: see the module. A spatial filter's literals from the index ([`Context::seed_literals`]):
/// 24,576 points within one polygon of 256 vertices, tested in three parallel chunks. A
/// chunk's workspace holds the polygon's bound with the index's shapes where the budget has
/// room, else charges each pair's.
#[test]
fn spatial_chunks_on_many_workers_are_refused_only_where_one_worker_is() {
    const GEO: &str = "http://www.opengis.net/ont/geosparql#";
    let wkt = NamedNode::new_unchecked(format!("{GEO}wktLiteral"));
    let as_wkt = NamedNode::new_unchecked(format!("{GEO}asWKT"));
    let points = 24_576;
    let engine = store((0..points).map(|i| {
        let point = Literal::new_typed_literal(format!("POINT({i} {i})"), wkt.clone());
        (node(&format!("g{i}")), as_wkt.clone(), point.into())
    }));
    let snapshot = engine.snapshot();
    // A square from (-1, -1) to (30000, 30000), 64 vertices a side.
    let side = |k: usize| -1.0 + 30_001.0 * k as f64 / 64.0;
    let ring: Vec<String> = (0..64)
        .map(|k| format!("{} -1", side(k)))
        .chain((0..64).map(|k| format!("30000 {}", side(k))))
        .chain((0..64).map(|k| format!("{} 30000", side(64 - k))))
        .chain((0..64).map(|k| format!("-1 {}", side(64 - k))))
        .chain(std::iter::once("-1 -1".to_owned()))
        .collect();
    let text = format!(
        "SELECT ?g WHERE {{ ?g <{GEO}asWKT> ?w FILTER(<{}sfWithin>(?w, \"POLYGON(({}))\"^^<{GEO}wktLiteral>)) }}",
        super::geo::GEOF,
        ring.join(", ")
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        let options = QueryOptions {
            as_written: false,
            ..options(Some(limit))
        };
        rows_under(&snapshot, &query, &options, pool)
            .inspect(|rows| assert_eq!(rows.len(), points, "every point"))
            .is_some()
    };
    many_never_above_one(&answers, (10_000, 256 << 20));
}

/// 131,072 subjects each with one `<urn:q>` statement to an object of its own: two group walk
/// parts of 65,536 keys ([`nrese_engine`]'s `GROUP_PART`) in the one run they are written to.
fn walked() -> Engine {
    store((0..131_072).map(|i| {
        let object: Term = node(&format!("o{i}")).into();
        (node(&format!("s{i}")), node("q"), object)
    }))
}

/// Spec: see the module. A `GROUP BY` with `COUNT(*)` over 131,072 distinct keys, counted by
/// the index's group walk, in two parallel parts where the budget's room covers the walk's
/// peak.
#[test]
fn group_walk_parts_on_many_workers_are_refused_only_where_one_worker_is() {
    let engine = walked();
    let snapshot = engine.snapshot();
    let text = "SELECT ?s (COUNT(*) AS ?n) WHERE { ?s <urn:q> ?o } GROUP BY ?s";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        rows_under(&snapshot, &query, &options(Some(limit)), pool)
            .inspect(|rows| assert_eq!(rows.len(), 131_072, "a row a key"))
            .is_some()
    };
    many_never_above_one(&answers, (10_000, 256 << 20));
}

/// Spec: see the module. `COUNT(*)` of `?a <urn:p>* ?b` counts every node of the graph with
/// itself ([`Snapshot::node_count_in`]: its subjects' and its objects' walks at once, each
/// in parts, where the room covers both peaks). The count is kept for a version once found,
/// so each run first writes a statement to a graph of its own: a new version, counted anew.
#[test]
fn node_count_walks_on_many_workers_are_refused_only_where_one_worker_is() {
    let engine = walked();
    let mut tx = engine.transaction();
    tx.insert(Quad::new(node("s0"), node("p"), node("s1"), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let runs = std::sync::atomic::AtomicUsize::new(0);
    let text = "SELECT (COUNT(*) AS ?n) WHERE { ?a <urn:p>* ?b }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        let run = runs.fetch_add(1, AtomicOrdering::Relaxed);
        let mut tx = engine.transaction();
        let churn = GraphName::NamedNode(node("churn"));
        tx.insert(Quad::new(node(&format!("c{run}")), node("c"), node("c"), churn).as_ref());
        tx.commit().unwrap();
        rows_under(&engine.snapshot(), &query, &options(Some(limit)), pool)
            .inspect(|rows| assert_eq!(rows.len(), 1, "one count"))
            .is_some()
    };
    many_never_above_one(&answers, (10_000, 256 << 20));
}
