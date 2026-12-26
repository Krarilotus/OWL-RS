//! A store written by an earlier version may hold `"x"^^rdf:langString`, a literal RDF doesn't
//! have (its datatype needs a language tag, RDF 1.2 Concepts §3.3). Nothing makes a new one
//! ([`nrese_rdf::Datatype::new`]); one that is there is still answered as it was stored, in
//! every results format, can be deleted by a pattern, and is written by an update as the plain
//! string.

use nrese_engine::{EncodedQuad, Engine, EngineConfig, QuadPattern, ReadModel, TermId};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, NamedNodeRef, Quad, Term};
use nrese_sparql::{
    GraphAccess, GraphPatterns, QueryOptions, QueryResults, ResultsFormat, UpdateError,
    UpdateOptions, apply_update, evaluate_query, write_results,
};
use nrese_sparql_results::QueryResultsFormat;
use nrese_sparql_syntax::SparqlParser;

use crate::pre_bound_delivery_tests::serialised;

#[allow(clippy::disallowed_methods)] // what an earlier version stored
fn stored(datatype: NamedNodeRef<'_>) -> Term {
    Literal::new_typed_literal("x", Datatype::stored(datatype.into_owned())).into()
}

/// `<urn:s0>` to `<urn:s3>` with the value `"x"`: of each language datatype without a tag, as
/// a string, and tagged.
fn engine() -> Engine {
    filled(Engine::new(EngineConfig::default()).unwrap())
}

fn filled(engine: Engine) -> Engine {
    let mut tx = engine.transaction();
    let values = [
        stored(rdf::LANG_STRING),
        stored(rdf::DIR_LANG_STRING),
        Literal::new_simple_literal("x").into(),
        Literal::new_language_tagged_literal("x", "en")
            .unwrap()
            .into(),
    ];
    for (i, value) in values.into_iter().enumerate() {
        let subject = NamedNode::new_unchecked(format!("urn:s{i}"));
        let property = NamedNode::new_unchecked("urn:p");
        let quad = Quad::new(subject, property, value, GraphName::DefaultGraph);
        // As an earlier version stored it: a new statement's insert takes no such literal.
        let by_id = EncodedQuad {
            subject: tx.intern(quad.subject.as_ref().into()),
            predicate: tx.intern(quad.predicate.as_ref().into()),
            object: tx.intern(quad.object.as_ref()),
            graph: TermId::DEFAULT_GRAPH,
        };
        tx.insert_encoded(by_id);
    }
    tx.commit().unwrap();
    engine
}

/// Spec: a stored term is answered as stored. In `ORDER BY` a literal of a datatype with no
/// order of its own comes after the strings and the tagged strings, by datatype.
#[test]
fn a_stored_literal_is_answered_in_every_format_and_in_order() {
    let engine = engine();
    let snapshot = engine.snapshot();
    let query = SparqlParser::new()
        .parse_query("SELECT ?o WHERE { ?s <urn:p> ?o } ORDER BY ?o")
        .unwrap();
    let options = QueryOptions::default();
    let answer = |format: QueryResultsFormat| {
        let results = evaluate_query(&snapshot, &query, &options).unwrap();
        String::from_utf8(serialised(results, format)).unwrap()
    };
    let direct = |format: ResultsFormat| {
        let mut out = Vec::new();
        write_results(&snapshot, &query, &options, format, None, &mut out)
            .expect("written directly")
            .unwrap();
        String::from_utf8(out).unwrap()
    };
    let (tagged, directed) = (rdf::LANG_STRING.as_str(), rdf::DIR_LANG_STRING.as_str());
    let tsv = format!("?o\n\"x\"\n\"x\"@en\n\"x\"^^<{directed}>\n\"x\"^^<{tagged}>\n");
    assert_eq!(answer(QueryResultsFormat::Tsv), tsv);
    assert_eq!(direct(ResultsFormat::Tsv), tsv);
    let csv = "o\r\nx\r\nx\r\nx\r\nx\r\n";
    assert_eq!(answer(QueryResultsFormat::Csv), csv);
    assert_eq!(direct(ResultsFormat::Csv), csv);
    // JSON and XML name each datatype once, after the plain and the tagged value.
    let json = answer(QueryResultsFormat::Json);
    assert_eq!(direct(ResultsFormat::Json), json);
    for (document, member) in [
        (json, "\"datatype\":\""),
        (answer(QueryResultsFormat::Xml), "datatype=\""),
    ] {
        let datatypes: Vec<&str> = document
            .split(member)
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        assert_eq!(datatypes, [directed, tagged], "{document}");
    }
}

