//! What a check says beside its results: whether it found the state clean, and whether the
//! queries of the shapes can be repeated.

use nrese_engine::Engine;
use nrese_shacl::{Shapes, ValidationReport, validate, validate_changes};
use nrese_sparql::Resources;

use super::fixture::{DEFAULT, compiled, engine};
use crate::change_differential::case::quads;

/// The report of the change that removes and inserts the statements given.
fn changed(engine: &Engine, shapes: &Shapes, remove: &str, insert: &str) -> ValidationReport {
    let before = engine.snapshot();
    let mut tx = engine.transaction();
    for quad in quads(remove) {
        assert!(tx.remove(quad.as_ref()), "{quad} is there");
    }
    for quad in quads(insert) {
        assert!(tx.insert(quad.as_ref()), "{quad} is new");
    }
    let changed: Vec<_> = tx.inserted().chain(tx.deleted()).collect();
    let after = tx.pending_snapshot();
    let resources = Resources::default();
    validate_changes(&before, &after, shapes, DEFAULT, &changed, &resources).expect("validated")
}

const SPARQL: &str = "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select
    'SELECT $this { $this <http://example.com/p> ?o }' ] .";
const FAILING: &str = "ex:S sh:targetNode ex:a ; sh:sparql [ sh:select
    'SELECT $this ?failure { $this <http://example.com/p> ?o BIND(true AS ?failure) }' ] .";
const CLOSED: &str = "ex:S sh:targetNode ex:a ; sh:closed true ;
    sh:property [ sh:path ex:q ] .";
const CORE: &str = "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
const WARNING: &str = "ex:S sh:targetNode ex:a ;
    sh:property [ sh:path ex:p ; sh:maxCount 0 ; sh:severity sh:Warning ] .";
const CYCLE: &str = "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] ;
    sh:property [ sh:path ex:next ; sh:node ex:S ] .";
const ENTAILMENT: &str = "ex:G sh:entailment <http://www.w3.org/ns/entailment/RDFS> .
    ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";

/// A finding the state before had too is no news of the change, but the state isn't clean: a
/// result under a SPARQL and a closed shape, a warning, a constraint that fails, under a walk
/// to the affected nodes and under a comparison of both states.
#[test]
fn a_state_with_an_old_finding_is_not_clean() {
    for (shapes, insert) in [
        (SPARQL, "ex:a ex:q 1 ."),
        (SPARQL, "ex:other ex:q 1 ."),
        (FAILING, "ex:a ex:q 1 ."),
        (CLOSED, "ex:other ex:q 1 ."),
        (CORE, "ex:a ex:p 2 ."),
        (CORE, "ex:C rdfs:subClassOf ex:D ."),
        (WARNING, "ex:a ex:p 2 ."),
        (CYCLE, "ex:a ex:p 2 ."),
        (CYCLE, "ex:C rdfs:subClassOf ex:D ."),
    ] {
        let engine = engine("ex:a ex:p 1 .", shapes);
        let report = changed(&engine, &compiled(&engine.snapshot()), "", insert);
        assert!(report.conforms(), "{shapes}, {insert}: {report:?}");
        assert!(!report.clean, "{shapes}, {insert}");
    }
}

/// A state is clean once its only finding is repaired, and while it never had one.
#[test]
fn a_state_without_a_finding_is_clean() {
    for shapes in [SPARQL, FAILING, CLOSED, CORE, WARNING, CYCLE] {
        for (data, remove, insert) in [
            ("ex:a ex:p 1 .", "ex:a ex:p 1 .", ""),
            ("ex:a ex:q 1 .", "", "ex:a ex:q 2 ."),
            ("ex:a ex:q 1 .", "", "ex:C rdfs:subClassOf ex:D ."),
            ("ex:a ex:q 1 .", "", ""),
        ] {
            let engine = engine(data, shapes);
            let report = changed(&engine, &compiled(&engine.snapshot()), remove, insert);
            assert!(report.conforms(), "{shapes}, {data}: {report:?}");
            assert!(
                report.clean,
                "{shapes}, {data}, less {remove}, and {insert}"
            );
        }
    }
}

/// What a change brings isn't clean, a warning and a failure included, nor is any state under
/// an entailment regime that isn't supported, a failure of every validation.
#[test]
fn a_state_with_a_reported_finding_is_not_clean() {
    for shapes in [SPARQL, FAILING, CLOSED, CORE, WARNING, CYCLE, ENTAILMENT] {
        let engine = engine("ex:a ex:q 1 .", shapes);
        let report = changed(&engine, &compiled(&engine.snapshot()), "", "ex:a ex:p 1 .");
        assert!(!report.conforms(), "{shapes}");
        assert!(!report.clean, "{shapes}");
    }
    let engine = engine("ex:a ex:q 1 .", ENTAILMENT);
    let report = changed(&engine, &compiled(&engine.snapshot()), "", "");
    assert!(!report.clean, "nothing changed: {report:?}");
}

/// Clean speaks of what the check looked at: a change that doesn't reach a node says nothing
/// of what that node holds.
#[test]
fn a_finding_the_change_does_not_reach_is_not_looked_at() {
    let engine = engine("ex:a ex:p 1 .", CORE);
    let shapes = compiled(&engine.snapshot());
    assert!(changed(&engine, &shapes, "", "ex:other ex:q 1 .").clean);
    assert!(changed(&engine, &shapes, "", "").clean);
}

