//! `rdf:langString` is a literal's datatype if and only if it has a language tag (RDF 1.1
//! Concepts §3.3), and `rdf:dirLangString` if and only if it has a tag and a base direction
//! (RDF 1.2 Concepts §3.3). So `"x"^^rdf:langString` is no literal: no reader takes one, over
//! every format there is, and no expression makes one.

use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term, Variable};
use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};
use nrese_sparql_results::{
    QueryResultsFormat, QueryResultsParser, QueryResultsSerializer, SliceQueryResultsParserOutput,
};
use nrese_sparql_syntax::SparqlParser;
use nrese_store::{StoreConfig, StoreService};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// The datatypes a literal has from its tag only, each with a stand-in of its length that is
/// any other datatype: a document written with the stand-in, its name then replaced, holds
/// the literal RDF doesn't have, whatever the format's syntax (Binary RDF counts bytes).
const LANGUAGE_DATATYPES: [(&str, &str); 2] = [
    ("langString", "langStrinX"),
    ("dirLangString", "dirLangStrinX"),
];

fn iri(text: &str) -> NamedNode {
    NamedNode::new(text).expect("an IRI")
}

fn typed(datatype: &str) -> Term {
    Literal::new_typed_literal("7", nrese_rdf::Datatype::new(iri(datatype)).unwrap()).into()
}

/// `document` with every `from` replaced by `to`, at least one, the lengths equal.
fn replaced(mut document: Vec<u8>, from: &str, to: &str) -> Vec<u8> {
    assert_eq!(from.len(), to.len());
    let places: Vec<usize> = (0..=document.len() - from.len())
        .filter(|&at| document[at..].starts_with(from.as_bytes()))
        .collect();
    assert!(!places.is_empty(), "the document names its datatype");
    for at in places {
        document[at..at + to.len()].copy_from_slice(to.as_bytes());
    }
    document
}

