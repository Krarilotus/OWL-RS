//! The result cache as the store runs it: repeated queries are answered from their parts
//! until the next commit, every user gets the answer of their own access, concurrent
//! requests compute a query once, pinned results stay, and a zero budget turns it off.

use crate::support::Writes;
use std::sync::Arc;

use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{CancellationToken, ReadScope, SparqlQueryRequest, StoreConfig, StoreService};

const EX: &str = "http://example.com/";

/// A store of `n` people, each knowing another and living in one of ten cities: enough
/// rows that a query over them takes longer to compute than its result takes to copy, so
/// the cache admits it.
fn store(cache_bytes: usize, n: usize) -> StoreService {
    let store = StoreService::new(StoreConfig {
        query_cache_bytes: cache_bytes,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let mut data = String::new();
    for i in 0..n {
        data.push_str(&format!(
            "<{EX}p{i}> <{EX}knows> <{EX}p{}> . <{EX}p{i}> <{EX}livesIn> <{EX}c{}> .\n",
            (i * 7 + 1) % n,
            i % 10
        ));
    }
    store
        .execute_update_str(&format!("INSERT DATA {{ {data} }}"))
        .unwrap();
    store
}

/// People per city among those who know someone.
fn per_city() -> String {
    format!(
        "SELECT ?c (COUNT(*) AS ?n) WHERE {{ ?p <{EX}knows> ?q . ?q <{EX}livesIn> ?c }} GROUP BY ?c ORDER BY ?c"
    )
}

fn answer_as(store: &StoreService, scope: ReadScope, query: &str) -> String {
    let result = store
        .execute_query(&SparqlQueryRequest::new(query, scope))
        .unwrap();
    String::from_utf8(result.payload).unwrap()
}

fn answer(store: &StoreService, query: &str) -> String {
    answer_as(store, ReadScope::All, query)
}

#[test]
fn repeated_queries_hit_until_the_next_commit() {
    let store = store(1 << 20, 4_000);
    let first = answer(&store, &per_city());
    let stats = store.query_cache_stats();
    assert!(stats.stored >= 1 && stats.hits == 0, "{stats:?}");
    assert_eq!(answer(&store, &per_city()), first);
    // The whole query is a part: one hit answers it.
    assert_eq!(store.query_cache_stats().hits, 1);
    // Another query sharing the group: answered from it.
    let top = format!("SELECT ?c WHERE {{ {{ {} }} FILTER(?n > 0) }}", per_city());
    answer(&store, &top);
    assert_eq!(store.query_cache_stats().hits, 2);

    store
        .execute_update_str(&format!("INSERT DATA {{ <{EX}x> <{EX}knows> <{EX}p0> }}"))
        .unwrap();
    let after = answer(&store, &per_city());
    assert_ne!(after, first, "a commit starts a new revision");
    let stats = store.query_cache_stats();
    assert_eq!(stats.hits, 2, "nothing of the older revision is hit");
    assert!(stats.bytes <= stats.capacity);
}

#[test]
fn volatile_queries_and_a_zero_budget_are_not_cached() {
    let store = store(1 << 20, 100);
    // Decided on the parsed query: a space before the bracket or lower case doesn't hide
    // the call (the review of 3 October 2026, C2).
    for query in [
        "SELECT (RAND () AS ?r) WHERE {}",
        "SELECT ?v WHERE { BIND(struuid  () AS ?v) }",
    ] {
        assert_ne!(answer(&store, query), answer(&store, query), "{query}");
    }
    assert_eq!(store.query_cache_stats().hits, 0);

    let off = self::store(0, 4_000);
    answer(&off, &per_city());
    answer(&off, &per_city());
    let stats = off.query_cache_stats();
    assert_eq!((stats.hits, stats.entries, stats.capacity), (0, 0, 0));
}

#[test]
fn every_user_gets_the_answer_of_their_own_access() {
    let store = store(1 << 20, 10);
    store
        .execute_update_str(&format!(
            "INSERT DATA {{ GRAPH <{EX}g1> {{ <{EX}a> <{EX}p> 1 }} GRAPH <{EX}g2> {{ <{EX}b> <{EX}p> 2 }} }}"
        ))
        .unwrap();
    let reader = |graph: &str| {
        ReadScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                graphs: vec![format!("{EX}{graph}")],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        }))
    };
    let query = format!("SELECT ?s WHERE {{ GRAPH ?g {{ ?s <{EX}p> ?o }} }}");
    for _ in 0..2 {
        let one = answer_as(&store, reader("g1"), &query);
        let two = answer_as(&store, reader("g2"), &query);
        let all = answer(&store, &query);
        assert!(one.contains("/a") && !one.contains("/b"), "{one}");
        assert!(two.contains("/b") && !two.contains("/a"), "{two}");
        assert!(all.contains("/a") && all.contains("/b"), "{all}");
    }
}