/// A full validation looks at everything: it found the state clean where the data conforms. An
/// empty report that no validation made says nothing.
#[test]
fn a_full_validation_is_clean_where_the_data_conforms() {
    for (data, clean) in [("ex:a ex:p 1 .", false), ("ex:a ex:q 1 .", true)] {
        let snapshot = engine(data, WARNING).snapshot();
        let shapes = compiled(&snapshot);
        let report = validate(&snapshot, &shapes, DEFAULT, &Resources::default());
        assert_eq!(report.expect("validated").clean, clean, "{data}");
    }
    assert!(!ValidationReport::default().clean);
}

/// Two reports that list nothing differ where one found the state clean and the other didn't.
#[test]
fn reports_that_say_otherwise_of_the_state_differ() {
    let engine = engine("ex:a ex:p 1 .", CORE);
    let shapes = compiled(&engine.snapshot());
    let old = changed(&engine, &shapes, "", "ex:a ex:p 2 .");
    let repaired = changed(&engine, &shapes, "ex:a ex:p 1 .", "");
    assert!(old.conforms() && repaired.conforms());
    assert_ne!(old, repaired);
    assert_eq!(old, old.clone());
}

/// Shapes without a query can be repeated: none at all, whether compiled or not.
#[test]
fn no_shapes_can_be_repeated() {
    assert!(Shapes::default().repeatable());
    assert!(repeatable("ex:note ex:q 1 ."));
}

/// The calls that can give another value when a query is evaluated again.
const VARYING: [&str; 5] = ["NOW()", "RAND()", "UUID()", "STRUUID()", "BNODE()"];

/// A shape whose constraint is `query`, `ex:` declared in it.
fn constraint(shape: &str, query: &str) -> String {
    format!("{shape} sh:sparql [ sh:select '''PREFIX ex: <http://example.com/> {query}''' ] .")
}

fn repeatable(shapes: &str) -> bool {
    compiled(&engine("ex:a ex:p ex:b .", shapes).snapshot()).repeatable()
}

/// Shapes can't be repeated where a query of theirs asks for the time or draws a value,
/// wherever in the query the call stands and however the shape is reached.
#[test]
fn a_query_that_asks_the_time_or_draws_a_value_can_not_be_repeated() {
    for call in VARYING {
        for place in [
            "SELECT $this { $this ex:p ?o FILTER(sameTerm(?o, CALL)) }",
            "SELECT $this (CALL AS ?value) { $this ex:p ?o }",
            "SELECT $this { $this ex:p ?o FILTER NOT EXISTS { ?o ex:p ?x FILTER(?x = CALL) } }",
            "SELECT $this { $this ex:p ?o } GROUP BY $this HAVING(MAX(STR(CALL)) = 'x')",
            "SELECT $this { { SELECT $this { $this ex:p ?o } ORDER BY (STR(CALL)) LIMIT 1 } }",
            "SELECT $this { $this ex:p ?o OPTIONAL { ?o ex:p ?x FILTER(IF(true, ?x = CALL, false)) } }",
        ] {
            let query = place.replace("CALL", call);
            let shapes = constraint("ex:S sh:targetNode ex:a ;", &query);
            assert!(!repeatable(&shapes), "{query}");
        }
        let nested = constraint(
            "ex:N a sh:NodeShape ;",
            &format!("SELECT $this {{ BIND({call} AS ?x) }}"),
        );
        for reached in [
            "ex:S sh:targetNode ex:a ; sh:node ex:N .",
            "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:not [ sh:node ex:N ] ] .",
        ] {
            assert!(
                !repeatable(&format!("{nested} {reached}")),
                "{call}: {reached}"
            );
        }
        let component = format!(
            "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:p1 ] ;
               sh:validator [ a sh:SPARQLAskValidator ; sh:ask 'ASK {{ FILTER(STR({call}) != $p1) }}' ] .
             ex:S a sh:NodeShape ; sh:targetNode ex:a ; ex:p1 'x' ."
        );
        assert!(!repeatable(&component), "{call} in a component");
    }
}

/// Shapes can be repeated where no query that runs makes such a call: one of a deactivated
/// shape or of one no target reaches doesn't run, and a name in a text is no call. `LIMIT`,
/// `SAMPLE` and `GROUP_CONCAT` alone don't count, though they allow several right answers.
#[test]
fn shapes_without_such_a_call_can_be_repeated() {
    let now = "SELECT $this { FILTER(NOW() != ?x) }";
    for shapes in [
        String::new(),
        CORE.to_owned(),
        SPARQL.to_owned(),
        constraint("ex:S sh:targetNode ex:a ; sh:deactivated true ;", now),
        constraint("ex:S a sh:NodeShape ;", now),
        constraint(
            "ex:S sh:targetNode ex:a ; sh:node ex:N . ex:N sh:deactivated true ;",
            now,
        ),
        constraint(
            "ex:S sh:targetNode ex:a ;",
            "SELECT $this { $this ex:p 'NOW()' }",
        ),
        constraint(
            "ex:S sh:targetNode ex:a ;",
            "SELECT $this { $this ex:p ?o } LIMIT 1",
        ),
        constraint(
            "ex:S sh:targetNode ex:a ;",
            "SELECT $this (SAMPLE(?o) AS ?value) (GROUP_CONCAT(?o) AS ?all) { $this ex:p ?o } GROUP BY $this",
        ),
    ] {
        // A statement that is no shape: a graph that holds nothing isn't there to select.
        assert!(
            repeatable(&format!("{shapes} ex:note ex:q 1 .")),
            "{shapes}"
        );
    }
}
