//! The result cache (`nrese_sparql::cache`): answers with the cache are the answers
//! without it, on random queries over random commits; parts are shared across queries,
//! renamed into each; transactions' pending states and older snapshots are never answered
//! from a newer one's parts; EXPLAIN shows the parts that came from the cache.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_engine::{EncodedTriple, Engine, EngineConfig, ReadModel};
use nrese_rdf::{GraphName, Quad};
use nrese_sparql::{
    QueryEvaluationError, QueryOptions, QueryResults, ResultCache, evaluate_query, runs_natively,
};
use nrese_sparql_syntax::SparqlParser;

use crate::native_differential_tests::{
    EX, Rng, computed_query, ex, has_extremes, limited, random_dataset, random_query,
    rows_up_to_equal_values, set_query,
};

fn parse(text: &str) -> nrese_sparql_syntax::Query {
    SparqlParser::new()
        .parse_query(text)
        .unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn with_cache(cache: &Arc<ResultCache>, model: ReadModel) -> QueryOptions {
    QueryOptions {
        read_model: model,
        result_cache: Some(Arc::clone(cache)),
        ..QueryOptions::default()
    }
}

fn rows_of(results: QueryResults<'_>, ordered: bool, text: &str) -> Vec<String> {
    rows_up_to_equal_values(results, ordered, has_extremes(text))
}

/// A commit of random changes: statements added (a third of the default graph's
/// inferred), statements removed.
fn random_commit(engine: &Engine, rng: &mut Rng) {
    let mut tx = engine.transaction();
    for quad in random_dataset(rng)
        .into_iter()
        .take(1 + rng.below(8) as usize)
    {
        if rng.below(3) == 0 {
            let triple = EncodedTriple::new(
                tx.intern(quad.subject.as_ref().into()),
                tx.intern(quad.predicate.as_ref().into()),
                tx.intern(quad.object.as_ref()),
            );
            tx.insert_inferred(triple);
        } else {
            tx.insert(quad.as_ref());
        }
    }
    let snapshot = engine.snapshot();
    let every = nrese_engine::QuadPattern {
        subject: None,
        predicate: None,
        object: None,
        graph: nrese_engine::GraphSelector::Any,
    };
    let present: Vec<Quad> = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &every)
        .filter_map(|quad| snapshot.decode_quad(quad))
        .collect();
    for _ in 0..rng.below(4) {
        if !present.is_empty() {
            let quad = &present[rng.below(present.len() as u64) as usize];
            tx.remove(quad.as_ref());
        }
    }
    tx.commit().unwrap();
}