#[test]
fn concurrent_requests_compute_a_query_once() {
    // How many parts one run computes.
    let alone = store(1 << 20, 4_000);
    answer(&alone, &per_city());
    let parts = alone.query_cache_stats().misses;

    let store = store(1 << 20, 4_000);
    let threads = 8;
    let start = std::sync::Barrier::new(threads);
    let answers: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    answer(&store, &per_city())
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(answers.iter().all(|a| *a == answers[0]));
    let stats = store.query_cache_stats();
    // Computed once; the other seven waited for it or found it cached.
    assert_eq!(stats.misses, parts, "{stats:?}");
    assert_eq!(stats.hits + stats.shared, threads as u64 - 1, "{stats:?}");
}

#[test]
fn pinned_results_stay_and_are_pinned_again_after_a_commit() {
    // A budget of about four results of the per-city query's size.
    let store = store(64 << 10, 4_000);
    let token = CancellationToken::new();
    let pinned = store
        .pin_query("per-city", &SparqlQueryRequest::all(per_city()), &token)
        .unwrap();
    assert_eq!((pinned.name.as_str(), pinned.rows), ("per-city", 10));
    let revision = pinned.revision.expect("held");
    // Other results come and go; the pinned one stays.
    for i in 0..40 {
        answer(
            &store,
            &format!(
                "SELECT ?q (COUNT(*) AS ?n) WHERE {{ ?p <{EX}knows> ?q . ?p <{EX}livesIn> <{EX}c{}> }} GROUP BY ?q",
                i % 10
            ),
        );
    }
    let stats = store.query_cache_stats();
    assert!(
        stats.pinned_bytes > 0 && stats.bytes <= stats.capacity,
        "{stats:?}"
    );
    let hits = stats.hits;
    answer(&store, &per_city());
    assert_eq!(store.query_cache_stats().hits, hits + 1);
    // A commit: not held until the query runs again, then pinned at the new revision.
    store
        .execute_update_str(&format!("INSERT DATA {{ <{EX}x> <{EX}knows> <{EX}p0> }}"))
        .unwrap();
    assert_eq!(store.pinned_queries()[0].revision, None);
    answer(&store, &per_city());
    let again = store.pinned_queries()[0].revision.expect("pinned again");
    assert!(again > revision);
    // Queries that can't be cached can't be pinned.
    let volatile = store.pin_query(
        "rand",
        &SparqlQueryRequest::all("SELECT (RAND() AS ?r) WHERE {}"),
        &token,
    );
    assert!(volatile.is_err());
    assert!(store.unpin_query("per-city"));
    assert!(!store.unpin_query("per-city"));
    assert_eq!(store.query_cache_stats().pinned_bytes, 0);
}

/// A pin is weighed as the copy the cache keeps, whatever room the evaluation's buffers
/// kept: a result of one row fits a cache of 16 KiB.
///
/// - Input: a 16 KiB cache; one subject with 4,000 objects; `SELECT DISTINCT ?s` over them
///   pinned (DISTINCT keeps the room of 4,000 ids, 32,000 bytes, behind its one row).
/// - Expected: the pin is made with one row, held, and the query is then answered from it:
///   one hit, the subject once.
#[test]
fn a_pin_of_few_rows_from_large_buffers_is_made() {
    let store = store(16 << 10, 0);
    let objects: String = (0..4_000)
        .map(|i| format!("<urn:s> <urn:p> <urn:o{i}> .\n"))
        .collect();
    store
        .execute_update_str(&format!("INSERT DATA {{ {objects} }}"))
        .unwrap();
    let query = "SELECT DISTINCT ?s WHERE { ?s <urn:p> ?o }";
    let pinned = store
        .pin_query(
            "one-subject",
            &SparqlQueryRequest::all(query),
            &CancellationToken::new(),
        )
        .expect("the pin is made");
    assert_eq!(pinned.rows, 1);
    assert!(pinned.revision.is_some(), "held");
    let hits = store.query_cache_stats().hits;
    let rows = answer(&store, query);
    assert_eq!(
        store.query_cache_stats().hits,
        hits + 1,
        "answered from the pin"
    );
    assert_eq!(rows.matches("urn:s").count(), 1, "{rows}");
}

