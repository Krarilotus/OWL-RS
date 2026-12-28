//! Blank-node labels in RDF4J statement uploads (`http/rdf4j.rs`): within one payload a label
//! is one node, in every graph and `context` the payload reaches (RDF 1.1 Concepts: a blank
//! node label is scoped to its document); with `preserveNodeId=true` a label names the same
//! node across payloads (RDF4J's REST protocol, the `preserveNodeId` parameter of statement
//! uploads and transaction actions); without it each payload's labels are its own.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use tower::util::ServiceExt;

use crate::rdf4j_protocol_tests::{REPO, encode, send};
use crate::support::test_app;

const G1: &str = "<http://example.org/g1>";
const G2: &str = "<http://example.org/g2>";

/// The distinct blank subjects in the two test graphs, by SPARQL at the repository.
async fn blank_subjects(app: &Router) -> u64 {
    let query = "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { \
                 VALUES ?g { <http://example.org/g1> <http://example.org/g2> } \
                 GRAPH ?g { ?s ?p ?o } FILTER isBlank(?s) }";
    let (status, text) = send(
        app,
        Method::POST,
        REPO,
        Some("application/x-www-form-urlencoded"),
        Some("application/sparql-results+json"),
        &encode(&[("query", query)]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let results: serde_json::Value = serde_json::from_str(&text).unwrap();
    results["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("no count in {text}"))
        .parse()
        .unwrap()
}

/// `POST` or `PUT` of a Turtle payload to `/statements` with the given query pairs.
async fn upload(app: &Router, method: Method, pairs: &[(&str, &str)], body: &str) {
    let uri = format!("{REPO}/statements?{}", encode(pairs));
    let (status, text) = send(app, method, &uri, Some("text/turtle"), None, body).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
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

/// A transaction action with the given query pairs and Turtle body.
async fn act(app: &Router, tx: &str, pairs: &[(&str, &str)], body: &str) {
    let uri = format!("{tx}?{}", encode(pairs));
    let content_type = (!body.is_empty()).then_some("text/turtle");
    let (status, text) = send(app, Method::PUT, &uri, content_type, None, body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
}

/// Guard. One payload added to two `context`s: its one label is one node, in both graphs.
#[tokio::test]
async fn one_payload_in_two_contexts_keeps_one_node_per_label() {
    let app = test_app().unwrap();
    upload(
        &app,
        Method::POST,
        &[("context", G1), ("context", G2)],
        "_:b1 <http://example.org/name> \"Ada Example\" .",
    )
    .await;
    let n = blank_subjects(&app).await;
    println!("one payload, two contexts: {n} blank subjects");
    assert_eq!(n, 1, "one label in one payload is one node");

    // The statements themselves: one subject label, in each graph once.
    let (status, quads) = send(
        &app,
        Method::GET,
        &format!("{REPO}/statements"),
        None,
        Some("application/n-quads"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let subject_in = |graph: &str| {
        let lines: Vec<&str> = quads.lines().filter(|l| l.contains(graph)).collect();
        assert_eq!(lines.len(), 1, "{graph} in {quads}");
        lines[0].split_whitespace().next().unwrap().to_owned()
    };
    assert_eq!(subject_in(G1), subject_in(G2), "{quads}");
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
    for (content_type, body) in cases {
        let app = test_app().unwrap();
        let uri = format!("{REPO}/statements");
        let (status, text) = send(&app, Method::POST, &uri, Some(content_type), None, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{content_type}: {text}");
        let n = blank_subjects(&app).await;
        println!("{content_type}, one label in two graphs: {n} blank subjects");
        if n != 1 {
            failures.push(format!("{content_type}: expected 1, got {n}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Guard. A transaction's one `ADD` to two `context`s, committed: one node.
#[tokio::test]
async fn one_transaction_add_in_two_contexts_keeps_one_node_per_label() {
    let app = test_app().unwrap();
    let tx = begin(&app).await;
    act(
        &app,
        &tx,
        &[("action", "ADD"), ("context", G1), ("context", G2)],
        "_:b1 <http://example.org/name> \"Ada Example\" .",
    )
    .await;
    act(&app, &tx, &[("action", "COMMIT")], "").await;
    let n = blank_subjects(&app).await;
    println!("one transaction ADD, two contexts: {n} blank subjects");
    assert_eq!(n, 1, "one label in one payload is one node");
}

/// Two uploads (`POST`, then `PUT`) to two graphs with `preserveNodeId=true`, sharing a label:
/// one node.
#[tokio::test]
async fn preserved_label_names_one_node_across_two_uploads() {
    let mut failures = Vec::new();
    for method in [Method::POST, Method::PUT] {
        let app = test_app().unwrap();
        upload(
            &app,
            method.clone(),
            &[("preserveNodeId", "true"), ("context", G1)],
            "_:p1 <http://example.org/name> \"Ada Example\" .",
        )
        .await;
        upload(
            &app,
            method.clone(),
            &[("preserveNodeId", "true"), ("context", G2)],
            "_:p1 <http://example.org/age> \"3\" .",
        )
        .await;
        let n = blank_subjects(&app).await;
        println!("{method} twice, preserveNodeId=true: {n} blank subjects");
        if n != 1 {
            failures.push(format!("{method}: expected 1, got {n}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Two `ADD`s in one transaction with `preserveNodeId=true`, sharing a label, committed: one
/// node.
#[tokio::test]
async fn preserved_label_names_one_node_across_two_transaction_adds() {
    let app = test_app().unwrap();
    let tx = begin(&app).await;
    act(
        &app,
        &tx,
        &[
            ("preserveNodeId", "true"),
            ("action", "ADD"),
            ("context", G1),
        ],
        "_:p1 <http://example.org/name> \"Ada Example\" .",
    )
    .await;
    act(
        &app,
        &tx,
        &[
            ("preserveNodeId", "true"),
            ("action", "ADD"),
            ("context", G2),
        ],
        "_:p1 <http://example.org/age> \"3\" .",
    )
    .await;
    act(&app, &tx, &[("action", "COMMIT")], "").await;
    let n = blank_subjects(&app).await;
    println!("two transaction ADDs, preserveNodeId=true: {n} blank subjects");
    assert_eq!(
        n, 1,
        "a preserved label names the same node in both payloads"
    );
}

/// The label an answer shows for a stored blank node, sent back with `preserveNodeId=true`,
/// names that node: one node.
#[tokio::test]
async fn preserved_label_read_back_names_the_stored_node() {
    let app = test_app().unwrap();
    upload(
        &app,
        Method::POST,
        &[("context", G1)],
        "_:x <http://example.org/name> \"Ada Example\" .",
    )
    .await;
    let (status, text) = send(
        &app,
        Method::POST,
        REPO,
        Some("application/x-www-form-urlencoded"),
        Some("application/sparql-results+json"),
        &encode(&[(
            "query",
            "SELECT ?s WHERE { GRAPH <http://example.org/g1> { ?s <http://example.org/name> \"Ada Example\" } }",
        )]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let results: serde_json::Value = serde_json::from_str(&text).unwrap();
    let subject = &results["results"]["bindings"][0]["s"];
    assert_eq!(subject["type"], "bnode", "{text}");
    let label = subject["value"].as_str().unwrap();
    upload(
        &app,
        Method::POST,
        &[("preserveNodeId", "true"), ("context", G2)],
        &format!("_:{label} <http://example.org/age> \"3\" ."),
    )
    .await;
    let n = blank_subjects(&app).await;
    println!("label {label} read back, preserveNodeId=true: {n} blank subjects");
    assert_eq!(n, 1, "the label read back names the stored node");
}

/// Two `POST`s with `preserveNodeId=true`, `first` to one graph and `second` to the other, each
/// a content type and a body: the distinct blank subjects then.
async fn after_two_preserved(first: (&str, &str), second: (&str, &str)) -> u64 {
    let app = test_app().unwrap();
    for ((content_type, body), graph) in [(first, G1), (second, G2)] {
        let pairs = encode(&[("preserveNodeId", "true"), ("context", graph)]);
        let uri = format!("{REPO}/statements?{pairs}");
        let (status, text) = send(&app, Method::POST, &uri, Some(content_type), None, body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{content_type}: {text}");
    }
    blank_subjects(&app).await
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
            "text/turtle",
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
        let n = after_two_preserved((content_type, &name), (content_type, &age)).await;
        println!("{content_type}, no label, preserveNodeId=true: {n} blank subjects");
        if n != 2 {
            failures.push(format!("{content_type}: expected 2, got {n}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// With `preserveNodeId=true` a label names the store's node with that label
/// (docs/ops/http-api.md), whichever format sends it: a node Turtle named, named again by each.
#[tokio::test]
async fn a_preserved_label_names_one_node_in_every_format() {
    let turtle = "_:jane <http://example.org/name> \"x\" .";
    let xml = "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" \
               xmlns:e=\"http://example.org/\"><rdf:Description rdf:nodeID=\"jane\">\
               <e:age>3</e:age></rdf:Description></rdf:RDF>";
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
    ];
    let mut failures = Vec::new();
    for (content_type, body) in cases {
        let n = after_two_preserved(("text/turtle", turtle), (content_type, body)).await;
        println!("_:jane in Turtle, then {content_type}: {n} blank subjects");
        if n != 1 {
            failures.push(format!("{content_type}: expected 1, got {n}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Control. Two uploads (`POST`, then `PUT`) sharing a label without `preserveNodeId`: each
/// payload's label is its own node, two in all.
#[tokio::test]
async fn without_preserve_node_id_two_uploads_get_two_nodes() {
    let mut failures = Vec::new();
    for method in [Method::POST, Method::PUT] {
        let app = test_app().unwrap();
        upload(
            &app,
            method.clone(),
            &[("context", G1)],
            "_:p1 <http://example.org/name> \"Ada Example\" .",
        )
        .await;
        upload(
            &app,
            method.clone(),
            &[("context", G2)],
            "_:p1 <http://example.org/age> \"3\" .",
        )
        .await;
        let n = blank_subjects(&app).await;
        println!("{method} twice, no preserveNodeId: {n} blank subjects");
        if n != 2 {
            failures.push(format!("{method}: expected 2, got {n}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
