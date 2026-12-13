//! Specs for where an open parses what it keeps (ADR-0012): the kept shapes' constraints and
//! the configured pinned queries parse on threads of the query stack, built for that alone;
//! a store with neither parses nothing at its open and builds no thread for it. Shapes
//! compile on one thread; pinned queries run across as many as the caller's pool has.

use crate::config::DEFAULT_SHAPES_GRAPH;
use crate::service::hooks;
use crate::{BulkLoadRequest, GraphTarget, InvalidStatements, StoreConfig, StoreService};

/// Opens a store with `config`; the width of the query-stack pool its open built, if any.
fn open_pool_width(config: StoreConfig) -> Option<usize> {
    hooks::OPEN_POOL_WIDTH.set(None);
    StoreService::new(config).expect("the store opens");
    hooks::OPEN_POOL_WIDTH.take()
}

fn pinned_query(dir: &std::path::Path) -> std::path::PathBuf {
    let query = dir.join("all.rq");
    std::fs::write(&query, "SELECT * WHERE { ?s ?p ?o } LIMIT 1").expect("write the query");
    query
}

/// An on-disk store at `data` whose shapes graph holds one shape.
fn store_keeping_a_shape(dir: &std::path::Path, data: &std::path::Path) {
    let shapes = dir.join("shapes.ttl");
    std::fs::write(
        &shapes,
        "@prefix sh: <http://www.w3.org/ns/shacl#> .\n\
         @prefix ex: <http://example.org/> .\n\
         ex:S a sh:NodeShape ; sh:targetClass ex:C .\n",
    )
    .expect("write the shapes");
    let store = StoreService::new(StoreConfig::on_disk(data)).expect("store");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![shapes],
            replace: false,
            graph: GraphTarget::NamedGraph(DEFAULT_SHAPES_GRAPH.to_owned()),
            invalid: Some(InvalidStatements::Strict),
        })
        .expect("load the shapes");
}

#[test]
fn a_store_with_nothing_to_parse_opens_on_no_thread_of_its_own() {
    assert_eq!(
        open_pool_width(StoreConfig::in_memory()),
        None,
        "a store without kept shapes or pinned queries builds no query-stack pool at its open"
    );
    let dir = tempfile::tempdir().expect("dir");
    let data = dir.path().join("store");
    drop(StoreService::new(StoreConfig::on_disk(&data)).expect("store"));
    assert_eq!(
        open_pool_width(StoreConfig::on_disk(&data)),
        None,
        "reopened without kept shapes or pinned queries, it builds none either"
    );
}

#[test]
fn a_store_naming_its_shapes_graph_with_no_shape_in_it_opens_on_no_thread_of_its_own() {
    let dir = tempfile::tempdir().expect("dir");
    let data = dir.path().join("store");
    let named = dir.path().join("names.nt");
    std::fs::write(
        &named,
        format!("<http://example.org/a> <http://example.org/names> <{DEFAULT_SHAPES_GRAPH}> .\n"),
    )
    .expect("write the statement");
    let store = StoreService::new(StoreConfig::on_disk(&data)).expect("store");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![named],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(InvalidStatements::Strict),
        })
        .expect("load the statement");
    drop(store);
    assert_eq!(
        open_pool_width(StoreConfig::on_disk(&data)),
        None,
        "a shapes graph that holds nothing is nothing to parse, whatever names its IRI"
    );
}

#[test]
fn a_store_with_pinned_queries_runs_them_on_the_query_stack_as_wide_as_the_callers_pool() {
    let dir = tempfile::tempdir().expect("dir");
    let config = StoreConfig {
        pinned_queries: vec![pinned_query(dir.path())],
        ..StoreConfig::in_memory()
    };
    assert_eq!(
        open_pool_width(config),
        Some(rayon::current_num_threads()),
        "configured pinned queries run on the query stack, as wide as the caller's pool"
    );
}

#[test]
fn a_store_keeping_shapes_compiles_them_on_one_thread_of_the_query_stack() {
    let dir = tempfile::tempdir().expect("dir");
    let data = dir.path().join("store");
    store_keeping_a_shape(dir.path(), &data);
    assert_eq!(
        open_pool_width(StoreConfig::on_disk(&data)),
        Some(1),
        "a store keeping shapes compiles them at its open on one thread of the query stack"
    );
}

#[test]
fn a_store_keeping_shapes_and_pinning_queries_runs_them_as_wide_as_the_callers_pool() {
    let dir = tempfile::tempdir().expect("dir");
    let data = dir.path().join("store");
    store_keeping_a_shape(dir.path(), &data);
    let config = StoreConfig {
        pinned_queries: vec![pinned_query(dir.path())],
        ..StoreConfig::on_disk(&data)
    };
    assert_eq!(
        open_pool_width(config),
        Some(rayon::current_num_threads()),
        "with pinned queries too, the pool is as wide as the caller's"
    );
}
