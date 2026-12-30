//! Values outside the OWL 2 datatype map. The data domain holds the map's values and may hold
//! more (*OWL 2 Direct Semantics* §2.2), so `¬M`, where `M` is every datatype of the map, may
//! have as many values as a model needs. What follows from "it has none" is no answer: not a
//! refused write, not an empty class, not a row, a type, an entailment or an explanation.

use nrese_rdf::{NamedNode, TermRef};
use nrese_store::dl::entailment::Entailed;
use nrese_store::{MutationError, MutationPipeline, ReadScope, RejectKind};

use super::entailment::turtle;
use super::{PREFIXES, insert, pipeline};

const NOT_M: &str = "[ a rdfs:Datatype ; owl:datatypeComplementOf [ a rdfs:Datatype ; \
    owl:unionOf ( owl:real xsd:float xsd:double \
    <http://www.w3.org/1999/02/22-rdf-syntax-ns#PlainLiteral> xsd:boolean xsd:hexBinary \
    xsd:base64Binary xsd:anyURI xsd:dateTime \
    <http://www.w3.org/1999/02/22-rdf-syntax-ns#XMLLiteral> ) ] ]";

/// `:K` and `:B` are classes, `:d` a data property, and `:a` is a `:K` with `more`.
fn of_k(axiom: &str, more: &str) -> String {
    format!(
        ":B a owl:Class . :d a owl:DatatypeProperty . :a a owl:NamedIndividual , :K {more} . \
         :K a owl:Class ; rdfs:subClassOf {axiom} ."
    )
}

fn some(n: u32, range: &str) -> String {
    format!(
        "[ a owl:Restriction ; owl:onProperty :d ; owl:onDataRange {range} ; \
         owl:minQualifiedCardinality \"{n}\"^^xsd:nonNegativeInteger ]"
    )
}

fn or_b(class: &str) -> String {
    format!("[ a owl:Class ; owl:unionOf ( :B {class} ) ]")
}

fn members_of_b(dl: &MutationPipeline) -> usize {
    let query = format!("{PREFIXES}SELECT ?x {{ ?x a :B }}");
    let result = dl.store().execute_query_str(&query).expect("a read");
    let json: serde_json::Value = serde_json::from_slice(&result.payload).expect("json");
    json["results"]["bindings"].as_array().expect("rows").len()
}

/// What `dl` wrongly takes for certain of `:a` and `:K`, over every kind of answer: `:a` is no
/// certain `:B`, which is decided, and `:K` can have members.
fn wrong_answers(dl: &MutationPipeline) -> Vec<String> {
    let store = dl.store();
    let mut wrong = Vec::new();
    let rows = members_of_b(dl);
    if rows != 0 {
        wrong.push(format!("a read gives {rows} members of B"));
    }
    let classes = store.classify(&ReadScope::All).expect("classification");
    if !classes.subsumptions.is_empty() || !classes.unsatisfiable.is_empty() {
        wrong.push(format!(
            "classification: {:?}, empty {:?}",
            classes.subsumptions, classes.unsatisfiable
        ));
    }
    let types = store.realise(&ReadScope::All).expect("realisation").types;
    if types
        .iter()
        .any(|(_, of)| of.iter().any(|c| c.ends_with("/B")))
    {
        wrong.push(format!("realisation: {types:?}"));
    }
    let entailed = store.entails_dl(&turtle(":a a :B .")).expect("an answer");
    if entailed.answer != Entailed::No {
        wrong.push(format!("entails_dl: {:?}", entailed.answer));
    }
    let [a, is, b] = [
        "http://example.com/a",
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "http://example.com/B",
    ]
    .map(NamedNode::new_unchecked);
    let statement: [TermRef<'_>; 3] = [a.as_ref().into(), is.as_ref().into(), b.as_ref().into()];
    let explained = store.explain_dl(&ReadScope::All, statement);
    if !matches!(explained, Ok(None)) {
        wrong.push(format!("an explanation: {explained:?}"));
    }
    wrong
}

/// - Every member of `K` needs one `d` value, or two different ones, in `¬M`: the write is
///   accepted, the data are consistent, and `K` isn't empty.
/// - Every `K` is a `B` or needs such values: nobody is a `B` for certain.
#[test]
fn nothing_follows_from_a_value_outside_the_map_being_impossible() {
    let mut wrong = Vec::new();
    for (name, data) in [
        ("one", of_k(&some(1, NOT_M), "")),
        ("two", of_k(&some(2, NOT_M), "")),
        ("B or one", of_k(&or_b(&some(1, NOT_M)), "")),
        ("B or two", of_k(&or_b(&some(2, NOT_M)), "")),
    ] {
        let dl = pipeline();
        match insert(&dl, &data) {
            Ok(_) => wrong.extend(wrong_answers(&dl).iter().map(|w| format!("{name}: {w}"))),
            Err(refused) => wrong.push(format!("{name}: {refused}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Where a value of the map is asked for, the map decides as before: `xsd:integer` and `¬M` have
/// no common value, the one value of a functional property isn't `1` and in `¬M`, `xsd:boolean`
/// has two values and not three, and `rdfs:Literal` leaves none out. A value in an undefined
/// datatype and not in it is none, though a value outside the map beside it is there.
#[test]
fn a_value_no_domain_has_is_still_refused() {
    let both = format!("[ a rdfs:Datatype ; owl:intersectionOf ( xsd:integer {NOT_M} ) ]");
    let none = "[ a rdfs:Datatype ; owl:datatypeComplementOf rdfs:Literal ]";
    let mut wrong = Vec::new();
    let one = format!(
        "{} :d a owl:FunctionalProperty .",
        of_k(&some(1, NOT_M), "; :d 1")
    );
    let undefined = "[ a rdfs:Datatype ; owl:intersectionOf ( :T \
        [ a rdfs:Datatype ; owl:datatypeComplementOf :T ] ) ]";
    let beside = format!(
        "{} :T a rdfs:Datatype . :e a owl:DatatypeProperty . :K rdfs:subClassOf \
         [ a owl:Restriction ; owl:onProperty :e ; owl:someValuesFrom {NOT_M} ] .",
        of_k(&some(1, undefined), "")
    );
    for (name, data) in [
        ("in :T and not, beside one outside", beside),
        ("an integer outside the map", of_k(&some(1, &both), "")),
        ("one value, 1 and outside the map", one),
        ("a third boolean", of_k(&some(3, "xsd:boolean"), "")),
        ("no literal at all", of_k(&some(1, none), "")),
    ] {
        let told = insert(&pipeline(), &data);
        let refused =
            matches!(&told, Err(MutationError::Rejected(r)) if r.kind == RejectKind::Inconsistent);
        if !refused {
            wrong.push(format!("{name}: {told:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
