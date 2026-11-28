use super::nrese_shacl::{Selection, Shapes, compile};
use nrese_engine::{Engine, EngineConfig, GraphSelector, Snapshot, TermId};
use nrese_rdf::{GraphNameRef, NamedNodeRef, QuadRef};
use nrese_rdf_io::{RdfFormat, RdfParser};

pub(super) const PREFIXES: &str = "@prefix ex: <http://example.com/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";
pub(super) const SHAPES_GRAPH: &str = "http://example.com/shapes";

pub(super) fn insert(engine: &Engine, turtle: &str, graph: Option<&str>) {
    let graph = graph.map(NamedNodeRef::new_unchecked);
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle)
        .for_slice(format!("{PREFIXES}{turtle}").as_bytes())
    {
        let quad = quad.expect("turtle");
        tx.insert(QuadRef::new(
            &quad.subject,
            &quad.predicate,
            &quad.object,
            graph.map_or(GraphNameRef::DefaultGraph, Into::into),
        ));
    }
    tx.commit().expect("commit");
}

/// An engine with `data` in the default graph and `shapes` in the shapes graph.
pub(super) fn engine(data: &str, shapes: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    insert(&engine, data, None);
    insert(&engine, shapes, Some(SHAPES_GRAPH));
    engine
}

pub(super) fn id(snapshot: &Snapshot, iri: &str) -> TermId {
    snapshot
        .lookup(NamedNodeRef::new_unchecked(iri).into())
        .unwrap_or_else(|| panic!("{iri} is unknown"))
}

pub(super) fn shapes_selection(snapshot: &Snapshot) -> Selection {
    Selection::asserted(GraphSelector::Exact(id(snapshot, SHAPES_GRAPH)))
}

pub(super) fn compiled(snapshot: &Snapshot) -> Shapes {
    compile(snapshot, shapes_selection(snapshot)).expect("shapes")
}

pub(super) const DEFAULT: Selection = Selection::of(GraphSelector::Exact(TermId::DEFAULT_GRAPH));

/// Shapes with a constraint component of `parameters` parameters, `values` values each on
/// shape ex:S (targeting ex:a), an ASK that every combination fails, and a message of
/// `message` bytes on ex:S: `values`^`parameters` results, each with that message.
pub(super) fn failing_component(parameters: usize, values: usize, message: usize) -> String {
    let declared: Vec<String> = (0..parameters)
        .map(|p| format!("[ sh:path ex:p{p} ]"))
        .collect();
    let given: Vec<String> = (0..parameters)
        .map(|p| {
            let values: Vec<String> = (0..values).map(|v| v.to_string()).collect();
            format!("ex:p{p} {}", values.join(" , "))
        })
        .collect();
    format!(
        "ex:C a sh:ConstraintComponent ; sh:parameter {} ;
           sh:validator [ a sh:SPARQLAskValidator ; sh:ask '''ASK {{ FILTER(false) }}''' ] .
         ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:message \"{}\" ; {} .",
        declared.join(" , "),
        "x".repeat(message),
        given.join(" ; ")
    )
}