/// Spec: no constant names a stored `"x"^^rdf:langString` any more, `DELETE DATA`'s neither, so
/// a pattern with a filter on `DATATYPE` is how one is removed: it and nothing beside it.
#[test]
fn a_stored_literal_is_deleted_by_a_pattern() {
    let engine = engine();
    let datatype = rdf::LANG_STRING;
    let parser = SparqlParser::new();
    let constant = format!("DELETE DATA {{ <urn:s0> <urn:p> \"x\"^^{datatype} }}");
    assert!(parser.parse_update(&constant).is_err());
    let update = parser
        .parse_update(&format!(
            "DELETE {{ ?s ?p ?o }} WHERE {{ ?s ?p ?o \
             FILTER(DATATYPE(?o) = {datatype} && LANG(?o) = \"\") }}"
        ))
        .unwrap();
    let mut tx = engine.transaction();
    apply_update(&mut tx, &update, &UpdateOptions::default()).unwrap();
    tx.commit().unwrap();
    let query = parser
        .parse_query("SELECT ?s WHERE { ?s ?p ?o } ORDER BY ?s")
        .unwrap();
    let snapshot = engine.snapshot();
    let QueryResults::Solutions(solutions) =
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
    else {
        panic!("solutions")
    };
    let left: Vec<String> = solutions
        .map(|row| row.unwrap().get("s").unwrap().to_string())
        .collect();
    assert_eq!(left, ["<urn:s1>", "<urn:s2>", "<urn:s3>"]);
}

/// The engine's statements in N-Quads, sorted.
fn statements(engine: &Engine) -> Vec<String> {
    let snapshot = engine.snapshot();
    let mut statements: Vec<String> = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).unwrap().to_string())
        .collect();
    statements.sort_unstable();
    statements
}

/// Spec: a value an `INSERT` template takes from a stored literal is a new statement's, so the
/// one RDF doesn't have is written as the plain string, inside a triple term too; a tagged and a
/// plain string as they are. The `DELETE` template beside it names the stored one: a value moved
/// to another property leaves the old statement and loses none.
#[test]
fn an_update_writes_a_stored_literal_as_the_plain_string() {
    let values = |property: &str| {
        ["\"x\"", "\"x\"", "\"x\"", "\"x\"@en"]
            .iter()
            .enumerate()
            .map(|(i, value)| match property {
                "nested" => format!("<urn:s{i}> <urn:q> <<( <urn:s{i}> <urn:p> {value} )>>"),
                property => format!("<urn:s{i}> <urn:{property}> {value}"),
            })
            .collect::<Vec<_>>()
    };
    let before = statements(&engine());
    for (update, kept, new) in [
        (
            "INSERT { ?s <urn:q> ?o } WHERE { ?s <urn:p> ?o }",
            true,
            "q",
        ),
        (
            "DELETE { ?s <urn:p> ?o } INSERT { ?s <urn:q> ?o } WHERE { ?s <urn:p> ?o }",
            false,
            "q",
        ),
        (
            "DELETE { ?s <urn:p> ?o } INSERT { ?s <urn:p> ?o } WHERE { ?s <urn:p> ?o }",
            false,
            "p",
        ),
        (
            "INSERT { ?s <urn:q> <<( ?s <urn:p> ?o )>> } WHERE { ?s <urn:p> ?o }",
            true,
            "nested",
        ),
    ] {
        let engine = engine();
        let parsed = SparqlParser::new().parse_update(update).unwrap();
        let mut tx = engine.transaction();
        apply_update(&mut tx, &parsed, &UpdateOptions::default()).expect(update);
        tx.commit().unwrap();
        let mut expected = values(new);
        if kept {
            expected.extend(before.iter().cloned());
        }
        expected.sort_unstable();
        assert_eq!(statements(&engine), expected, "{update}");
    }
}

