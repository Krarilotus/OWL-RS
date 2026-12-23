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

/// The rows `query` answers on `snapshot` under `options`; `None` where its memory limit
/// refuses it. Any other error fails the test.
fn rows_of(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
) -> Option<Vec<crate::QuerySolution>> {
    let refused = |error: QueryEvaluationError| match error {
        QueryEvaluationError::MemoryLimit(_) => None,
        other => panic!("{other:?}"),
    };
    match crate::evaluate_query(snapshot, query, options) {
        Ok(crate::QueryResults::Solutions(rows)) => rows
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .map_or_else(refused, Some),
        Ok(_) => panic!("not solutions"),
        Err(error) => refused(error),
    }
}

/// [`rows_of`] on `pool`.
fn rows_under(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
    pool: &rayon::ThreadPool,
) -> Option<Vec<crate::QuerySolution>> {
    pool.install(|| rows_of(snapshot, query, options))
}

/// [`rows_of`] on this thread, the parallel phase of an operator with `order.len()` parts run
/// in `order`, one part after another ([`nrese_exec::parts::force_order`]).
fn rows_in_order(
    snapshot: &Snapshot,
    query: &Query,
    options: &QueryOptions,
    order: &[usize],
) -> Option<Vec<crate::QuerySolution>> {
    nrese_exec::parts::force_order(Some(order.to_vec()));
    let rows = rows_of(snapshot, query, options);
    nrese_exec::parts::force_order(None);
    rows
}

