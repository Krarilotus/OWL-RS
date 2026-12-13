//! Specs for where an open parses what it keeps (ADR-0012): the kept shapes' constraints and
//! the configured pinned queries parse on threads of the query stack, built for that alone;
//! a store with neither parses nothing at its open and builds no thread for it.

use std::cell::Cell;
use std::rc::Rc;

use crate::config::DEFAULT_SHAPES_GRAPH;
use crate::service::hooks;
use crate::{BulkLoadRequest, GraphTarget, InvalidStatements, StoreConfig, StoreService};

/// Opens a store with `config`; whether the open built its query-stack pool.
fn opens_on_stack(config: StoreConfig) -> bool {
    let built = Rc::new(Cell::new(false));
    let seen = Rc::clone(&built);
    hooks::OPEN_ON_STACK.set(Some(Box::new(move || seen.set(true))));
    let opened = StoreService::new(config);
    hooks::OPEN_ON_STACK.set(None);
    opened.expect("the store opens");
    built.get()
}

#[test]
fn a_store_with_nothing_to_parse_opens_on_no_thread_of_its_own() {
    assert!(
        !opens_on_stack(StoreConfig::in_memory()),
        "a store without kept shapes or pinned queries builds no query-stack pool at its open"
    );
    let dir = tempfile::tempdir().expect("dir");
    let data = dir.path().join("store");
    drop(StoreService::new(StoreConfig::on_disk(&data)).expect("store"));
    assert!(
        !opens_on_stack(StoreConfig::on_disk(&data)),
        "reopened without kept shapes or pinned queries, it builds none either"
    );
}

#[test]
fn a_store_with_pinned_queries_parses_them_on_the_query_stack() {
    let dir = tempfile::tempdir().expect("dir");
    let query = dir.path().join("all.rq");
    std::fs::write(&query, "SELECT * WHERE { ?s ?p ?o } LIMIT 1").expect("write the query");
    let config = StoreConfig {
        pinned_queries: vec![query],
        ..StoreConfig::in_memory()
    };
    assert!(
        opens_on_stack(config),
        "configured pinned queries are parsed on the query stack at the open"
    );
}

#[test]
fn a_store_keeping_shapes_compiles_them_on_the_query_stack() {
    let dir = tempfile::tempdir().expect("dir");
    let data = dir.path().join("store");
    let shapes = dir.path().join("shapes.ttl");
    std::fs::write(
        &shapes,
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         @prefix ex: <http://example.org/> .\n\
         ex:S a sh:NodeShape ; sh:targetClass ex:C .\n",
    )
    .expect("write the shapes");
    let store = StoreService::new(StoreConfig::on_disk(&data)).expect("store");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![shapes],
            replace: false,
            graph: GraphTarget::NamedGraph(DEFAULT_SHAPES_GRAPH.to_owned()),
            invalid: Some(InvalidStatements::Strict),
        })
        .expect("load the shapes");
    drop(store);
    assert!(
        opens_on_stack(StoreConfig::on_disk(&data)),
        "a store keeping shapes compiles them on the query stack at its open"
    );
}
