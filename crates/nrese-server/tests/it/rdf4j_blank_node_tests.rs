//! Blank-node labels in RDF4J statement uploads (`http/rdf4j.rs`): within one payload a label
//! is one node, in every graph and `context` the payload reaches (RDF 1.1 Concepts: a blank
//! node label is scoped to its document); with `preserveNodeId=true` a label names the same
//! node across payloads (RDF4J's REST protocol, the `preserveNodeId` parameter of statement
//! uploads and transaction actions); without it each payload's labels are its own.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad};
use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};
use nrese_reasoner::ReasonerConfig;
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use tower::util::ServiceExt;

use crate::rdf4j_protocol_tests::{REPO, encode, send};
use crate::support::{store_dir, test_app, test_app_with_store_config};

const G1: &str = "<http://example.org/g1>";
const G2: &str = "<http://example.org/g2>";
const TURTLE: &str = "text/turtle";
const BINARY: &str = "application/x-binary-rdf";
const JSON: Option<&str> = Some("application/sparql-results+json");
const NAME: &str = "_:p1 <http://example.org/name> \"Ada Example\" .";
const AGE: &str = "_:p1 <http://example.org/age> \"3\" .";

/// The rows of a SPARQL results document in JSON.
fn rows(text: &str) -> Vec<serde_json::Value> {
    let results: serde_json::Value = serde_json::from_str(text).unwrap();
    results["results"]["bindings"].as_array().unwrap().clone()
}

/// Whether the one statement in the first test graph and the one in the second are about one
/// blank node, by SPARQL at the repository.
async fn one_node(app: &Router) -> bool {
    let query = format!("SELECT ?a ?b {{ GRAPH {G1} {{ ?a ?p ?x }} GRAPH {G2} {{ ?b ?q ?y }} }}");
    let form = Some("application/x-www-form-urlencoded");
    let body = encode(&[("query", query.as_str())]);
    let (status, text) = send(app, Method::POST, REPO, form, JSON, &body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let rows = rows(&text);
    assert_eq!(rows.len(), 1, "a statement in each graph: {text}");
    let (a, b) = (&rows[0]["a"], &rows[0]["b"]);
    assert!(a["type"] == "bnode" && b["type"] == "bnode", "{text}");
    a["value"] == b["value"]
}

/// `body` of a content type to `/statements` with the given query pairs.
async fn upload(app: &Router, method: &Method, pairs: &[(&str, &str)], body: (&str, &str)) {
    let uri = format!("{REPO}/statements?{}", encode(pairs));
    let (status, text) = send(app, method.clone(), &uri, Some(body.0), None, body.1).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}: {text}");
}

/// Two `POST`s with `preserveNodeId=true`, `first` to one graph and `second` to the other, each
/// a content type and a body.
async fn two_preserved(first: (&str, &str), second: (&str, &str)) -> Router {
    let app = test_app().unwrap();
    for (body, graph) in [(first, G1), (second, G2)] {
        let pairs = [("preserveNodeId", "true"), ("context", graph)];
        upload(&app, &Method::POST, &pairs, body).await;
    }
    app
}

/// A new transaction's location.
async fn begin(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{REPO}/transactions"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned()
}

