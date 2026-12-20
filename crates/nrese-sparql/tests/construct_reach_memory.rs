//! A CONSTRUCT over what a few roots reach must be bounded by what they reach, not by
//! the roots times the graph: an answer of a thousand triples is refused today under a
//! budget it fits a hundred times over.
use std::collections::BTreeSet;

use nrese_engine::Engine;
use nrese_exec::Envelope;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Triple};
use nrese_sparql::{QueryOptions, QueryResults, Resources, evaluate_query};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.org/";
/// Trees in the graph: 30,000 trees of 10 triples each, 300,000 triples in all.
const TREES: usize = 30_000;
/// The query's memory budget: 8 MiB. The answer of 1,000 triples (4 columns of 8 bytes
/// per solution) takes well under 1 MiB; one root times the graph (300,000 rows of 4
/// columns) does not fit, and 100 roots times the graph far less.
const BUDGET: usize = 8 << 20;

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// Tree `t`: its root `r{t}` has three children (`ex:child`) and a label; each child has
/// two grandchildren. Ten triples, all reachable from the root, none from another tree.
fn tree(t: usize) -> Vec<Triple> {
    let root = iri(&format!("r{t}"));
    let mut triples = vec![Triple::new(
        root.clone(),
        iri("label"),
        Literal::new_simple_literal(format!("tree {t}")),
    )];
    for c in 0..3 {
        let child = iri(&format!("r{t}c{c}"));
        triples.push(Triple::new(root.clone(), iri("child"), child.clone()));
        for g in 0..2 {
            triples.push(Triple::new(
                child.clone(),
                iri("child"),
                iri(&format!("r{t}c{c}g{g}")),
            ));
        }
    }
    triples
}

fn data() -> Engine {
    let engine = Engine::new(Default::default()).unwrap();
    let graph = GraphName::NamedNode(iri("g"));
    let mut tx = engine.transaction();
    for t in 0..TREES {
        for triple in tree(t) {
            let quad: Quad = triple.in_graph(graph.clone());
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    engine
}

/// Runs `where_body` inside `GRAPH ex:g` as the brief's CONSTRUCT under [`BUDGET`]. Prints
/// a refusal's message (the rows it asked for) before failing on it.
fn construct(engine: &Engine, where_body: &str) -> BTreeSet<Triple> {
    let text = format!(
        "PREFIX ex: <{EX}> CONSTRUCT {{ ?s ?p ?o }} WHERE {{ GRAPH ex:g {{ {where_body} }} }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let options = QueryOptions {
        resources: Resources {
            memory: Envelope::new(Some(BUDGET), None),
            ..Default::default()
        },
        ..Default::default()
    };
    match evaluate_query(&engine.snapshot(), &query, &options) {
        Ok(QueryResults::Graph(triples)) => {
            triples.map(|t| t.unwrap_or_else(|e| refused(e))).collect()
        }
        Ok(_) => panic!("CONSTRUCT returns a graph"),
        Err(e) => refused(e),
    }
}

fn refused(e: impl std::fmt::Display) -> ! {
    println!("REFUSAL: {e}");
    panic!("refused: {e}")
}

/// What roots `0..roots` reach: their trees' triples, from the data's own construction.
fn reached(roots: usize) -> BTreeSet<Triple> {
    (0..roots).flat_map(tree).collect()
}

fn values(roots: usize) -> String {
    (0..roots).map(|t| format!("ex:r{t} ")).collect()
}

// Spec: SPARQL 1.1 §9.3 (`*` paths) and §16.2 (CONSTRUCT): the answer is the triples whose
// subject a root reaches, here 100 trees of 10 triples. A budget bounds what a query holds;
// this answer fits it more than a hundred times over, so it must be given.
#[test]
fn construct_over_a_hundred_roots_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        &format!(
            "VALUES ?root {{ {} }} ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
            values(100)
        ),
    );
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    for named in [
        Triple::new(iri("r0"), iri("child"), iri("r0c0")),
        Triple::new(iri("r57c2"), iri("child"), iri("r57c2g1")),
        Triple::new(
            iri("r99"),
            iri("label"),
            Literal::new_simple_literal("tree 99"),
        ),
    ] {
        assert!(got.contains(&named), "missing {named:?}");
    }
    assert!(
        !got.contains(&Triple::new(iri("r100"), iri("child"), iri("r100c0"))),
        "root 100 is not asked for"
    );
    assert_eq!(got, reached(100));
}

// Spec: as above, for one root in VALUES: its 10 triples. Beside the hundred-root case it
// shows whether the rows asked for grow with the number of roots.
#[test]
fn construct_over_one_root_in_values_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        "VALUES ?root { ex:r0 } ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
    );
    assert_eq!(got, reached(1));
}

// Spec: as above, for one root written into the path itself, no VALUES. Beside the VALUES
// cases it shows whether a VALUES joined late is the cause.
#[test]
fn construct_from_a_fixed_root_answers_within_its_reach() {
    let engine = data();
    let got = construct(&engine, "ex:r0 (ex:any|!ex:any)* ?s . ?s ?p ?o .");
    assert_eq!(got, reached(1));
}

// Spec: as for a hundred roots, with the triple pattern in an OPTIONAL. A reached node with
// no triples leaves ?p and ?o unbound, and CONSTRUCT skips such a template triple (SPARQL
// 1.1 §16.2), so the answer is the same 1,000 triples. This is the rewrite a user can run.
#[test]
fn construct_over_a_hundred_roots_with_optional_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        &format!(
            "VALUES ?root {{ {} }} ?root (ex:any|!ex:any)* ?s . OPTIONAL {{ ?s ?p ?o }}",
            values(100)
        ),
    );
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    assert_eq!(got, reached(100));
}
