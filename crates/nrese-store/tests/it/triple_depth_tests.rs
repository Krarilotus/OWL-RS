//! Triple-term nesting is bounded ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`], `B` here): no write
//! stores a triple term deeper than `B`, whichever way it is built (one update's chained
//! binds, updates wrapping a stored term, a template, a restore, a bulk load), and a query
//! that would build one is refused before it builds it. A refusal applies nothing; a term
//! `B` deep is stored, read and exported, and its export loads back.

use std::time::{Duration, Instant};

use nrese_rdf::MAX_TRIPLE_TERM_DEPTH as B;
use nrese_store::{
    BulkLoadRequest, DatasetBackupFormat, DatasetRestoreRequest, GraphTarget, ReadScope,
    SparqlQueryRequest, StoreConfig, StoreService,
};

use crate::support::Writes;

const PREFIXES: &str = "PREFIX : <http://example.com/> ";

/// What a depth refusal says, whichever layer refuses.
const TOO_DEEP: &str = "deeper than the limit";

/// A generous ceiling for a refusal that comes before any work.
const PROMPTLY: Duration = Duration::from_secs(5);

fn store() -> StoreService {
    StoreService::new(StoreConfig::in_memory()).expect("store")
}

/// `:r :p :o` and `:x :p :y`, the second untouched by every request here.
fn started() -> StoreService {
    let store = store();
    store
        .execute_update_str(&format!("{PREFIXES}INSERT DATA {{ :r :p :o . :x :p :y }}"))
        .expect("the start");
    store
}

