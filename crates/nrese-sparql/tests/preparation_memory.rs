//! Guard of the names that preparing a query under OWL 2 QL holds: the parts of a group share its
//! names, so what is held grows with the query's text, not with its square. Nothing charges it to the
//! query's budget. Measured with a counting allocator, so this file is a test binary of its own.

use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig};
use nrese_exec::heap;
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::ql::{Closure, QlRewriting};
use nrese_sparql::{QueryOptions, prepare_ql_query};
use nrese_sparql_syntax::SparqlParser;

#[global_allocator]
static ALLOCATOR: heap::Counting<std::alloc::System> = heap::Counting(std::alloc::System);

const SCHEMA: &str = "@prefix : <http://e/> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .";

/// The most bytes that preparing `text` holds.
fn held(engine: &Engine, text: &str) -> usize {
    let text = format!("PREFIX : <http://e/> {text}");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let options = QueryOptions {
        ql: Some(Arc::new(QlRewriting::new(Closure { lists: true }))),
        ..QueryOptions::default()
    };
    heap::start("preparation");
    heap::begin_step();
    let prepared = prepare_ql_query(&engine.snapshot(), &query, &options).unwrap();
    heap::end_step("preparation");
    let held = heap::steps().last().unwrap().peak;
    let _ = heap::finish();
    assert!(prepared.1.is_some(), "the rewriting ran");
    held
}

/// Spec: four times the groups take about four times the memory, not sixteen times: beside an `EXISTS`
/// that a predicate from outside may open, and after and before `BIND`s that a label crosses.
#[test]
fn what_preparing_holds_grows_with_the_text() {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(SCHEMA.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let shapes: [fn(usize) -> String; 3] = [
        |n| {
            let groups = "{ ?a ?b ?c } ".repeat(n);
            format!("SELECT * {{ {groups} FILTER EXISTS {{ ?a ?b ?c }} }}")
        },
        |n| {
            let made: String = (0..n).map(|i| format!("BIND(STR(?x) AS ?k{i}) ")).collect();
            let groups = "{ ?a :q ?c } ".repeat(n);
            format!("SELECT * {{ ?x :p _:m . {made} ?x :p _:m . {groups} }}")
        },
        |n| {
            let all: Vec<String> = (0..n).map(|i| format!("STR(?y{i})")).collect();
            let groups = "{ ?a :q ?c BIND(1 AS ?d) } ".repeat(n);
            let made = format!("BIND(CONCAT({}) AS ?k)", all.join(", "));
            format!("SELECT * {{ {groups} ?x :p _:m . {made} ?k :p _:m }}")
        },
    ];
    for shape in shapes {
        let (few, many) = (held(&engine, &shape(100)), held(&engine, &shape(400)));
        assert!(many <= 8 * few, "{few} and {many} bytes: {}", shape(2));
    }
}
