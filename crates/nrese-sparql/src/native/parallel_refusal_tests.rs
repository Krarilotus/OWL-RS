//! Parallel operators under a per-query memory limit. Spec (`docs/limits.md`, "Memory and
//! stopping"): parallel scheduling never causes a refusal: a query is refused only where it
//! would also be refused with its parallel parts run one at a time.
//!
//! Each test finds, through the public evaluator, the least limit under which a query answers
//! on a pool of one worker, and checks that a pool of eight answers under it, trial after
//! trial ([`many_never_above_one`]). A pool of one runs a parallel operator's parts one
//! after another, in order. One test per operator whose parallel parts charge the query's
//! budget. The full form (the nightly tier, `NRESE_CHECK_TIER=nightly`) judges each limit on
//! three runs, over 10 trials; the default form on one run, in one trial.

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

/// The runs each limit is judged on, and the trials on eight workers: the full form's under
/// the nightly tier, else the default form's.
fn form() -> (usize, usize) {
    match crate::check_tier::nightly() {
        true => (3, 10),
        false => (1, 1),
    }
}

/// The least limit, to the byte, under which `answers` answers on `pool` in each of `runs`
/// runs, between `refused`, where it doesn't, and `fits`, where it does.
fn least_answering(
    answers: &Answers<'_>,
    pool: &rayon::ThreadPool,
    (mut refused, mut fits): (usize, usize),
    runs: usize,
) -> usize {
    let always = |limit| (0..runs).all(|_| answers(limit, pool));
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
/// each trial, an answer under it. Where eight workers are refused there, the least limit
/// they need is found for the failure's message.
fn many_never_above_one(answers: &Answers<'_>, (low, high): (usize, usize)) {
    let (runs, trials) = form();
    let one_worker = pool(1);
    assert!(!answers(low, &one_worker), "refused at {low}");
    assert!(answers(high, &one_worker), "answers at {high}");
    let one = least_answering(answers, &one_worker, (low, high), runs);
    eprintln!("one worker answers from {one} bytes");
    let many = pool(8);
    let above: Vec<usize> = (0..trials)
        .filter(|_| !(0..runs).all(|_| answers(one, &many)))
        .map(|_| least_answering(answers, &many, (one, high), runs))
        .collect();
    assert!(
        above.is_empty(),
        "one worker answers from {one} bytes; eight needed {above:?} in {} of {trials} trials",
        above.len()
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

/// Spec: see the module. An index join of 65,536 keys probed in 16 chunks of 4,096
/// ([`Context::probe_join`], [`PROBE_CHUNK`]), two columns wide: the last chunk's first key
/// matches 4,097 statements, no other key any. A chunk's table starts with a row a key
/// (64 KiB) and doubles where the budget has room. In order, the last chunk grows beside
/// every other chunk's table and grows by what it needs; where it grows before others have
/// started, it doubles, and joining the chunks then costs 64 KiB more. (Other subjects'
/// `<urn:p>` statements make that pattern the larger one, so the join starts from the keys.)
#[test]
fn index_join_chunks_on_many_workers_are_refused_only_where_one_worker_is() {
    let keys = 16 * PROBE_CHUNK;
    let engine = store((0..keys).map(|i| (node(&format!("s{i}")), node("k"), node("yes").into())));
    // The keys in the order the join reads them (by id): the last chunk's first.
    let read = engine.snapshot();
    let mut ids: Vec<(u64, usize)> = (0..keys)
        .map(|i| {
            let id = read.lookup(node(&format!("s{i}")).as_ref().into());
            (id.expect("stored").raw(), i)
        })
        .collect();
    ids.sort_unstable();
    let grower = node(&format!("s{}", ids[15 * PROBE_CHUNK].1));
    let mut tx = engine.transaction();
    for j in 0..=PROBE_CHUNK {
        let quad = Quad::new(
            grower.clone(),
            node("p"),
            node(&format!("o{j}")),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    for i in 0..2 * keys - (PROBE_CHUNK + 1) {
        let quad = Quad::new(
            node(&format!("u{i}")),
            node("p"),
            node("x"),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?o WHERE { ?s <urn:k> <urn:yes> . ?s <urn:p> ?o }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        let options = QueryOptions {
            index_joins: Some(true),
            ..options(Some(limit))
        };
        rows_under(&snapshot, &query, &options, pool)
            .inspect(|rows| assert_eq!(rows.len(), PROBE_CHUNK + 1, "every match"))
            .is_some()
    };
    many_never_above_one(&answers, (10_000, 64 << 20));
}

/// Spec: see the module. A spatial filter's literals from the index ([`Context::seed_literals`]):
/// 16,384 points in two parallel chunks, each within the box of a triangle and outside it,
/// so that no chunk keeps any. A chunk's output is reserved for all its candidates (64 KiB),
/// and its workspace is held until it ends: the triangle's bound with the index's largest
/// shape (a multipoint outside the box) where the budget has room, else a point's with the
/// triangle. In order, one chunk's workspace is held at a time; in parallel, both.
#[test]
fn spatial_chunks_on_many_workers_are_refused_only_where_one_worker_is() {
    const GEO: &str = "http://www.opengis.net/ont/geosparql#";
    let wkt = NamedNode::new_unchecked(format!("{GEO}wktLiteral"));
    let as_wkt = NamedNode::new_unchecked(format!("{GEO}asWKT"));
    let points = 2 * PARALLEL_EXPRESSION_ROWS;
    let far: Vec<String> = (0..512)
        .map(|k| format!("({} {})", -5_000 - k, -5_000 - k))
        .collect();
    let multipoint =
        Literal::new_typed_literal(format!("MULTIPOINT({})", far.join(", ")), wkt.clone());
    let engine = store(
        (1..=points)
            .map(|i| {
                let point = Literal::new_typed_literal(format!("POINT({i} {i})"), wkt.clone());
                (node(&format!("g{i}")), as_wkt.clone(), point.into())
            })
            .chain(std::iter::once((
                node("far"),
                as_wkt.clone(),
                multipoint.into(),
            ))),
    );
    let snapshot = engine.snapshot();
    // Above the line y = x + 1: its box holds every point, the triangle none.
    let text = format!(
        "SELECT ?g WHERE {{ ?g <{GEO}asWKT> ?w FILTER(<{}sfWithin>(?w, \"POLYGON((0 1, 0 30000, 29999 30000, 0 1))\"^^<{GEO}wktLiteral>)) }}",
        super::geo::GEOF,
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        let options = QueryOptions {
            as_written: false,
            ..options(Some(limit))
        };
        rows_under(&snapshot, &query, &options, pool)
            .inspect(|rows| assert!(rows.is_empty(), "no point within"))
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