/// Spec: a `CONSTRUCT` template answers a stored literal as it is stored: it writes nothing.
#[test]
fn a_construct_answers_a_stored_literal_as_stored() {
    let engine = engine();
    let snapshot = engine.snapshot();
    let query = SparqlParser::new()
        .parse_query("CONSTRUCT { ?s <urn:p> ?o } WHERE { ?s <urn:p> ?o }")
        .unwrap();
    let QueryResults::Graph(triples) =
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
    else {
        panic!("a graph")
    };
    let mut answered: Vec<String> = triples.map(|triple| triple.unwrap().to_string()).collect();
    answered.sort_unstable();
    assert_eq!(answered, statements(&engine));
}

/// Spec: an update that copies a stored literal is asked for its right to the graph as any
/// other: refused where it may not write, with nothing written, and where it may, the plain
/// string is written.
#[test]
fn a_copied_literal_needs_the_graphs_right() {
    let writable = GraphAccess {
        patterns: GraphPatterns {
            graphs: vec!["urn:open".to_owned()],
            ..GraphPatterns::default()
        },
        ..GraphAccess::default()
    };
    let options = UpdateOptions {
        writable: Some(std::sync::Arc::new(writable)),
        ..UpdateOptions::default()
    };
    for (graph, writes) in [("urn:open", true), ("urn:closed", false)] {
        let engine = engine();
        let before = statements(&engine);
        let update = format!(
            "INSERT {{ GRAPH <{graph}> {{ ?s <urn:q> ?o }} }} WHERE {{ ?s <urn:p> ?o FILTER(?s = <urn:s0>) }}"
        );
        let update = SparqlParser::new().parse_update(&update).unwrap();
        let mut tx = engine.transaction();
        let outcome = apply_update(&mut tx, &update, &options);
        let refused = matches!(&outcome, Err(UpdateError::Forbidden(name)) if name.to_string() == format!("<{graph}>"));
        assert_eq!(
            (outcome.is_ok(), refused),
            (writes, !writes),
            "{graph}: {outcome:?}"
        );
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let query = format!("SELECT ?o WHERE {{ GRAPH <{graph}> {{ <urn:s0> <urn:q> ?o }} }}");
        let query = SparqlParser::new().parse_query(&query).unwrap();
        let written = evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap();
        let written = String::from_utf8(serialised(written, QueryResultsFormat::Tsv)).unwrap();
        let rows: Vec<&str> = written.lines().skip(1).collect();
        assert_eq!(rows, if writes { vec!["\"x\""] } else { vec![] }, "{graph}");
        if !writes {
            assert_eq!(statements(&engine), before, "{graph}");
        }
    }
}

/// Spec: a commit logs as deleted only statements the store held, so a store opened again from
/// its log is what it was, however its stored literals were changed: moved onto a plain string
/// that is there already (two statements become one), deleted, or not found by a `DELETE DATA`
/// of the plain string, which is another literal.
#[test]
fn a_store_whose_stored_literals_changed_opens_from_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let open = || Engine::open(dir.path(), EngineConfig::default()).unwrap();
    let mut held = statements(&filled(open()));
    for (update, left) in [
        ("DELETE DATA { <urn:s0> <urn:p> \"x\" }", 4),
        ("INSERT DATA { <urn:s0> <urn:p> \"x\" }", 5),
        (
            "DELETE { ?s ?p ?o } INSERT { ?s ?p ?o } WHERE { ?s ?p ?o }",
            4,
        ),
        ("DELETE WHERE { ?s ?p ?o }", 0),
        ("DELETE DATA { <urn:s0> <urn:p> \"x\" }", 0),
    ] {
        let engine = open();
        assert_eq!(statements(&engine), held, "opened before {update}");
        let parsed = SparqlParser::new().parse_update(update).unwrap();
        let mut tx = engine.transaction();
        apply_update(&mut tx, &parsed, &UpdateOptions::default()).expect(update);
        tx.commit().unwrap();
        held = statements(&engine);
        assert_eq!(held.len(), left, "{update}: {held:?}");
    }
    assert_eq!(statements(&open()), held, "opened at the end");
}