/// `cases`, each a reader and what is wrong with it, are none.
fn none_wrong(wrong: &[String]) {
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn no_rdf_format_reads_a_language_datatype_without_its_tag() {
    let quad = |datatype: &str| {
        Quad::new(
            iri("http://example.com/s"),
            iri("http://example.com/p"),
            typed(datatype),
            GraphName::DefaultGraph,
        )
    };
    let written = |format: RdfFormat, quad: &Quad| {
        let mut writer = RdfSerializer::from_format(format).for_writer(Vec::new());
        writer.serialize_quad(quad).expect("written");
        writer.finish().expect("finished")
    };
    let read = |format: RdfFormat, document: &[u8]| -> Result<Vec<Quad>, String> {
        RdfParser::from_format(format)
            .for_slice(document)
            .map(|quad| quad.map_err(|error| error.to_string()))
            .collect()
    };
    let mut wrong = Vec::new();
    for format in RdfFormat::ALL {
        // Any other datatype is read as written, and loads back as N-Triples.
        let integer = quad(INTEGER);
        let back = read(format, &written(format, &integer)).expect("an integer");
        assert_eq!(back, std::slice::from_ref(&integer), "{format}");
        let lines = written(RdfFormat::NTriples, &back[0]);
        assert_eq!(read(RdfFormat::NTriples, &lines), Ok(vec![integer]));
        for (name, stand_in) in LANGUAGE_DATATYPES {
            let other = quad(&format!("{RDF}{stand_in}"));
            let document = written(format, &other);
            assert_eq!(read(format, &document), Ok(vec![other]), "{format}");
            if let Ok(quads) = read(format, &replaced(document, stand_in, name)) {
                wrong.push(format!(
                    "{format} reads rdf:{name} without a tag: {quads:?}"
                ));
            }
        }
    }
    none_wrong(&wrong);
}

#[test]
fn no_results_format_reads_a_language_datatype_without_its_tag() {
    let written = |format: QueryResultsFormat, value: &Term| {
        let mut writer = QueryResultsSerializer::from_format(format)
            .serialize_solutions_to_writer(Vec::new(), vec![Variable::new_unchecked("x")])
            .expect("a head");
        writer
            .serialize_row(&[Some(value.as_ref())])
            .expect("a row");
        writer.finish().expect("finished")
    };
    let read = |format: QueryResultsFormat, document: &[u8]| -> Result<Vec<Term>, String> {
        let parser = QueryResultsParser::from_format(format);
        match parser.for_slice(document).map_err(|e| e.to_string())? {
            SliceQueryResultsParserOutput::Solutions(rows) => rows
                .map(|row| row.map(|row| row.get("x").expect("x").clone()))
                .map(|value| value.map_err(|e| e.to_string()))
                .collect(),
            SliceQueryResultsParserOutput::Boolean(_) => panic!("{format}: solutions"),
        }
    };
    let mut wrong = Vec::new();
    for format in QueryResultsFormat::ALL {
        if format == QueryResultsFormat::Csv {
            continue; // It holds no datatypes, and nothing reads it.
        }
        for (name, stand_in) in LANGUAGE_DATATYPES {
            let other = typed(&format!("{RDF}{stand_in}"));
            let document = written(format, &other);
            assert_eq!(read(format, &document), Ok(vec![other]), "{format}");
            if let Ok(values) = read(format, &replaced(document, stand_in, name)) {
                wrong.push(format!(
                    "{format} reads rdf:{name} without a tag: {values:?}"
                ));
            }
        }
    }
    none_wrong(&wrong);
}

/// The literal as a constant of a query and of an update, wherever one may stand.
#[test]
fn sparql_takes_no_constant_of_a_language_datatype_without_its_tag() {
    let query = |literal: &str| {
        [
            format!("SELECT * WHERE {{ ?s ?p {literal} }}"),
            format!("SELECT * WHERE {{ ?s ?p ?o FILTER(?o = {literal}) }}"),
            format!("SELECT * WHERE {{ VALUES ?o {{ {literal} }} }}"),
        ]
    };
    let update = |literal: &str| {
        [
            format!("INSERT DATA {{ <urn:s> <urn:p> {literal} }}"),
            format!("DELETE DATA {{ <urn:s> <urn:p> {literal} }}"),
            format!("INSERT {{ ?s <urn:p> {literal} }} WHERE {{ ?s ?p ?o }}"),
        ]
    };
    // Each text with whether it parses.
    let parsed = |datatype: &str| -> Vec<(String, bool)> {
        let literal = format!("\"7\"^^<{datatype}>");
        let queries = query(&literal).map(|text| {
            let parses = SparqlParser::new().parse_query(&text).is_ok();
            (text, parses)
        });
        let updates = update(&literal).map(|text| {
            let parses = SparqlParser::new().parse_update(&text).is_ok();
            (text, parses)
        });
        queries.into_iter().chain(updates).collect()
    };
    for (text, parses) in parsed(INTEGER) {
        assert!(parses, "{text}");
    }
    let wrong: Vec<String> = LANGUAGE_DATATYPES
        .iter()
        .flat_map(|(name, _)| parsed(&format!("{RDF}{name}")))
        .filter(|(_, parses)| *parses)
        .map(|(text, _)| format!("it parses: {text}"))
        .collect();
    none_wrong(&wrong);
}

/// `STRDT` makes the literal of a datatype known only as it runs: of a language datatype there
/// is none, an error (SPARQL 1.1 §17.4.2.4, §17.2), so the variable stays unbound.
#[test]
fn strdt_makes_no_literal_of_a_language_datatype() {
    let service = StoreService::new(StoreConfig::in_memory()).expect("store");
    let bound = |datatype: &str| -> String {
        let query = format!(
            "SELECT (BOUND(?made) AS ?bound) WHERE {{ \
               VALUES ?datatype {{ <{datatype}> }} BIND(STRDT(\"7\", ?datatype) AS ?made) }}"
        );
        let answer = service.execute_query_str(&query).expect("an answer");
        let answer: serde_json::Value = serde_json::from_slice(&answer.payload).expect("JSON");
        answer["results"]["bindings"][0]["bound"]["value"]
            .as_str()
            .expect("a boolean")
            .to_owned()
    };
    assert_eq!(bound(INTEGER), "true");
    let wrong: Vec<String> = LANGUAGE_DATATYPES
        .iter()
        .filter(|(name, _)| bound(&format!("{RDF}{name}")) != "false")
        .map(|(name, _)| format!("STRDT makes a literal of rdf:{name}"))
        .collect();
    none_wrong(&wrong);
}