/// Wraps `:r :p`'s object in one more level, as an update.
fn wrap(store: &StoreService) -> Result<(), String> {
    store
        .execute_update_str(&format!(
            "{PREFIXES}DELETE {{ :r :p ?t }} INSERT {{ :r :p ?n }} \
             WHERE {{ :r :p ?t BIND(TRIPLE(:s, :p, ?t) AS ?n) }}"
        ))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// A store whose `:r :p` holds a term `depth` levels deep, made by updates.
fn nested(depth: usize) -> StoreService {
    let store = started();
    for level in 1..=depth {
        wrap(&store).unwrap_or_else(|error| panic!("level {level}: {error}"));
    }
    store
}

/// How deep `:r :p`'s object is, read back (each level a triple term in the JSON result).
fn depth_of_r(store: &StoreService) -> usize {
    let result = store
        .execute_query_str(&format!("{PREFIXES}SELECT ?t WHERE {{ :r :p ?t }}"))
        .expect("read");
    let text = String::from_utf8(result.payload).expect("text");
    text.matches("\"type\":\"triple\"").count()
}

/// Whether `ASK { pattern }` holds.
fn holds(store: &StoreService, pattern: &str) -> bool {
    let result = store
        .execute_query_str(&format!("{PREFIXES}ASK {{ {pattern} }}"))
        .expect("ask");
    String::from_utf8(result.payload)
        .expect("text")
        .contains("true")
}

/// The statements of the default graph.
fn statements(store: &StoreService) -> usize {
    let result = store
        .execute_query_str("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
        .expect("count");
    let text = String::from_utf8(result.payload).expect("text");
    let digits: String = text
        .split("\"value\":\"")
        .nth(1)
        .expect("a count")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().expect("a number")
}

/// `n` binds feeding `TRIPLE()` its own output, from `?b0`.
fn chain(n: usize) -> String {
    (1..=n)
        .map(|i| format!(" BIND(TRIPLE(:s, :p, ?b{}) AS ?b{i})", i - 1))
        .collect()
}

/// A triple term `depth` levels deep as N-Triples text, around `<http://example.com/leaf>`.
fn deep_text(depth: usize) -> String {
    let mut text = "<<( <http://example.com/s> <http://example.com/p> ".repeat(depth);
    text += "<http://example.com/leaf>";
    text += &" )>>".repeat(depth);
    text
}

fn refused_too_deep(outcome: Result<(), String>, what: &str) {
    match outcome {
        Ok(()) => panic!("{what}: applied"),
        Err(error) => assert!(error.contains(TOO_DEEP), "{what}: {error}"),
    }
}

/// One update whose binds feed `TRIPLE()` its own output thousands of times is refused whole:
/// nothing of it applies, the store reads as before.
#[test]
fn one_update_nesting_past_the_bound_is_refused_whole() {
    let store = started();
    let outcome = store
        .execute_update_str(&format!(
            "{PREFIXES}DELETE {{ :r :p ?b0 }} INSERT {{ :r :p ?b5000 }} \
             WHERE {{ :r :p ?b0 {} }}",
            chain(5_000)
        ))
        .map(|_| ())
        .map_err(|error| error.to_string());
    refused_too_deep(outcome, "5,000 binds");
    assert!(holds(&store, ":r :p :o"));
    assert_eq!(statements(&store), 2);
}

/// Updates that each wrap the stored term one level deeper store it up to `B` levels, and
/// the next is refused: the store keeps the term `B` deep.
#[test]
fn updates_nest_a_term_to_the_bound_and_no_further() {
    let store = nested(B);
    assert_eq!(depth_of_r(&store), B);
    refused_too_deep(wrap(&store), "level B + 1");
    assert_eq!(depth_of_r(&store), B);
    assert_eq!(statements(&store), 2);
}

/// A store holding a term `B` deep exports it, and the export loads back into a fresh store
/// with the term as deep.
#[test]
fn an_export_at_the_bound_loads_back() {
    let source = nested(B);
    let export = source
        .export_dataset(&ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("export");
    let target = store();
    target
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: export.payload,
        })
        .expect("the export loads back");
    assert_eq!(depth_of_r(&target), B);
    assert_eq!(statements(&target), 2);
}

/// A restore stores a term `B` deep; one whose payload holds a term past `B` is refused as too
/// deep, and the store keeps what it held.
#[test]
fn a_restore_stores_the_bound_and_refuses_past_it() {
    let store = started();
    let restore = |depth: usize| {
        let payload = format!(
            "<http://example.com/r> <http://example.com/p> {} .\n",
            deep_text(depth)
        );
        store
            .restore_dataset(&DatasetRestoreRequest {
                format: DatasetBackupFormat::NQuads,
                payload: payload.into_bytes().into(),
            })
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    restore(B).expect("a term B deep is restored");
    assert_eq!(depth_of_r(&store), B);
    let held = statements(&store);
    refused_too_deep(restore(B + 1), "a restore of a term B + 1 deep");
    assert_eq!(depth_of_r(&store), B);
    assert_eq!(statements(&store), held);
}

/// A bulk load of N-Quads stores a term `B` deep, and refuses one past it with nothing loaded.
#[test]
fn a_bulk_load_stores_the_bound_and_refuses_past_it() {
    let dir = tempfile::tempdir().expect("dir");
    let load = |name: &str, depth: usize| {
        let path = dir.path().join(name);
        std::fs::write(
            &path,
            format!(
                "<http://example.com/r> <http://example.com/q> {} .\n",
                deep_text(depth)
            ),
        )
        .expect("file");
        let store = started();
        let outcome = store.bulk_load(&BulkLoadRequest {
            files: vec![path],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(nrese_store::InvalidStatements::Strict),
        });
        (store, outcome)
    };
    let (at, outcome) = load("at.nq", B);
    outcome.expect("a term B deep loads");
    assert_eq!(statements(&at), 3);
    let (past, outcome) = load("past.nq", B + 1);
    assert!(outcome.is_err(), "a term B + 1 deep was loaded");
    assert_eq!(statements(&past), 2);
}

/// An `INSERT … WHERE` whose template wraps a bound term stores it at `B` and refuses it past.
#[test]
fn an_insert_template_stores_the_bound_and_refuses_past_it() {
    let insert = |store: &StoreService| {
        store
            .execute_update_str(&format!(
                "{PREFIXES}INSERT {{ :r :q <<( :s :p ?t )>> }} WHERE {{ :r :p ?t }}"
            ))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    let below = nested(B - 1);
    insert(&below).expect("a template making a term B deep");
    assert!(holds(&below, ":r :q ?t"));
    let at = nested(B);
    refused_too_deep(insert(&at), "a template making a term B + 1 deep");
    assert!(!holds(&at, ":r :q ?t"));
    assert_eq!(statements(&at), 2);
}

/// A query alone, no write, that would build a term past `B` by chained binds is refused
/// before it builds it: promptly, with or without a request memory limit.
#[test]
fn a_query_building_past_the_bound_is_refused_promptly() {
    let store = store();
    for (binds, limit) in [(B + 1, None), (10_000, Some(1usize << 30))] {
        let mut request = SparqlQueryRequest::all(&format!(
            "{PREFIXES}SELECT ?b{binds} WHERE {{ BIND(:o AS ?b0){} }}",
            chain(binds)
        ));
        request.memory_limit = limit;
        let started = Instant::now();
        let outcome = store
            .execute_query(&request)
            .map(|_| ())
            .map_err(|error| error.to_string());
        refused_too_deep(outcome, &format!("{binds} binds, limit {limit:?}"));
        assert!(
            started.elapsed() < PROMPTLY,
            "{binds} binds: refused after {:?}",
            started.elapsed()
        );
    }
    let at = store
        .execute_query_str(&format!(
            "{PREFIXES}SELECT ?b{B} WHERE {{ BIND(:o AS ?b0){} }}",
            chain(B)
        ))
        .expect("a term B deep is built");
    let text = String::from_utf8(at.payload).expect("text");
    assert_eq!(text.matches("\"type\":\"triple\"").count(), B);
}

/// A `CONSTRUCT` template that would wrap a bound term past `B` is refused.
#[test]
fn a_construct_template_past_the_bound_is_refused() {
    let construct = |store: &StoreService| {
        store
            .execute_query_str(&format!(
                "{PREFIXES}CONSTRUCT {{ :r :q <<( :s :p ?t )>> }} WHERE {{ :r :p ?t }}"
            ))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    construct(&nested(B - 1)).expect("a template making a term B deep");
    refused_too_deep(construct(&nested(B)), "a template making a term B + 1 deep");
}
