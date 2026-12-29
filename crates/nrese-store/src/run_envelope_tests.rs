//! Spec: each run of a prepared query ([`StoreService::open_run`]) draws on a memory envelope
//! of its own, opened by the store that runs it from the query's memory limit within its
//! catalog's budget: its evaluation, and what its transport holds of its output. Runs of one
//! prepared query, at once or one after another, share neither a limit nor a refusal; a
//! query prepared by one catalog's store and run by another's charges the runner's budget.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{GraphAccess, GraphPatterns};

use super::StoreService;
use crate::dl::query::Revision;
use crate::{
    CancellationToken, MutationPipeline, PreparedQuery, ReadScope, SparqlQueryRequest, StoreConfig,
};

/// A store without a result cache (every run evaluates), whose queries share a budget under
/// 256 MiB, where an envelope keeps no credit: the budget holds exactly what runs hold.
fn store() -> std::sync::Arc<StoreService> {
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes: 128 << 20,
        query_cache_bytes: 0,
        ..StoreConfig::in_memory()
    });
    std::sync::Arc::new(store.unwrap())
}

/// 40,000 rows of two columns, which a run's evaluation holds at once.
fn query() -> String {
    let values: String = (1..=200).map(|n| format!("{n} ")).collect();
    format!("SELECT ?a ?b WHERE {{ VALUES ?a {{ {values}}} VALUES ?b {{ {values}}} }}")
}

fn prepared(store: &StoreService, limit: Option<usize>) -> PreparedQuery {
    let mut request = SparqlQueryRequest::all(query());
    request.memory_limit = limit;
    store.prepare_query(&request).unwrap()
}

/// Two runs of one prepared query opened at once (16 MiB each, which a run's evaluation fits
/// in), the first's transport holding all of its envelope but 64 KiB, far less than the
/// 40,000 rows need: the first's evaluation is refused, by its own limit; the second's is
/// answered within its own limit and charges only its own envelope.
#[test]
fn two_runs_of_one_prepared_query_opened_at_once_each_draw_on_their_own() {
    const LIMIT: usize = 16 << 20;
    const ROOM: usize = 64 << 10;
    let store = store();
    let prepared = prepared(&store, Some(LIMIT));
    let token = CancellationToken::new();
    let (first, second) = (store.open_run(&prepared), store.open_run(&prepared));
    let (held, own) = (first.memory().clone(), second.memory().clone());
    held.charge(LIMIT - ROOM).unwrap();
    let refused = first
        .run_reporting(&token, std::io::sink(), |_, _| None)
        .expect_err("the first run's evaluation fits beside what its transport holds");
    assert!(
        refused.is_memory_limit() && !refused.is_server_memory_limit(),
        "{refused}"
    );
    let answered = second.run_reporting(&token, std::io::sink(), |_, _| None);
    assert!(answered.is_ok(), "{answered:?}");
    assert!(
        own.peak() > 0,
        "the second run's evaluation charged another envelope"
    );
    assert_eq!(
        held.used(),
        LIMIT - ROOM,
        "the second run charged the first's envelope"
    );
}

/// A run after a refused one draws on an envelope of its own, with nothing of the earlier
/// run's refusal in it.
#[test]
fn a_retry_after_a_refusal_starts_unrefused() {
    let store = store();
    let prepared = prepared(&store, Some(1 << 20));
    let first = store.open_run(&prepared);
    assert!(first.memory().charge(2 << 20).is_err());
    assert!(first.memory().refused());
    let retry = store.open_run(&prepared);
    assert!(
        retry.memory() != first.memory(),
        "the retry draws on the refused run's envelope"
    );
    assert!(!retry.memory().refused());
    assert!(retry.memory().charge(1 << 19).is_ok());
}

/// A query one catalog's store prepared, run by another's, charges the runner's budget.
#[test]
fn a_run_charges_the_budget_of_the_store_that_runs_it() {
    let (preparer, runner) = (store(), store());
    let prepared = prepared(&preparer, None);
    let (before, others) = (
        runner.query_memory().unwrap().0,
        preparer.query_memory().unwrap().0,
    );
    let run = runner.open_run(&prepared);
    run.memory().charge(1 << 20).unwrap();
    assert_eq!(runner.query_memory().unwrap().0, before + (1 << 20));
    assert_eq!(preparer.query_memory().unwrap().0, others);
}

/// A read's status draws on its run's envelope too: with less room left there than the list of its
/// reader's graphs takes (its first 128 bytes), which 40 imports in another graph call for, it
/// charges the catalog's budget nothing and says what it says with room.
#[test]
fn a_status_charges_nothing_beside_its_runs_envelope() {
    const LIMIT: usize = 16 << 20;
    let store = store();
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl));
    let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let imports = "<http://www.w3.org/2002/07/owl#imports>";
    let hidden: String = (0..40)
        .map(|i| format!("<urn:h{i}> {imports} <urn:i{i}> . "))
        .collect();
    let data = format!(
        "INSERT DATA {{ GRAPH <urn:theirs> {{ {hidden} }} \
         GRAPH <urn:mine> {{ <urn:x> <urn:p> <urn:y> . <urn:o> {imports} <urn:unread> }} }}"
    );
    assert!(pipeline.execute_update_str(&data).unwrap().applied);
    let scope = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["urn:mine".to_owned()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        ..GraphAccess::default()
    }));
    let mut request = SparqlQueryRequest::new("SELECT ?x { ?x <urn:p> ?y }", scope);
    request.memory_limit = Some(LIMIT);
    let prepared = store.prepare_query(&request).unwrap();
    let base = store.engine().snapshot();
    let run = store.open_run(&prepared);
    let memory = run.memory();
    let read = (store.query_view(&base, &prepared, memory, &CancellationToken::new())).unwrap();
    let told = |at| {
        let claim = store.status_outside_dl(&prepared, None, at, None);
        claim.into_report().expect("a status").header()
    };
    memory.charge(LIMIT - memory.used() - 100).unwrap();
    let held = store.query_memory().unwrap();
    let tight = told(Revision::of_read(&base, &read, memory));
    assert_eq!(
        store.query_memory().unwrap(),
        held,
        "used, most used, limit"
    );
    assert!(!memory.refused(), "the run isn't marked refused by it");
    // Asked anew, in an envelope of its own.
    let roomy = told(Revision::View {
        base: &base,
        snapshot: &read.0,
        facts: None,
        memory: None,
    });
    assert!(tight.contains("urn:unread"), "their own import: {tight}");
    assert_eq!(tight, roomy);
    assert!(
        store.query_memory().unwrap().1 > held.1,
        "the list was called for"
    );
}