/// Spec: see the module, for orders of the parallel phase given, not found by a pool. The
/// least limit under which `answers` answers with its parts in index order, to the byte, in
/// `bracket` (refused at its lower end, answered at its upper); then each of `orders` answers
/// under it.
fn every_order_answers_where_index_order_does(
    answers: &dyn Fn(usize, &[usize]) -> bool,
    orders: &[Vec<usize>],
    (mut refused, mut fits): (usize, usize),
) {
    let in_order: Vec<usize> = (0..orders[0].len()).collect();
    assert!(!answers(refused, &in_order), "refused at {refused}");
    assert!(answers(fits, &in_order), "answers at {fits}");
    while fits - refused > 1 {
        let mid = refused + (fits - refused) / 2;
        if answers(mid, &in_order) {
            fits = mid;
        } else {
            refused = mid;
        }
    }
    eprintln!("in index order, answers from {fits} bytes");
    let other: Vec<&Vec<usize>> = orders.iter().filter(|o| !answers(fits, o)).collect();
    assert!(
        other.is_empty(),
        "in index order answers from {fits} bytes; refused there in orders {other:?}"
    );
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

/// Spec: see the module. The least limit under which `answers` answers on one worker in each
/// of the form's runs, found in `bracket` (refused at its lower end, answered at its upper);
/// then on eight workers, in each trial, an answer under it. Where eight workers are refused
/// there, the least limit they need is found for the failure's message.
fn many_never_above_one(answers: &Answers<'_>, bracket: (usize, usize)) {
    many_never_above_one_probed(answers, bracket, form().0);
}

/// [`many_never_above_one`], its one-worker search judging each limit on `probe_runs` runs.
/// One worker runs the parts one after another, in index order, reading nothing of its pool
/// (`nrese_exec::parts`), so the limit that search finds is then judged on all the form's
/// runs: where one of those is refused, the search goes on above it, on every run. The limit
/// is the one a search on every run finds, for fewer runs a probe.
fn many_never_above_one_probed(
    answers: &Answers<'_>,
    (low, high): (usize, usize),
    probe_runs: usize,
) {
    let (runs, trials) = form();
    let one_worker = pool(1);
    assert!(!answers(low, &one_worker), "refused at {low}");
    assert!(answers(high, &one_worker), "answers at {high}");
    let mut one = least_answering(answers, &one_worker, (low, high), probe_runs.min(runs));
    if !(probe_runs..runs).all(|_| answers(one, &one_worker)) {
        eprintln!("one worker refused at {one} bytes in a later run");
        one = least_answering(answers, &one_worker, (one, high), runs);
    }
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

/// Spec: see the module. Four groups of 5,120 values made by a regular expression, 10 MB a group
/// while it is counted: the room that the threads searched in is there for the parts that run again.
#[test]
fn grouped_parts_that_search_are_refused_only_where_one_worker_is() {
    let snapshot = snapshot();
    let values: Vec<(u32, u32)> = (0..4 * 5_120).map(|i| (i / 5_120, i)).collect();
    let made = format!(r#"REPLACE("a{}", "^a", STR(?v))"#, "x".repeat(2_000));
    let text = grouped(&values, &format!("(COUNT(DISTINCT {made}) AS ?t)"));
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let answers = |limit: usize, pool: &rayon::ThreadPool| {
        rows_under(&snapshot, &query, &options(Some(limit)), pool)
            .inspect(|rows| assert_eq!(rows.len(), 4, "a row a group"))
            .is_some()
    };
    many_never_above_one(&answers, (8_000_000, 200_000_000));
}

/// `keys` subjects `s0`, `s1`, … each with `<urn:k> <urn:yes>`, and their numbers in the order
/// an index join reads them (by id).
fn marked(keys: usize) -> (Engine, Vec<usize>) {
    let engine = store((0..keys).map(|i| (node(&format!("s{i}")), node("k"), node("yes").into())));
    let read = engine.snapshot();
    let mut ids: Vec<(u64, usize)> = (0..keys)
        .map(|i| {
            let id = read.lookup(node(&format!("s{i}")).as_ref().into());
            (id.expect("stored").raw(), i)
        })
        .collect();
    ids.sort_unstable();
    (engine, ids.into_iter().map(|(_, i)| i).collect())
}

/// 65,536 keys ([`marked`]) for an index join in 16 chunks of 4,096 ([`PROBE_CHUNK`]): the
/// last chunk's first key matches 4,097 `<urn:p>` statements, no other key any. (Other
/// subjects' `<urn:p>` statements make that pattern the larger one, so the join starts from
/// the keys.)
fn sixteen_chunks() -> Engine {
    let keys = 16 * PROBE_CHUNK;
    let (engine, read) = marked(keys);
    let grower = node(&format!("s{}", read[15 * PROBE_CHUNK]));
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
    engine
}

/// Spec: see the module. An index join of [`sixteen_chunks`], two columns wide
/// ([`Context::probe_join`]). A chunk's table starts with a row a key (64 KiB) and doubles
/// where the budget has room. In order, the last chunk grows beside every other chunk's table
/// and grows by what it needs; where it grows before others have started, it doubles, and
/// joining the chunks then costs 64 KiB more.
#[test]
fn index_join_chunks_on_many_workers_are_refused_only_where_one_worker_is() {
    let engine = sixteen_chunks();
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

/// Spec: see the module; the join of the chunks' tables is the operator's, judged with them.
/// An index join of [`sixteen_chunks`] from a two-column input (`?s ?k`), one new column
/// (`?o`): with the last chunk run first, its table doubles (it finds room) and it keeps
/// that capacity; every chunk answers, but joining their tables then costs more than in index
/// order, where the last chunk finds the others' tables held and grows by what it needs. The
/// same chunks in both orders, one after another.
#[test]
fn index_join_chunks_joined_are_refused_only_where_in_index_order() {
    let engine = sixteen_chunks();
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?k ?o WHERE { ?s <urn:k> ?k . ?s <urn:p> ?o }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let answers = |limit: usize, order: &[usize]| {
        let options = QueryOptions {
            index_joins: Some(true),
            ..options(Some(limit))
        };
        rows_in_order(&snapshot, &query, &options, order)
            .inspect(|rows| assert_eq!(rows.len(), PROBE_CHUNK + 1, "every match"))
            .is_some()
    };
    let last_first: Vec<usize> = std::iter::once(15).chain(0..15).collect();
    every_order_answers_where_index_order_does(&answers, &[last_first], (10_000, 64 << 20));
}

/// Spec: see the module; what a chunk's reads of the index hold is the chunk's, judged with
/// it. An index join of 8,192 keys ([`marked`]) in two chunks of 4,096, read with early
/// equality expansion, against `?s ?o ?o` (a statement whose predicate is its object): the
/// first chunk's first key has one statement, to a term with 8,192 aliases (`owl:sameAs`,
/// inferred), which its read expands, holding the class's merge while it reads, and which
/// none of the expansions match; each key of the second chunk has one statement that
/// matches. In index order the first chunk reads with nothing else held; with the second
/// chunk first, its table is held then, and the read is refused part way. Expected in both
/// orders: the second chunk's 4,096 rows, and no refusal left behind for the query.
#[test]
fn index_join_chunks_reading_with_equality_are_refused_only_where_in_index_order() {
    let keys = 2 * PROBE_CHUNK;
    let (engine, read) = marked(keys);
    let mut tx = engine.transaction();
    let rep = tx.intern(node("rep").as_ref().into());
    let same_as = tx.intern(node("sameAs").as_ref().into());
    for i in 0..8_192 {
        let alias = tx.intern(node(&format!("alias{i}")).as_ref().into());
        tx.insert_inferred(nrese_engine::EncodedTriple {
            subject: alias,
            predicate: same_as,
            object: rep,
        });
    }
    let first = node(&format!("s{}", read[0]));
    tx.insert(Quad::new(first, node("p"), node("rep"), GraphName::DefaultGraph).as_ref());
    for &i in &read[PROBE_CHUNK..] {
        let quad = Quad::new(
            node(&format!("s{i}")),
            node("t"),
            node("t"),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?o WHERE { ?s <urn:k> <urn:yes> . ?s ?o ?o }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let answers = |limit: usize, order: &[usize]| {
        let options = QueryOptions {
            index_joins: Some(true),
            equality_early_expansion: true,
            ..options(Some(limit))
        };
        rows_in_order(&snapshot, &query, &options, order)
            .inspect(|rows| assert_eq!(rows.len(), PROBE_CHUNK, "the second chunk's"))
            .is_some()
    };
    every_order_answers_where_index_order_does(&answers, &[vec![1, 0]], (10_000, 64 << 20));
}

/// Spec: see the module; a chunk whose read was refused is refused for that read, whatever it
/// meets after it. An index join of 8,192 keys ([`marked`]) in two chunks of 4,096, read with
/// early equality expansion, against `?s ?o ?o`, under a server's budget of `limit` bytes
/// (shared between queries), the parallel phase in index order: the first chunk's first key
/// has one statement, to a term with 65,536 aliases (`owl:sameAs`, inferred), whose expansion
/// (2 MiB) has room under none of these limits; each other key of that chunk has two
/// statements that match, 8,190 rows, past the join's row limit under some of them. Expected
/// under every limit: refused by the shared level for memory, not for its rows, and that
/// refusal recorded on the query's envelope.
#[test]
fn an_index_join_chunk_whose_read_was_refused_is_refused_for_it() {
    let keys = 2 * PROBE_CHUNK;
    let (engine, read) = marked(keys);
    let mut tx = engine.transaction();
    let rep = tx.intern(node("rep").as_ref().into());
    let same_as = tx.intern(node("sameAs").as_ref().into());
    for i in 0..65_536 {
        let alias = tx.intern(node(&format!("alias{i}")).as_ref().into());
        tx.insert_inferred(nrese_engine::EncodedTriple {
            subject: alias,
            predicate: same_as,
            object: rep,
        });
    }
    let first = node(&format!("s{}", read[0]));
    tx.insert(Quad::new(first, node("p"), node("rep"), GraphName::DefaultGraph).as_ref());
    for &i in &read[1..PROBE_CHUNK] {
        for t in ["ta", "tb"] {
            let quad = Quad::new(
                node(&format!("s{i}")),
                node(t),
                node(t),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?o WHERE { ?s <urn:k> <urn:yes> . ?s ?o ?o }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    let mut wrong = Vec::new();
    for limit in (160_000..=1_000_000).step_by(8_192) {
        let server = nrese_exec::SharedBudget::new(limit);
        let envelope = nrese_exec::Envelope::new(None, Some(server));
        let options = QueryOptions {
            index_joins: Some(true),
            equality_early_expansion: true,
            resources: crate::Resources {
                memory: envelope.clone(),
                ..crate::Resources::default()
            },
            ..options(None)
        };
        nrese_exec::parts::force_order(Some(vec![0, 1]));
        let answered =
            crate::evaluate_query(&snapshot, &query, &options).and_then(|results| match results {
                crate::QueryResults::Solutions(rows) => {
                    rows.into_iter().collect::<Result<Vec<_>, _>>()
                }
                _ => panic!("not solutions"),
            });
        nrese_exec::parts::force_order(None);
        match answered.map(|rows| rows.len()) {
            Err(QueryEvaluationError::MemoryLimit(refused))
                if refused.shared && refused.rows.is_none() && envelope.refused() => {}
            other => wrong.push(format!(
                "{limit}: {other:?}, recorded {}",
                envelope.refused()
            )),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: see the module; a key's first hard stop is its chunk's, whatever its read meets after
/// it. An index join of 8,192 keys ([`marked`]) in two chunks, read with early equality
/// expansion, against `?s ?o ?o`, under a query limit of 1 MiB within a server's budget shared
/// between queries, the parallel phase in index order. The second chunk's first key has two
/// statements: one that matches, read first, and one to a term with 65,536 aliases, whose
/// expansion (2 MiB) the query's own limit refuses. Once the first chunk has run, another query
/// takes all but `room` bytes of the server's budget, and gives them back once the second chunk
/// has run. Under the most room in which the query is still refused by the shared level, it is
/// refused for the key's match (8 bytes), and that refusal is recorded; the expansion after the
/// match, refused by the query's own limit, doesn't take its place.
#[test]
fn an_index_join_keeps_the_first_shared_refusal_in_a_key() {
    let keys = 2 * PROBE_CHUNK;
    let (engine, read) = marked(keys);
    let mut tx = engine.transaction();
    // The matching statement's term the least of four, interned before the class, so that its
    // statement is read first.
    let mut terms: Vec<(u64, &str)> = ["m0", "m1", "m2", "m3"]
        .into_iter()
        .map(|t| (tx.intern(node(t).as_ref().into()).raw(), t))
        .collect();
    terms.sort_unstable();
    let (least, matched) = terms[0];
    let expanded = terms[3].1;
    let rep = tx.intern(node("rep").as_ref().into());
    let same_as = tx.intern(node("sameAs").as_ref().into());
    for i in 0..65_536 {
        let alias = tx.intern(node(&format!("alias{i}")).as_ref().into());
        assert!(least < alias.raw(), "the matching statement sorts first");
        tx.insert_inferred(nrese_engine::EncodedTriple {
            subject: alias,
            predicate: same_as,
            object: rep,
        });
    }
    assert!(least < rep.raw(), "the matching statement sorts first");
    let key = node(&format!("s{}", read[PROBE_CHUNK]));
    let matching = Quad::new(
        key.clone(),
        node(matched),
        node(matched),
        GraphName::DefaultGraph,
    );
    tx.insert(matching.as_ref());
    tx.insert(Quad::new(key, node(expanded), node("rep"), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let snapshot = engine.snapshot();
    let text = "SELECT ?s ?o WHERE { ?s <urn:k> <urn:yes> . ?s ?o ?o }";
    let query = SparqlParser::new().parse_query(text).unwrap();
    // The query's verdict with `room` bytes of the server's budget left to it once the first
    // chunk has run, and whether its envelope recorded a refusal.
    let run = |room: usize| {
        let server = nrese_exec::SharedBudget::new(64 << 20);
        let envelope = nrese_exec::Envelope::new(Some(1 << 20), Some(Arc::clone(&server)));
        let other = nrese_exec::Envelope::new(None, Some(Arc::clone(&server)));
        let options = QueryOptions {
            index_joins: Some(true),
            equality_early_expansion: true,
            resources: crate::Resources {
                memory: envelope.clone(),
                ..crate::Resources::default()
            },
            ..options(None)
        };
        let (taker, left) = (other.clone(), Arc::clone(&server));
        nrese_exec::parts::force_order(Some(vec![0, 1]));
        nrese_exec::parts::after_forced_part(Some(Box::new(move |index| match index {
            0 => taker
                .charge(left.remaining().saturating_sub(room))
                .expect("room taken"),
            _ => taker.release(taker.used()),
        })));
        let answered =
            crate::evaluate_query(&snapshot, &query, &options).and_then(|results| match results {
                crate::QueryResults::Solutions(rows) => {
                    rows.into_iter().collect::<Result<Vec<_>, _>>()
                }
                _ => panic!("not solutions"),
            });
        nrese_exec::parts::after_forced_part(None);
        nrese_exec::parts::force_order(None);
        other.release(other.used());
        (answered.map(|rows| rows.len()), envelope.refused())
    };
    let shared = |room: usize| match run(room).0 {
        Err(QueryEvaluationError::MemoryLimit(refused)) => refused.shared,
        _ => false,
    };
    let (mut low, mut high) = (0, 4 << 20);
    assert!(shared(low), "no room: refused by the shared level");
    assert!(
        !shared(high),
        "4 MiB: refused by the query's own limit only"
    );
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if shared(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    match run(low) {
        (Err(QueryEvaluationError::MemoryLimit(refused)), true)
            if refused.shared && refused.requested == size_of::<u64>() => {}
        other => panic!(
            "with {low} bytes left, the most refused by the shared level: {other:?}; the key's \
             match (8 bytes) refused there by the shared level, and recorded, expected"
        ),
    }
}

/// Spec: see the module. A spatial filter's literals from the index ([`Context::seed_literals`]):
/// 16,384 points in two parallel chunks, each within the box of a triangle and outside it,
/// so that no chunk keeps any. A chunk's output is reserved for all its candidates (64 KiB),
/// and its workspace is held until it ends: the triangle's bound with the index's largest
/// shape (a multipoint outside the box) where the budget has room, else a point's with the
/// triangle. In order, one chunk's workspace is held at a time; in parallel, both. The limit
/// one worker needs is searched on one run a probe and judged on all the form's runs
/// ([`many_never_above_one_probed`]); eight workers on all of them in every trial.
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
    many_never_above_one_probed(&answers, (10_000, 256 << 20), 1);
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