/// A part whose cache key the query's memory has no room for is evaluated without the
/// cache: near the least memory that answers the query without a cache, it is answered the
/// same with one, and the request's memory isn't marked as having limited the answer.
#[test]
fn a_part_whose_key_has_no_room_is_answered_as_without_the_cache() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    tx.insert(Quad::new(ex("s"), ex("p"), ex("o"), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let long = "x".repeat(100_000);
    let text = format!(
        "SELECT ?s WHERE {{ ?s <{EX}p> ?o OPTIONAL {{ ?s <{EX}q> ?x }} \
         FILTER(STR(?o) != \"{long}\") }}"
    );
    let (query, snapshot) = (parse(&text), engine.snapshot());
    // The rows, and whether the request's memory was marked as limiting them.
    let answer = |cache: Option<Arc<ResultCache>>, limit| {
        let memory = nrese_exec::Envelope::new(Some(limit), None);
        let options = QueryOptions {
            result_cache: cache,
            resources: nrese_sparql::Resources {
                memory: memory.clone(),
                ..nrese_sparql::Resources::default()
            },
            ..QueryOptions::default()
        };
        let rows = match evaluate_query(&snapshot, &query, &options) {
            Ok(QueryResults::Solutions(rows)) => rows.collect::<Result<Vec<_>, _>>().ok(),
            _ => None,
        };
        (rows, memory.refused())
    };
    let mut limits = (1..=100).map(|i| i * 20_000);
    let least = limits.find(|&limit| answer(None, limit).0.is_some());
    // Room for the inner parts' small keys, not for the whole pattern's (its literal twice).
    let limit = least.expect("answered within 2 MB without a cache") + 50_000;
    let cache = Arc::new(ResultCache::new(64 << 20).admitting_all());
    let without = answer(None, limit);
    assert_eq!(answer(Some(cache), limit), without, "within {limit} bytes");
    let (rows, refused) = without;
    assert_eq!((rows.map(|rows| rows.len()), refused), (Some(1), false));
}

/// Spec: a query stopped in the middle of a filter leaves no short result behind: who asks the
/// same next gets every row; and its own error is the stop. Each row has a pattern of its own, so
/// the stop finds the operator between two of them.
#[test]
fn a_query_stopped_between_two_patterns_publishes_no_short_result() {
    const ROWS: usize = 4000;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..ROWS {
        let value = nrese_rdf::Literal::new_simple_literal(format!("v{i}"));
        let subject = ex(&format!("s{i}"));
        tx.insert(Quad::new(subject, ex("p"), value, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let query = parse(&format!(
        "SELECT ?s WHERE {{ ?s <{EX}p> ?v FILTER REGEX(?v, CONCAT(\"^\", ?v, \"$\")) }}"
    ));
    let snapshot = engine.snapshot();
    let cache = Arc::new(ResultCache::new(64 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::default());
    let ask = |options: &QueryOptions| answered(&snapshot, &query, options);
    let stopped = stopped_at_its_patterns(None, &options, ask);
    assert!(
        matches!(stopped, Err(QueryEvaluationError::Cancelled)),
        "{stopped:?}"
    );
    let again = answered(&snapshot, &query, &options);
    assert!(matches!(again, Ok(ROWS)), "{again:?}");

    // Nor is an error that a missing value led to: without the stop each row has a match, and
    // none needs what there is no room for.
    let query = parse(&format!(
        "SELECT ?x WHERE {{ ?s <{EX}p> ?v VALUES ?b {{ \"{}\" }}
         BIND(COALESCE(REGEX(?v, CONCAT(\"^\", ?v, \"$\")), CONCAT({}?b)) AS ?x) }}",
        "b".repeat(64 << 10),
        "?b, ".repeat(1500)
    ));
    let ask = |options: &QueryOptions| answered(&snapshot, &query, options);
    let stopped = stopped_at_its_patterns(Some(128 << 20), &options, ask);
    assert!(
        matches!(stopped, Err(QueryEvaluationError::Cancelled)),
        "{stopped:?}"
    );
}

/// Spec: a query stopped in an aggregate ends as stopped, answered or explained, not with the error
/// that the missing value led to: what stands in for it has no room.
#[test]
fn a_query_stopped_in_an_aggregate_ends_as_stopped() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..4000 {
        let value = nrese_rdf::Literal::new_simple_literal(format!("v{i}"));
        let subject = ex(&format!("s{i}"));
        tx.insert(Quad::new(subject, ex("p"), value, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let query = parse(&format!(
        "SELECT (COUNT(COALESCE(REGEX(?v, CONCAT(\"^\", ?v, \"$\")), CONCAT({}?b))) AS ?n)
         WHERE {{ ?s <{EX}p> ?v VALUES ?b {{ \"{}\" }} }}",
        "?b, ".repeat(2048),
        "b".repeat(64 << 10)
    ));
    let snapshot = engine.snapshot();
    for explained in [false, true] {
        let limit = Some(128 << 20);
        let ended =
            stopped_at_its_patterns(limit, &QueryOptions::default(), |options| match explained {
                true => nrese_sparql::explain_query(&snapshot, &query, options).map(drop),
                false => answered(&snapshot, &query, options).map(drop),
            });
        assert!(
            matches!(ended, Err(QueryEvaluationError::Cancelled)),
            "explained {explained}: {ended:?}"
        );
    }
}

/// How many rows `query` gives.
fn answered(
    snapshot: &nrese_engine::Snapshot,
    query: &nrese_sparql_syntax::Query,
    options: &QueryOptions,
) -> Result<usize, QueryEvaluationError> {
    match evaluate_query(snapshot, query, options)? {
        QueryResults::Solutions(rows) => rows.collect::<Result<Vec<_>, _>>().map(|r| r.len()),
        _ => panic!("a SELECT"),
    }
}

/// What `ask` gives within `limit` bytes, stopped once its query holds more than its rows take: it
/// builds patterns then.
fn stopped_at_its_patterns<T>(
    limit: Option<usize>,
    options: &QueryOptions,
    ask: impl FnOnce(&QueryOptions) -> T,
) -> T {
    let token = nrese_sparql::CancellationToken::new();
    let memory = nrese_exec::Envelope::new(limit, None);
    let ended = AtomicBool::new(false);
    let options = QueryOptions {
        resources: nrese_sparql::Resources {
            memory: memory.clone(),
            cancellation: Some(token.clone()),
            ..nrese_sparql::Resources::default()
        },
        ..options.clone()
    };
    std::thread::scope(|threads| {
        threads.spawn(|| {
            while memory.peak() < 2 << 20 && !ended.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            token.cancel();
        });
        let answer = ask(&options);
        ended.store(true, Ordering::Relaxed);
        answer
    })
}

#[test]
fn seeded_answers_with_the_cache_equal_answers_without_it_over_random_commits() {
    let mut rng = Rng::seeded(20_261_006);
    let (mut checked, mut with_solutions) = (0, 0);
    let mut hits = 0;
    for dataset_case in 0..20 {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        // A small budget, so that parts are evicted as well as hit.
        let cache = Arc::new(ResultCache::new(256 << 10).admitting_all());
        // A pool of queries, drawn from with repeats: the same queries, and queries
        // sharing groups (the generators reuse their shapes), meet the cache again.
        let pool: Vec<(String, bool)> = (0..24)
            .map(|i| match i % 3 {
                0 => random_query(&mut rng),
                1 => computed_query(&mut rng),
                _ => set_query(&mut rng),
            })
            .filter(|(text, order_dependent)| {
                // A set query whose answer depends on its rows' order (GROUP_CONCAT,
                // SAMPLE) may differ between evaluations, cached or not.
                !(*order_dependent && (text.contains("GROUP_CONCAT") || text.contains("SAMPLE")))
            })
            .collect();
        for round in 0..6 {
            if round > 0 {
                random_commit(&engine, &mut rng);
            }
            let snapshot = engine.snapshot();
            for query_case in 0..30 {
                let (text, ordered) = &pool[rng.below(pool.len() as u64) as usize];
                let query = parse(text);
                if !runs_natively(&query) {
                    continue;
                }
                let model = *rng.pick(&[
                    ReadModel::Materialised,
                    ReadModel::Asserted,
                    ReadModel::Inferred,
                ]);
                let without = QueryOptions {
                    read_model: model,
                    ..QueryOptions::default()
                };
                let before = cache.stats().hits;
                let cached = rows_of(
                    evaluate_query(&snapshot, &query, &with_cache(&cache, model)).unwrap(),
                    *ordered,
                    text,
                );
                hits += cache.stats().hits - before;
                let context = format!(
                    "dataset {dataset_case}, round {round}, query {query_case}, {model:?}: {text}"
                );
                if let Some(limit) = limited(text) {
                    // Any `limit` solutions will do: as many, each a solution.
                    let unlimited = parse(&text[..text.rfind(" LIMIT ").unwrap()]);
                    let mut all = rows_of(
                        evaluate_query(&snapshot, &unlimited, &without).unwrap(),
                        false,
                        text,
                    );
                    assert_eq!(cached.len(), all.len().min(limit), "{context}");
                    for row in &cached {
                        let at = all.iter().position(|r| r == row);
                        assert!(at.is_some(), "{row} is no solution: {context}");
                        all.remove(at.unwrap());
                    }
                } else {
                    let plain = rows_of(
                        evaluate_query(&snapshot, &query, &without).unwrap(),
                        *ordered,
                        text,
                    );
                    assert_eq!(cached, plain, "{context}");
                    with_solutions += usize::from(!plain.is_empty());
                }
                checked += 1;
            }
        }
        let stats = cache.stats();
        assert!(stats.bytes <= stats.capacity, "{stats:?}");
    }
    assert!(checked > 2_000, "{checked} queries checked");
    assert!(
        with_solutions * 4 > checked,
        "{with_solutions} of {checked}"
    );
    // Not vacuous: many queries meet parts computed before (775 hits over 3,600 queries
    // on 6 October; single patterns are scans, not parts).
    assert!(
        hits * 6 > checked as u64,
        "{hits} hits over {checked} queries"
    );
}

fn store_of(quads: &[(&str, &str, &str)]) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o) in quads {
        tx.insert(Quad::new(ex(s), ex(p), ex(o), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    engine
}

fn select(
    snapshot: &impl nrese_sparql::ReadView,
    text: &str,
    options: &QueryOptions,
) -> Vec<String> {
    rows_of(
        evaluate_query(snapshot, &parse(text), options).unwrap(),
        false,
        text,
    )
}

#[test]
fn computed_values_of_a_cached_part_are_this_querys_own() {
    let engine = store_of(&[("a", "p", "b"), ("c", "p", "d")]);
    let snapshot = engine.snapshot();
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::Materialised);
    // The BIND's values are terms the store doesn't know: ids of the query's own.
    let part = format!("{{ ?s <{EX}p> ?o BIND(CONCAT(STR(?o), \"!\") AS ?v) }}");
    let first = format!("SELECT ?s ?v WHERE {part}");
    // Another query computes values of its own first, so its ids differ.
    let second = format!(
        "SELECT ?s ?v ?w WHERE {{ BIND(\"other\" AS ?w) {{ SELECT ?s ?v WHERE {part} }} }}"
    );
    let expected = select(&snapshot, &second, &QueryOptions::default());
    select(&snapshot, &first, &options);
    let hits = cache.stats().hits;
    assert_eq!(select(&snapshot, &second, &options), expected);
    assert!(cache.stats().hits > hits);
    assert!(
        expected.iter().any(|row| row.contains("b!")),
        "{expected:?}"
    );
}

#[test]
fn a_commit_or_a_pending_change_is_never_answered_from_older_parts() {
    let engine = store_of(&[("a", "p", "b")]);
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::Materialised);
    let text = format!("SELECT ?s ?o WHERE {{ ?s <{EX}p> ?o }}");
    let old = engine.snapshot();
    assert_eq!(select(&old, &text, &options).len(), 1);
    // A transaction's pending state keeps its base's revision: it must not be taken for it.
    let mut tx = engine.transaction();
    tx.insert(Quad::new(ex("c"), ex("p"), ex("d"), GraphName::DefaultGraph).as_ref());
    assert_eq!(select(&tx, &text, &options).len(), 2);
    tx.commit().unwrap();
    let new = engine.snapshot();
    assert_eq!(select(&new, &text, &options).len(), 2);
    // The older snapshot, still held, keeps its own answer.
    assert_eq!(select(&old, &text, &options).len(), 1);
    // And the newer one is answered from the cache now.
    let hits = cache.stats().hits;
    assert_eq!(select(&new, &text, &options).len(), 2);
    assert!(cache.stats().hits > hits);
}

#[test]
fn volatile_parts_are_computed_every_time() {
    let engine = store_of(&[("a", "p", "b"), ("b", "q", "c")]);
    let snapshot = engine.snapshot();
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::Materialised);
    let text = format!("SELECT ?s ?r WHERE {{ ?s <{EX}p> ?o . ?o <{EX}q> ?x BIND(RAND() AS ?r) }}");
    let first = select(&snapshot, &text, &options);
    let second = select(&snapshot, &text, &options);
    assert_ne!(first, second, "RAND() gives a new value per query");
    // The join below the BIND is cached and hit; the BIND is not.
    assert!(cache.stats().hits >= 1, "{:?}", cache.stats());
}

/// The arms of a UNION that make a labelled blank node are computed every time: each arm's node is
/// another, and so is each run's. A cached arm would give one again.
#[test]
fn a_union_of_labelled_blank_nodes_is_computed_every_time() {
    let engine = store_of(&[("a", "p", "b"), ("b", "q", "c")]);
    let snapshot = engine.snapshot();
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::Materialised);
    let arm = format!("{{ ?s <{EX}p> ?o . ?o <{EX}q> ?x BIND(BNODE(\"k\") AS ?b) }}");
    let text = format!("SELECT ?b WHERE {{ {arm} UNION {arm} }}");
    let mut nodes: Vec<_> = (0..3)
        .flat_map(|_| select(&snapshot, &text, &options))
        .collect();
    assert_eq!(nodes.len(), 6, "a row an arm, three times");
    nodes.sort();
    nodes.dedup();
    assert_eq!(nodes.len(), 6, "{nodes:?}");
    // The arms' joins came from the cache.
    assert!(cache.stats().hits >= 1, "{:?}", cache.stats());
}

/// `query`'s answer on `view` written as TSV, as the store writes it.
fn tsv(
    view: &impl nrese_sparql::ReadView,
    query: &nrese_sparql_syntax::Query,
    options: &QueryOptions,
) -> Vec<u8> {
    let mut out = Vec::new();
    nrese_sparql::write_results(
        view,
        query,
        options,
        nrese_sparql::ResultsFormat::Tsv,
        None,
        &mut out,
    )
    .expect("written directly")
    .unwrap();
    out
}

const TSV: &str = "text/tab-separated-values";

/// A renamed SELECT is answered with its own names: the serialised answer's header holds
/// them, so its key does too (SPR-02: the second query was served the first's header).
#[test]
fn a_renamed_select_is_answered_with_its_own_names() {
    use nrese_sparql::{CachedOutput, cached_output};
    let engine = store_of(&[("a", "p", "b")]);
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::Materialised);
    let snapshot = engine.snapshot();
    let json = "application/sparql-results+json";
    let first = parse(&format!("SELECT ?s ?o WHERE {{ ?s <{EX}p> ?o }}"));
    for format in [TSV, json] {
        let CachedOutput::Miss(slot) = cached_output(&snapshot, &first, &options, format, b"")
        else {
            panic!("nothing cached yet")
        };
        slot.offer(
            b"?s\t?o\n".to_vec(),
            None,
            std::time::Duration::from_millis(5),
        );
    }
    let renamed = parse(&format!("SELECT ?x ?y WHERE {{ ?x <{EX}p> ?y }}"));
    for format in [TSV, json] {
        assert!(
            matches!(
                cached_output(&snapshot, &renamed, &options, format, b""),
                CachedOutput::Miss(_)
            ),
            "{format}: the renamed query's own answer"
        );
    }
    // The same names: the answer kept.
    let again = parse(&format!("SELECT ?s ?o WHERE {{ ?s <{EX}p> ?o }}"));
    assert!(matches!(
        cached_output(&snapshot, &again, &options, TSV, b""),
        CachedOutput::Hit(..)
    ));
}

#[test]
fn serialised_answers_are_kept_per_format_form_and_snapshot() {
    use nrese_sparql::{CachedOutput, cached_output};
    let engine = store_of(&[("a", "p", "b"), ("b", "q", "c")]);
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let options = with_cache(&cache, ReadModel::Materialised);
    let select = parse(&format!("SELECT ?s ?o WHERE {{ ?s <{EX}p> ?o }}"));
    let snapshot = engine.snapshot();
    let CachedOutput::Miss(slot) = cached_output(&snapshot, &select, &options, TSV, b"") else {
        panic!("nothing cached yet")
    };
    let written = tsv(&snapshot, &select, &options);
    slot.offer(written.clone(), None, std::time::Duration::from_millis(5));
    let CachedOutput::Hit(bytes, _) = cached_output(&snapshot, &select, &options, TSV, b"") else {
        panic!("the bytes just offered")
    };
    assert_eq!(&*bytes, written.as_slice());
    // Another format, another form or template over the same pattern: not these bytes.
    let json = "application/sparql-results+json";
    assert!(matches!(
        cached_output(&snapshot, &select, &options, json, b""),
        CachedOutput::Miss(_)
    ));
    for other in [
        format!("ASK {{ ?s <{EX}p> ?o }}"),
        format!("CONSTRUCT {{ ?s <{EX}r> ?o }} WHERE {{ ?s <{EX}p> ?o }}"),
        format!("CONSTRUCT {{ ?o <{EX}r> ?s }} WHERE {{ ?s <{EX}p> ?o }}"),
    ] {
        let other = parse(&other);
        let CachedOutput::Miss(slot) = cached_output(&snapshot, &other, &options, TSV, b"") else {
            panic!("another query")
        };
        slot.offer(b"other".to_vec(), None, std::time::Duration::from_millis(5));
    }
    let CachedOutput::Hit(bytes, _) = cached_output(&snapshot, &select, &options, TSV, b"") else {
        panic!("still cached")
    };
    assert_eq!(&*bytes, written.as_slice());
    // Another caller context (the store's reasoning mode, the status it reports), or the
    // QL rewriting on: not these bytes.
    assert!(matches!(
        cached_output(&snapshot, &select, &options, TSV, b"owl2-dl"),
        CachedOutput::Miss(_)
    ));
    // Two statuses that differ in one reason's text alone never share an answer.
    let context = |text: &str| {
        let mut status = nrese_sparql::Completeness::under(nrese_sparql::Regime::Owl2Ql);
        status.incomplete("ql", text.to_owned());
        let mut out = Vec::new();
        status.write_cache_context(&mut out);
        out
    };
    let (one, other) = (context("reads <a>"), context("reads <b>"));
    let CachedOutput::Miss(slot) = cached_output(&snapshot, &select, &options, TSV, &one) else {
        panic!("nothing cached under this status yet")
    };
    slot.offer(b"one".to_vec(), None, std::time::Duration::from_millis(5));
    assert!(matches!(
        cached_output(&snapshot, &select, &options, TSV, &one),
        CachedOutput::Hit(..)
    ));
    assert!(matches!(
        cached_output(&snapshot, &select, &options, TSV, &other),
        CachedOutput::Miss(_)
    ));
    let rewriting = QueryOptions {
        ql: Some(Arc::new(nrese_sparql::ql::QlRewriting::new(
            nrese_sparql::ql::Closure::default(),
        ))),
        ..options.clone()
    };
    assert!(matches!(
        cached_output(&snapshot, &select, &rewriting, TSV, b""),
        CachedOutput::Miss(_)
    ));
    // Never answered from bytes: a volatile query, a pin, a transaction's pending state.
    let volatile = parse(&format!(
        "SELECT ?s ?r WHERE {{ ?s <{EX}p> ?o BIND(RAND() AS ?r) }}"
    ));
    assert!(matches!(
        cached_output(&snapshot, &volatile, &options, TSV, b""),
        CachedOutput::Off
    ));
    let pinning = QueryOptions {
        pin: Some(nrese_sparql::PinRequest {
            name: "p".into(),
            query: String::new(),
        }),
        ..options.clone()
    };
    assert!(matches!(
        cached_output(&snapshot, &select, &pinning, TSV, b""),
        CachedOutput::Off
    ));
    let mut tx = engine.transaction();
    tx.insert(Quad::new(ex("c"), ex("p"), ex("d"), GraphName::DefaultGraph).as_ref());
    assert!(matches!(
        cached_output(&tx, &select, &options, TSV, b""),
        CachedOutput::Off
    ));
    tx.commit().unwrap();
    // A commit: the older bytes don't answer the newer snapshot.
    assert!(matches!(
        cached_output(&engine.snapshot(), &select, &options, TSV, b""),
        CachedOutput::Miss(_)
    ));
}

#[test]
fn seeded_serialised_answers_equal_fresh_ones_over_random_commits() {
    use nrese_sparql::{CachedOutput, cached_output};
    let mut rng = Rng::seeded(20_261_007);
    let (mut checked, mut from_bytes) = (0, 0);
    for _ in 0..12 {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in random_dataset(&mut rng) {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let cache = Arc::new(ResultCache::new(256 << 10).admitting_all());
        let pool: Vec<(String, bool)> = (0..16)
            .map(|i| match i % 2 {
                0 => random_query(&mut rng),
                _ => computed_query(&mut rng),
            })
            .filter(|(text, _)| limited(text).is_none())
            .collect();
        for round in 0..5 {
            if round > 0 {
                random_commit(&engine, &mut rng);
            }
            let snapshot = engine.snapshot();
            for _ in 0..20 {
                let (text, ordered) = &pool[rng.below(pool.len() as u64) as usize];
                let query = parse(text);
                if !runs_natively(&query) {
                    continue;
                }
                let model = *rng.pick(&[ReadModel::Materialised, ReadModel::Asserted]);
                let options = with_cache(&cache, model);
                let fresh = tsv(
                    &snapshot,
                    &query,
                    &QueryOptions {
                        read_model: model,
                        ..QueryOptions::default()
                    },
                );
                let answer = match cached_output(&snapshot, &query, &options, TSV, b"") {
                    CachedOutput::Hit(bytes, _) => {
                        from_bytes += 1;
                        bytes.to_vec()
                    }
                    CachedOutput::Miss(slot) => {
                        let written = tsv(&snapshot, &query, &options);
                        slot.offer(written.clone(), None, std::time::Duration::from_millis(1));
                        written
                    }
                    CachedOutput::Off => continue,
                };
                // Rows in any order unless ordered; equal values may be written alike.
                let lines = |bytes: &[u8]| {
                    let text = String::from_utf8(bytes.to_vec()).unwrap();
                    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
                    if !ordered {
                        lines[1..].sort();
                    }
                    lines
                };
                assert_eq!(
                    lines(&answer),
                    lines(&fresh),
                    "round {round}, {model:?}: {text}"
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 800, "{checked}");
    // 278 of 1,200 on 7 October: the pool's repeats on an unchanged snapshot and model.
    assert!(
        from_bytes * 6 > checked,
        "{from_bytes} of {checked} from bytes"
    );
}

/// A default graph merged from two listed graphs, and one merged from every graph but the
/// same two, have different answers: the cache keeps them apart.
#[test]
fn listed_and_left_out_graphs_are_different_datasets() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, graph) in [("a1", "g1"), ("a2", "g2"), ("a3", "g3")] {
        tx.insert(Quad::new(ex(s), ex("p"), ex("o"), GraphName::NamedNode(ex(graph))).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let cache = Arc::new(ResultCache::new(1 << 20).admitting_all());
    let text = format!("SELECT ?s WHERE {{ ?s <{EX}p> ?o }}");
    let two = vec![
        GraphName::NamedNode(ex("g1")),
        GraphName::NamedNode(ex("g2")),
    ];
    let mut listed = nrese_sparql::QueryDatasetSpecification::new();
    listed.set_default_graph(two.clone());
    let mut left_out = nrese_sparql::QueryDatasetSpecification::new();
    left_out.set_default_graph_excluding(two);
    let with = |dataset: &nrese_sparql::QueryDatasetSpecification, cached: bool| QueryOptions {
        dataset: Some(dataset.clone()),
        ..match cached {
            true => with_cache(&cache, ReadModel::Materialised),
            false => QueryOptions::default(),
        }
    };
    assert_eq!(select(&snapshot, &text, &with(&listed, true)).len(), 2);
    let fresh = select(&snapshot, &text, &with(&left_out, false));
    assert_eq!(fresh.len(), 1, "{fresh:?}");
    assert_eq!(select(&snapshot, &text, &with(&left_out, true)), fresh);
}
