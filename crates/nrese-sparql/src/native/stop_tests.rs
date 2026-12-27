//! A stopped request ends while its query is prepared and planned: each loop over the query's parts
//! asks at each step ([`super::stopped`]). Counted, not timed.

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};
use std::collections::{BTreeMap, BTreeSet};
use std::panic::Location;
use std::sync::Arc;

/// How often each place in the code asked.
type Places = BTreeMap<String, usize>;

thread_local! {
    /// How often this thread asked, and the request to stop at the ask of that number.
    static ASKED: RefCell<(usize, Option<(usize, CancellationToken)>)> = const { RefCell::new((0, None)) };
    static PLACES: RefCell<Places> = const { RefCell::new(Places::new()) };
}

#[track_caller]
pub(super) fn asked() {
    let place = Location::caller().to_string();
    PLACES.with_borrow_mut(|places| *places.entry(place).or_default() += 1);
    ASKED.with_borrow_mut(|(asked, stop)| {
        *asked += 1;
        if let Some((at, token)) = stop
            && asked == at
        {
            token.cancel();
        }
    });
}

fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
        :a a :C ; :p :a ; :q :a .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    for i in 0..100 {
        let node = |name: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://e/{name}{i}"));
        let q = nrese_rdf::NamedNode::new_unchecked("http://e/q");
        let quad =
            nrese_rdf::Quad::new(node("s"), q, node("o"), nrese_rdf::GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// The error of `text`, if any, stopped at the ask of number `at`, and how often it asked.
fn run(engine: &Engine, text: &str, at: usize) -> (Option<QueryEvaluationError>, usize) {
    let query = Query::parse(&format!("PREFIX : <http://e/> {text}"), None).unwrap();
    let token = CancellationToken::new();
    ASKED.set((0, Some((at, token.clone()))));
    let options = QueryOptions {
        ql: Some(Arc::new(crate::ql::QlRewriting::new(crate::ql::Closure {
            lists: true,
        }))),
        resources: crate::Resources {
            cancellation: Some(token),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    let snapshot = engine.snapshot();
    let result = crate::evaluate_query(&snapshot, &query, &options);
    let error = match result {
        Ok(crate::QueryResults::Solutions(mut rows)) => rows.find_map(Result::err),
        Ok(_) => None,
        Err(e) => Some(e),
    };
    (error, ASKED.take().0)
}

/// The loops over a query's parts, in its preparation and its planning, that these queries reach.
const LOOPS: usize = 15;

/// Queries whose parts grow with `n`: a chain of labels on both sides of a `BIND`, one pattern of `n`
/// triples, the same under a `LIMIT`, from a known row, with a constant nobody knows, there too, and
/// `n` groups beside a label on both sides of a `BIND`.
fn queries(n: usize) -> [String; 7] {
    let chain: String = (0..n)
        .map(|i| format!("_:b{i} :q _:b{} . ", i + 1))
        .collect();
    let star: String = (0..n).map(|i| format!("?x :q ?y{i} . ")).collect();
    let known = "VALUES ?x { :a }";
    let groups: String = (0..n)
        .map(|i| format!("{{ ?x{i} :p _:g{i} BIND(1 AS ?v{i}) }} "))
        .collect();
    [
        format!("SELECT ?x {{ ?x :p _:b0 . {chain} BIND(IRI(STR(?x)) AS ?k) ?k :p _:b0 }}"),
        format!("SELECT * {{ {star} }}"),
        format!("SELECT * {{ {star} }} LIMIT 1"),
        format!("SELECT * {{ {star} ?x :unknown ?z }}"),
        format!("SELECT * {{ {known} {{ {star} }} }}"),
        format!("SELECT * {{ {known} {{ {star} ?x :unknown ?z }} }}"),
        format!("SELECT ?x {{ ?x :p _:b BIND(IRI(STR(?x)) AS ?k) ?k :p _:b . {groups} }}"),
    ]
}

/// Spec: a request that is cancelled or past its time ends its query, wherever its preparation or
/// planning stands: with the cancellation, and after a few more steps, not after the whole query.
#[test]
fn a_stopped_request_ends_at_the_step_that_asks() {
    let engine = engine();
    for text in queries(12) {
        let (error, asked) = run(&engine, &text, usize::MAX);
        assert!(error.is_none(), "{error:?}: {text}");
        for at in 1..=asked {
            let (error, more) = run(&engine, &text, at);
            assert!(
                matches!(error, Some(QueryEvaluationError::Cancelled)),
                "stopped at {at} of {asked}, {error:?}: {text}"
            );
            assert!(
                more <= at + 6,
                "stopped at {at}, asked {more} times: {text}"
            );
        }
    }
}

/// Spec: each loop over a query's parts asks at each step, not once: twenty parts more, twenty asks more
/// at its place.
#[test]
fn every_loop_asks_more_often_for_a_longer_query() {
    let engine = engine();
    let places = |text: &String| {
        PLACES.take();
        run(&engine, text, usize::MAX);
        PLACES.take()
    };
    let (mut all, mut more) = (BTreeSet::new(), BTreeSet::new());
    for (short, long) in queries(5).iter().zip(&queries(25)) {
        let (few, many) = (places(short), places(long));
        for (place, n) in many {
            if n >= few.get(&place).unwrap_or(&0) + 20 {
                more.insert(place.clone());
            }
            all.insert(place);
        }
    }
    assert_eq!(all, more, "each place that asks is a loop's");
    assert_eq!(more.len(), LOOPS, "one place for each loop: {more:#?}");
}