/// A pinned query run again after a commit, without a pin request, refreshes its pin with
/// the result the cache keeps, whatever room the evaluation's buffers kept.
///
/// - Input: the pin of `a_pin_of_few_rows_from_large_buffers_is_made`; an unrelated triple
///   committed; the query run with no pin request.
/// - Expected: the answer is the subject once; the pin stays, held at the new revision
///   with its one row.
#[test]
fn a_pin_of_few_rows_is_refreshed_after_a_commit() {
    let store = store(16 << 10, 0);
    let objects: String = (0..4_000)
        .map(|i| format!("<urn:s> <urn:p> <urn:o{i}> .\n"))
        .collect();
    store
        .execute_update_str(&format!("INSERT DATA {{ {objects} }}"))
        .unwrap();
    let query = "SELECT DISTINCT ?s WHERE { ?s <urn:p> ?o }";
    let pinned = store
        .pin_query(
            "one-subject",
            &SparqlQueryRequest::all(query),
            &CancellationToken::new(),
        )
        .expect("the pin is made");
    store
        .execute_update_str("INSERT DATA { <urn:x> <urn:q> <urn:y> }")
        .unwrap();
    let result = store
        .execute_query(&SparqlQueryRequest::all(query))
        .expect("the query is answered");
    let rows = String::from_utf8(result.payload).unwrap();
    assert_eq!(rows.matches("urn:s").count(), 1, "{rows}");
    let pins = store.pinned_queries();
    assert_eq!(pins.len(), 1, "the pin stays");
    assert!(
        pins[0].revision > pinned.revision,
        "held at the new revision"
    );
    assert_eq!(pins[0].rows, 1);
}

#[test]
fn configured_queries_are_pinned_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("everything.rq");
    std::fs::write(&path, "SELECT * WHERE { ?s ?p ?o }").unwrap();
    let store = StoreService::new(StoreConfig {
        pinned_queries: vec![path],
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let pins = store.pinned_queries();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0].name, "everything");
    // A file that isn't there is a startup error.
    let missing = StoreService::new(StoreConfig {
        pinned_queries: vec![dir.path().join("missing.rq")],
        ..StoreConfig::in_memory()
    });
    assert!(missing.is_err());
}

/// A repeated query is answered from the bytes written the first time, per format: no
/// part evaluated, nothing serialised again (repeats as fast as the whole-query cache
/// this cache replaced, docs/design/performance.md §0).
#[test]
fn repeats_are_answered_from_their_written_bytes() {
    let store = store(1 << 20, 4_000);
    let first = answer(&store, &per_city());
    let stats = store.query_cache_stats();
    assert_eq!(stats.answers, 1, "{stats:?}");
    assert_eq!(answer(&store, &per_city()), first);
    let again = store.query_cache_stats();
    assert_eq!(
        (again.hits, again.misses, again.answers),
        (stats.hits + 1, stats.misses, 1),
        "{again:?}"
    );
    // Another format: written from the id columns, then kept as well.
    let xml = |store: &StoreService| {
        let request = SparqlQueryRequest {
            solutions_format: nrese_store::SolutionsResultFormat::Xml,
            ..SparqlQueryRequest::all(per_city())
        };
        String::from_utf8(store.execute_query(&request).unwrap().payload).unwrap()
    };
    let written = xml(&store);
    assert!(written.starts_with("<?xml"), "{written}");
    assert_eq!(store.query_cache_stats().answers, 2);
    assert_eq!(xml(&store), written);
    // A commit: written anew.
    store
        .execute_update_str(&format!("INSERT DATA {{ <{EX}x> <{EX}knows> <{EX}p0> }}"))
        .unwrap();
    assert_ne!(answer(&store, &per_city()), first);
}

/// A session's reads over its pending operations (package 3.6,
/// its real caller): unpublished state is never admitted into the
/// store's cache, however often the session reads its kept view (what it keeps, its own
/// version keeps).
///
/// - Input: the per-city query answered and cached; a session adding a person who knows `p0`;
///   the query three times on the session's pending operations.
/// - Expected: every pending read is the answer the store gives once the same update is
///   committed, and the store's cache is as the published query left it (no entry, claim,
///   miss or hit) until then.
#[test]
fn a_sessions_reads_over_its_pending_operations_keep_nothing() {
    use nrese_store::{SparqlUpdateRequest, StatementOp};
    let store = store(1 << 20, 4_000);
    answer(&store, &per_city());
    let before = (store.query_cache_stats(), store.pinned_queries());
    let update = format!("INSERT DATA {{ <{EX}new> <{EX}knows> <{EX}p0> }}");
    let session = store.sessions().begin(None).unwrap();
    let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(
        update.clone(),
    ))];
    assert!(store.sessions().add(&session, None, ops.clone()).unwrap());
    let pending = nrese_store::StatementsRequest {
        ops: ops.into(),
        session: Some(session),
    };
    let prepared = store
        .prepare_query(&SparqlQueryRequest::all(per_city()))
        .unwrap();
    let mut answers = Vec::new();
    for _ in 0..3 {
        let mut out = Vec::new();
        store
            .run_query_pending(&pending, &prepared, &CancellationToken::new(), &mut out)
            .unwrap();
        answers.push(String::from_utf8(out).unwrap());
    }
    assert_eq!(
        (store.query_cache_stats(), store.pinned_queries()),
        before,
        "the pending reads admitted nothing"
    );
    store.execute_update_str(&update).unwrap();
    let committed = answer(&store, &per_city());
    for pending in &answers {
        assert_eq!(pending, &committed);
    }
}