/// A transaction action with the given query pairs and Turtle body: its answer.
async fn act(app: &Router, tx: &str, pairs: &[(&str, &str)], body: &str) -> String {
    let uri = format!("{tx}?{}", encode(pairs));
    let content_type = (!body.is_empty()).then_some(TURTLE);
    let (status, text) = send(app, Method::PUT, &uri, content_type, JSON, body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    text
}

/// A Binary RDF document of statements about nodes labelled as given, whatever the label: each a
/// label, a property's local name and a graph. The documents here are all ASCII.
fn binary(statements: &[(&str, &str, Option<&str>)]) -> String {
    let mut writer = RdfSerializer::from_format(RdfFormat::BinaryRdf).for_writer(Vec::new());
    for (label, property, graph) in statements {
        let graph = graph.map_or(GraphName::DefaultGraph, |graph| {
            NamedNode::new_unchecked(graph.trim_matches(['<', '>'])).into()
        });
        let quad = Quad::new(
            BlankNode::new_unchecked(*label),
            NamedNode::new_unchecked(format!("http://example.org/{property}")),
            Literal::new_simple_literal("x"),
            graph,
        );
        writer.serialize_quad(&quad).unwrap();
    }
    String::from_utf8(writer.finish().unwrap()).unwrap()
}

/// Guard. One payload added to two `context`s: its one label is one node, in both graphs.
#[tokio::test]
async fn one_payload_in_two_contexts_keeps_one_node_per_label() {
    let app = test_app().unwrap();
    let pairs = [("context", G1), ("context", G2)];
    upload(&app, &Method::POST, &pairs, (TURTLE, NAME)).await;
    assert!(one_node(&app).await, "one label in one payload is one node");
}

/// Guard. A quad payload (TriG, N-Quads) that uses one label in two graphs: one node.
#[tokio::test]
async fn one_quad_payload_keeps_one_node_per_label_across_its_graphs() {
    let cases = [
        (
            "application/trig",
            "<http://example.org/g1> { _:b1 <http://example.org/name> \"Ada Example\" }\n\
             <http://example.org/g2> { _:b1 <http://example.org/age> \"3\" }\n",
        ),
        (
            "application/n-quads",
            "_:b1 <http://example.org/name> \"Ada Example\" <http://example.org/g1> .\n\
             _:b1 <http://example.org/age> \"3\" <http://example.org/g2> .\n",
        ),
    ];
    let mut failures = Vec::new();
    for body in cases {
        let app = test_app().unwrap();
        upload(&app, &Method::POST, &[], body).await;
        if !one_node(&app).await {
            failures.push(body.0);
        }
    }
    assert!(failures.is_empty(), "two nodes: {failures:#?}");
}

/// Guard. A transaction's one `ADD` to two `context`s, committed: one node.
#[tokio::test]
async fn one_transaction_add_in_two_contexts_keeps_one_node_per_label() {
    let app = test_app().unwrap();
    let tx = begin(&app).await;
    let pairs = [("action", "ADD"), ("context", G1), ("context", G2)];
    act(&app, &tx, &pairs, NAME).await;
    act(&app, &tx, &[("action", "COMMIT")], "").await;
    assert!(one_node(&app).await, "one label in one payload is one node");
}

/// Two uploads (`POST`, then `PUT`) to two graphs with `preserveNodeId=true`, sharing a label:
/// both statements are about one node.
#[tokio::test]
async fn preserved_label_names_one_node_across_two_uploads() {
    let mut failures = Vec::new();
    for method in [Method::POST, Method::PUT] {
        let app = test_app().unwrap();
        for (graph, body) in [(G1, NAME), (G2, AGE)] {
            let pairs = [("preserveNodeId", "true"), ("context", graph)];
            upload(&app, &method, &pairs, (TURTLE, body)).await;
        }
        if !one_node(&app).await {
            failures.push(method);
        }
    }
    assert!(failures.is_empty(), "two nodes: {failures:#?}");
}

/// Two `ADD`s in one transaction with `preserveNodeId=true`, sharing a label, committed: both
/// statements are about one node.
#[tokio::test]
async fn preserved_label_names_one_node_across_two_transaction_adds() {
    let app = test_app().unwrap();
    let tx = begin(&app).await;
    for (graph, body) in [(G1, NAME), (G2, AGE)] {
        let pairs = [
            ("preserveNodeId", "true"),
            ("action", "ADD"),
            ("context", graph),
        ];
        act(&app, &tx, &pairs, body).await;
    }
    act(&app, &tx, &[("action", "COMMIT")], "").await;
    assert!(one_node(&app).await, "a preserved label names one node");
}

/// Spec (docs/ops/http-api.md): a blank node's label "stays the same once committed: across later
/// commits, restarts …", and a payload's kept label is the store's. So a label sent with
/// `preserveNodeId=true` is what a read inside the transaction shows, a read after its commit,
/// and one after the store is opened again.
#[tokio::test]
async fn a_preserved_label_is_the_same_in_its_transaction_after_it_and_after_a_restart() {
    let dir = store_dir().unwrap();
    let open = || {
        let store = StoreConfig::on_disk(dir.path());
        test_app_with_store_config(store, PolicyConfig::default(), ReasonerConfig::default())
            .unwrap()
    };
    let query = ("query", "SELECT ?s { ?s <http://example.org/name> ?o }");
    let label = |text: &str| rows(text)[0]["s"]["value"].as_str().unwrap().to_owned();
    let app = open();
    let tx = begin(&app).await;
    let add = [("preserveNodeId", "true"), ("action", "ADD")];
    act(&app, &tx, &add, NAME).await;
    let mut seen = vec![label(
        &act(&app, &tx, &[("action", "QUERY"), query], "").await,
    )];
    act(&app, &tx, &[("action", "COMMIT")], "").await;
    let uri = format!("{REPO}?{}", encode(&[query]));
    seen.push(label(
        &send(&app, Method::GET, &uri, None, JSON, "").await.1,
    ));
    drop(app);
    seen.push(label(
        &send(&open(), Method::GET, &uri, None, JSON, "").await.1,
    ));
    assert_eq!(seen, ["p1"; 3], "pending, committed, reopened");
}

/// The label an answer shows for a stored blank node, sent back with `preserveNodeId=true`,
/// names that node: both statements are about it.
#[tokio::test]
async fn preserved_label_read_back_names_the_stored_node() {
    let app = test_app().unwrap();
    upload(&app, &Method::POST, &[("context", G1)], (TURTLE, NAME)).await;
    let query = format!("SELECT ?s {{ GRAPH {G1} {{ ?s ?p ?o }} }}");
    let uri = format!("{REPO}?{}", encode(&[("query", query.as_str())]));
    let (status, text) = send(&app, Method::GET, &uri, None, JSON, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let label = rows(&text)[0]["s"]["value"].as_str().unwrap().to_owned();
    let age = AGE.replace("p1", &label);
    let pairs = [("preserveNodeId", "true"), ("context", G2)];
    upload(&app, &Method::POST, &pairs, (TURTLE, &age)).await;
    assert!(one_node(&app).await, "{label} names the stored node");
}

/// A node its payload gives no label is that payload's own (RDF 1.1 Turtle §2.6: `[]` allocates
/// a fresh blank node; JSON-LD 1.1 §3.3: a node object without `@id` is a blank node), so with
/// `preserveNodeId=true`, which keeps labels, two payloads that name none hold two nodes.
#[tokio::test]
async fn nodes_without_a_label_stay_apart_across_preserved_uploads() {
    let xml = |property: &str| {
        format!(
            "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
             xmlns:e=\"http://example.org/\"><rdf:Description><e:{property}>x</e:{property}>\
             </rdf:Description></rdf:RDF>"
        )
    };
    let cases = [
        (
            TURTLE,
            "[] <http://example.org/name> \"x\" .".to_owned(),
            "[] <http://example.org/age> \"x\" .".to_owned(),
        ),
        ("application/rdf+xml", xml("name"), xml("age")),
        (
            "application/ld+json",
            "{\"http://example.org/name\": \"x\"}".to_owned(),
            "{\"http://example.org/age\": \"x\"}".to_owned(),
        ),
    ];
    let mut failures = Vec::new();
    for (content_type, name, age) in cases {
        let app = two_preserved((content_type, &name), (content_type, &age)).await;
        if one_node(&app).await {
            failures.push(content_type);
        }
    }
    assert!(failures.is_empty(), "one node: {failures:#?}");
}

/// With `preserveNodeId=true` a label names the store's node with that label
/// (docs/ops/http-api.md), whichever format sends it: a node Turtle named, named again by each.
#[tokio::test]
async fn a_preserved_label_names_one_node_in_every_format() {
    let turtle = "_:jane <http://example.org/name> \"x\" .";
    let xml = "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
               xmlns:e=\"http://example.org/\"><rdf:Description rdf:nodeID=\"jane\">\
               <e:age>3</e:age></rdf:Description></rdf:RDF>";
    let binary = binary(&[("jane", "age", None)]);
    let cases = [
        (
            "application/n-triples",
            "_:jane <http://example.org/age> \"3\" .\n",
        ),
        ("application/rdf+xml", xml),
        (
            "application/ld+json",
            "{\"@id\": \"_:jane\", \"http://example.org/age\": \"3\"}",
        ),
        (BINARY, binary.as_str()),
    ];
    let mut failures = Vec::new();
    for body in cases {
        if !one_node(&two_preserved((TURTLE, turtle), body).await).await {
            failures.push(body.0);
        }
    }
    assert!(failures.is_empty(), "two nodes: {failures:#?}");
}

/// Spec (docs/ops/http-api.md): "a label N-Triples can't write … names a node within its payload
/// only". Binary RDF takes any string, here `a.`, which N-Triples can't end with: used twice in
/// one payload it is one node, in two payloads two, and what the store then exports as N-Quads
/// reads back as the same two statements.
#[tokio::test]
async fn a_label_only_binary_rdf_can_write_names_a_node_of_its_payload() {
    let once = test_app().unwrap();
    let both = binary(&[("a.", "name", Some(G1)), ("a.", "age", Some(G2))]);
    let preserve = [("preserveNodeId", "true")];
    upload(&once, &Method::POST, &preserve, (BINARY, &both)).await;
    let (name, age) = (
        binary(&[("a.", "name", None)]),
        binary(&[("a.", "age", None)]),
    );
    let twice = two_preserved((BINARY, &name), (BINARY, &age)).await;
    for (app, one, payloads) in [(once, true, "one payload"), (twice, false, "two payloads")] {
        assert_eq!(one_node(&app).await, one, "{payloads}");
        let uri = format!("{REPO}/statements");
        let quads = Some("application/n-quads");
        let (_, export) = send(&app, Method::GET, &uri, None, quads, "").await;
        let parser = RdfParser::from_format(RdfFormat::NQuads);
        let read: Result<Vec<Quad>, _> = parser.for_slice(export.as_bytes()).collect();
        let read = read.unwrap_or_else(|error| panic!("{payloads}: {error} in {export}"));
        assert_eq!(read.len(), 2, "{payloads}: {export}");
        assert_eq!(read[0].subject == read[1].subject, one, "{export}");
    }
}

/// Control. Two uploads (`POST`, then `PUT`) sharing a label without `preserveNodeId`: each
/// payload's label is its own node, two in all.
#[tokio::test]
async fn without_preserve_node_id_two_uploads_get_two_nodes() {
    let mut failures = Vec::new();
    for method in [Method::POST, Method::PUT] {
        let app = test_app().unwrap();
        for (graph, body) in [(G1, NAME), (G2, AGE)] {
            upload(&app, &method, &[("context", graph)], (TURTLE, body)).await;
        }
        if one_node(&app).await {
            failures.push(method);
        }
    }
    assert!(failures.is_empty(), "one node: {failures:#?}");
}
