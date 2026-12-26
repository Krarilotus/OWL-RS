//! GeoSPARQL relations in triple patterns under the consumers that ignore duplicate rows:
//! `DISTINCT`, `COUNT(DISTINCT)` and `GROUP BY`. By default a relation's triple pattern
//! matches the pairs its geometries relate as well as the statements that assert it
//! (GeoSPARQL's query-rewrite extension, requirements 28 to 30), so the values its subject
//! takes are those of every such pair; the rest of the group joins on that subject, a
//! variable or a blank node (SPARQL 1.1 §18.2.1: a blank node is a variable of its basic
//! graph pattern).
//!
//! Each query's rows are written by hand, and are also what the query answers evaluated as
//! written.

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql::{QueryOptions, QueryResults, evaluate_query};
use nrese_sparql_syntax::SparqlParser;

const PREFIXES: &str = "PREFIX geo: <http://www.opengis.net/ont/geosparql#> \
    PREFIX ex: <http://example.com/> ";
/// The union beside the group in the forms without a path.
const UNION: &str = "{ ?answer a ex:T } UNION { ?answer a ex:U }";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

/// `ex:point` (`POINT(0 0)`) lies within `ex:region` (the square from (-1, -1) to (1, 1)) by
/// their geometries, and no statement says so; `ex:elsewhere geo:sfWithin ex:otherRegion`
/// is stated, and neither has a geometry. `ex:point ex:tag ex:answer`; `ex:answer` and
/// `ex:wrong` are of type `ex:T`. Then `extra`, as `(subject, predicate, object)` local
/// names.
fn engine(extra: &[(&str, &str, &str)]) -> Engine {
    let geo = |local: &str| {
        NamedNode::new_unchecked(format!("http://www.opengis.net/ont/geosparql#{local}"))
    };
    let wkt =
        |text: &str| Literal::new_typed_literal(text, nrese_rdf::vocab::geosparql::WKT_LITERAL);
    let type_ = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let mut quads = vec![
        Quad::new(
            ex("point"),
            geo("asWKT"),
            wkt("POINT(0 0)"),
            GraphName::DefaultGraph,
        ),
        Quad::new(
            ex("region"),
            geo("asWKT"),
            wkt("POLYGON((-1 -1, 1 -1, 1 1, -1 1, -1 -1))"),
            GraphName::DefaultGraph,
        ),
        Quad::new(
            ex("elsewhere"),
            geo("sfWithin"),
            ex("otherRegion"),
            GraphName::DefaultGraph,
        ),
        Quad::new(
            ex("point"),
            ex("tag"),
            ex("answer"),
            GraphName::DefaultGraph,
        ),
        Quad::new(
            ex("answer"),
            type_.clone(),
            ex("T"),
            GraphName::DefaultGraph,
        ),
        Quad::new(ex("wrong"), type_, ex("T"), GraphName::DefaultGraph),
    ];
    for &(s, p, o) in extra {
        quads.push(Quad::new(ex(s), ex(p), ex(o), GraphName::DefaultGraph));
    }
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in &quads {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// The query's rows, each the projected values in order (`ex:` local names, a number's
/// digits), sorted.
fn answers(engine: &Engine, query: &str, options: &QueryOptions) -> Vec<String> {
    let text = format!("{PREFIXES}{query}");
    let parsed = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let snapshot = engine.snapshot();
    let QueryResults::Solutions(solutions) = evaluate_query(&snapshot, &parsed, options).unwrap()
    else {
        panic!("solutions expected: {text}")
    };
    let variables = solutions.variables().to_vec();
    let mut rows: Vec<String> = solutions
        .map(|solution| {
            let solution = solution.unwrap();
            variables
                .iter()
                .map(|v| match solution.get(v) {
                    Some(Term::NamedNode(n)) => n
                        .as_str()
                        .trim_start_matches("http://example.com/")
                        .to_owned(),
                    Some(Term::Literal(l)) => l.value().to_owned(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    rows.sort();
    rows
}

/// Spec: a relation computed from geometries holds for its triple pattern (GeoSPARQL
/// requirements 28 to 30), and every row of a group's answer is a row of the join of its
/// parts (SPARQL 1.1 §18.2.2.5) on their shared variables and blank nodes (§18.2.1). Here
/// only `ex:point` lies within anything and has a tag, so every form answers `ex:answer`
/// once: `DISTINCT` one row, `COUNT(DISTINCT)` 1, one group of count 1. `ex:other ex:tag
/// ex:wrong` lies within nothing, so `ex:wrong` is no answer.
#[test]
fn computed_relations_give_their_subjects_to_the_join_under_distinct_and_grouping() {
    let forms = [
        (
            "a path from the relation's blank subject",
            "_:b geo:sfWithin [] ; ex:tag+ ?answer".to_owned(),
            &[][..],
        ),
        (
            "a path from the relation's variable subject",
            "?b geo:sfWithin ?r ; ex:tag+ ?answer".to_owned(),
            &[][..],
        ),
        (
            "a blank subject's triples split by a filter",
            format!("{UNION} _:b geo:sfWithin [] FILTER(true) _:b ex:tag ?answer"),
            &[][..],
        ),
        (
            "a variable subject's triples split by a filter",
            format!("{UNION} ?b geo:sfWithin ?r FILTER(true) ?b ex:tag ?answer"),
            &[][..],
        ),
        (
            "a path from the relation's blank subject, another subject tagged too",
            "_:b geo:sfWithin [] ; ex:tag+ ?answer".to_owned(),
            &[("other", "tag", "wrong")][..],
        ),
    ];
    let native = QueryOptions::default();
    assert!(
        !native.geosparql_stated_only,
        "setup: relations are computed"
    );
    let as_written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let mut wrong = Vec::new();
    for (form, pattern, extra) in &forms {
        let engine = engine(extra);
        for (query, expected) in [
            (format!("SELECT DISTINCT ?answer {{ {pattern} }}"), "answer"),
            (
                format!("SELECT (COUNT(DISTINCT ?answer) AS ?n) {{ {pattern} }}"),
                "1",
            ),
            (
                format!(
                    "SELECT ?answer (COUNT(DISTINCT ?answer) AS ?n) {{ {pattern} }} GROUP BY ?answer"
                ),
                "answer 1",
            ),
        ] {
            assert_eq!(
                answers(&engine, &query, &as_written),
                [expected],
                "{form}, as written: {query}"
            );
            let got = answers(&engine, &query, &native);
            if got != [expected] {
                wrong.push(format!(
                    "{form}: {query} answered {got:?}, not [{expected:?}]"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: with the query-rewrite extension off (`geosparql_stated_only`), a relation's
/// triple pattern matches only the statements that assert it (GeoSPARQL requirements 4 to
/// 6), and the rest of the group joins on its subject (SPARQL 1.1 §18.2.2.5): only
/// `ex:elsewhere` is within something, and its tag is `ex:stated`.
#[test]
fn with_stated_relations_only_the_subjects_of_the_stated_relation_join_the_group() {
    let engine = engine(&[("elsewhere", "tag", "stated")]);
    let query = "SELECT DISTINCT ?answer { ?b geo:sfWithin ?r ; ex:tag+ ?answer }";
    for as_written in [false, true] {
        let options = QueryOptions {
            geosparql_stated_only: true,
            as_written,
            ..QueryOptions::default()
        };
        assert_eq!(
            answers(&engine, query, &options),
            ["stated"],
            "as written: {as_written}"
        );
    }
}
