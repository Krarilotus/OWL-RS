//! What the RDF4J protocol's write paths admit: an update past the policy's update limit is
//! refused (413) through every path that takes one, not only `/dataset/update`; a payload
//! past the upload limit is refused before it is read; the repository of a graph-store write is
//! looked up before the body is taken in, shown here in four cases (a name that can't be
//! decoded, an unknown repository, an unavailable one, one deleted meanwhile); and a read inside
//! a transaction that can't see the transaction's changes (EXPLAIN) is refused rather than
//! answered about the committed data.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use tower::util::ServiceExt;

use crate::support::{
    body_text, store_dir, test_app_with_policy, test_app_with_store_config,
    test_state_with_store_config,
};
use nrese_reasoner::ReasonerConfig;
use nrese_server::build_app;
use nrese_server::policy::{PolicyConfig, RequestLimits};
use nrese_store::{ReadContext, StatementPattern, StoreConfig};

const REPO: &str = "/repositories/nrese";
const FORM: &str = "application/x-www-form-urlencoded";
const UPDATE: &str = "application/sparql-update";

/// An app whose update limit (64 bytes) is far below its upload limit (4 KiB).
fn app() -> Router {
    test_app_with_policy(PolicyConfig {
        limits: RequestLimits {
            max_update_bytes: 64,
            max_rdf_upload_bytes: 4096,
            ..RequestLimits::default()
        },
        ..PolicyConfig::default()
    })
    .expect("app")
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: String,
) -> (StatusCode, String) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    (status, body_text(response).await.expect("body"))
}

async fn size(app: &Router) -> String {
    send(
        app,
        Method::GET,
        &format!("{REPO}/size"),
        None,
        String::new(),
    )
    .await
    .1
}

/// An RDF4J transaction's URL.
async fn transaction(app: &Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{REPO}/transactions"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::CREATED);
    response.headers()[header::LOCATION]
        .to_str()
        .expect("location")
        .to_owned()
}

/// A session's path (`/api/v1/repositories/nrese/sessions/{id}`).
async fn session(app: &Router) -> String {
    let (status, text) = send(
        app,
        Method::POST,
        "/api/v1/repositories/nrese/sessions",
        None,
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let opened: serde_json::Value = serde_json::from_str(&text).expect("json");
    opened["path"].as_str().expect("path").to_owned()
}

/// A valid update of about 200 bytes: past the update limit, within the upload limit.
fn long_update() -> String {
    format!(
        "INSERT DATA {{ <http://example.com/{}> <http://example.com/p> 1 }}",
        "s".repeat(150)
    )
}

/// Every path that takes a SPARQL update refuses one past the update limit, and nothing of
/// it is applied. Every row is checked; the failures are reported together.
#[tokio::test]
async fn an_update_past_its_limit_is_refused_on_every_path() {
    let update = long_update();
    let form = serde_urlencoded::to_string([("update", update.as_str())]).expect("form");
    let mut wrong = Vec::new();
    for row in [
        "repository POST",
        "statements POST",
        "statements POST, form",
        "transaction UPDATE",
        "session update",
    ] {
        let app = app();
        let (status, text) = match row {
            "repository POST" => send(&app, Method::POST, REPO, Some(UPDATE), update.clone()).await,
            "statements POST" => {
                let uri = format!("{REPO}/statements");
                send(&app, Method::POST, &uri, Some(UPDATE), update.clone()).await
            }
            "statements POST, form" => {
                let uri = format!("{REPO}/statements");
                send(&app, Method::POST, &uri, Some(FORM), form.clone()).await
            }
            "transaction UPDATE" => {
                let uri = format!("{}?action=UPDATE", transaction(&app).await);
                send(&app, Method::PUT, &uri, Some(UPDATE), update.clone()).await
            }
            _ => {
                let uri = format!("{}/update", session(&app).await);
                send(&app, Method::POST, &uri, Some(UPDATE), update.clone()).await
            }
        };
        if status != StatusCode::PAYLOAD_TOO_LARGE {
            wrong.push(format!("{row}: {status} {text}"));
        }
        let held = size(&app).await;
        if held.trim() != "0" {
            wrong.push(format!("{row}: the store holds {held} statements"));
        }
    }
    // Guard (passes before the check too): a short update is applied.
    let app = app();
    let short = "INSERT DATA { <http://example.com/a> <http://example.com/p> 1 }".to_owned();
    let uri = format!("{REPO}/statements");
    let (status, text) = send(&app, Method::POST, &uri, Some(UPDATE), short).await;
    if status != StatusCode::NO_CONTENT || size(&app).await.trim() != "1" {
        wrong.push(format!("a short update: {status} {text}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A transaction's DELETE past the upload limit is refused as too large before its payload
/// is read: malformed, it is still 413, not a syntax error.
#[tokio::test]
async fn a_transaction_delete_past_the_upload_limit_is_refused_before_it_is_read() {
    let app = app();
    let uri = format!("{}?action=DELETE", transaction(&app).await);
    let payload = format!("<http://example.com/s> {} .\n", "x".repeat(8192));
    let (status, text) = send(
        &app,
        Method::PUT,
        &uri,
        Some("application/n-triples"),
        payload,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
}

/// A policy whose limits are 64 bytes each, and a Turtle document one byte past the server's
/// own bound on any body under it: three times the largest limit and 64 KiB.
fn past_every_limit() -> (PolicyConfig, String) {
    let policy = PolicyConfig {
        limits: RequestLimits {
            max_query_bytes: 64,
            max_update_bytes: 64,
            max_rdf_upload_bytes: 64,
            ..RequestLimits::default()
        },
        ..PolicyConfig::default()
    };
    (policy, "#".repeat(3 * 64 + 64 * 1024 + 1))
}

/// The graph store of a repository that doesn't exist answers 404 before it answers 413: also
/// for a body past the server's own bound, for which a repository that exists answers 413 (the
/// guard row).
#[tokio::test]
async fn a_graph_store_write_to_an_unknown_repository_answers_404_before_413() {
    let (policy, large) = past_every_limit();
    let app = test_app_with_policy(policy).expect("app");
    let turtle = Some("text/turtle");
    let mut answers = Vec::new();
    for method in [Method::PUT, Method::POST] {
        for repository in ["none", "nrese"] {
            let uri = format!("/repositories/{repository}/rdf-graphs/service?default");
            let (status, _) = send(&app, method.clone(), &uri, turtle, large.clone()).await;
            answers.push((method.clone(), repository, status));
        }
    }
    let (unknown, too_large) = (StatusCode::NOT_FOUND, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        answers,
        [
            (Method::PUT, "none", unknown),
            (Method::PUT, "nrese", too_large),
            (Method::POST, "none", unknown),
            (Method::POST, "nrese", too_large),
        ]
    );
}

/// The graph store of a repository that is known but can't serve (here its settings can't be
/// read at the start) answers 503 before it answers 413: for a body past the server's own
/// bound as for a small one.
#[tokio::test]
async fn a_graph_store_write_to_an_unavailable_repository_answers_503_before_413() {
    let dir = store_dir().expect("directory");
    let open = |policy| {
        let config = StoreConfig::on_disk(dir.path());
        test_app_with_store_config(config, policy, ReasonerConfig::default()).expect("app")
    };
    {
        let app = open(PolicyConfig::default());
        let (uri, json) = ("/api/v1/repositories/broken", Some("application/json"));
        let (status, text) = send(&app, Method::PUT, uri, json, "{}".to_owned()).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }
    let settings = dir.path().join("repositories/broken/repository.json");
    std::fs::write(settings, "not JSON").expect("settings");

    let (policy, large) = past_every_limit();
    let app = open(policy);
    let uri = "/repositories/broken/rdf-graphs/service?default";
    let mut wrong = Vec::new();
    for method in [Method::PUT, Method::POST] {
        for body in ["#", large.as_str()] {
            let turtle = Some("text/turtle");
            let (status, text) = send(&app, method.clone(), uri, turtle, body.to_owned()).await;
            if status != StatusCode::SERVICE_UNAVAILABLE || !text.contains("repository 'broken'") {
                wrong.push(format!("{method}, {} bytes: {status} {text}", body.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A graph-store write whose repository is deleted while its body arrives answers 503 with
/// `Retry-After`, as any write its repository no longer takes, and nothing of it is written.
/// The body's length is known and past what the authentication reads ahead (64 KiB), so the
/// body is first asked for once the request is with its handler; the repository is deleted
/// then, and only after that does the body come.
#[tokio::test]
async fn a_graph_store_write_to_a_repository_deleted_meanwhile_answers_503() {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .expect("state");
    let app = build_app(state.clone());
    let mut answers = Vec::new();
    for method in [Method::PUT, Method::POST] {
        let (uri, json) = ("/api/v1/repositories/gone", Some("application/json"));
        let (status, text) = send(&app, Method::PUT, uri, json, "{}".to_owned()).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let store = state.for_repository("gone").expect("repository").store();

        let data = format!("<urn:s> <urn:p> <urn:o> .\n{}", "#".repeat(64 * 1024));
        let length = data.len();
        let deleting = app.clone();
        let body = futures_util::stream::once(async move {
            let uri = "/repositories/gone";
            let (status, text) = send(&deleting, Method::DELETE, uri, None, String::new()).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
            Ok::<_, std::io::Error>(Bytes::from(data))
        });
        let request = Request::builder()
            .method(method.clone())
            .uri("/repositories/gone/rdf-graphs/service?default")
            .header(header::CONTENT_TYPE, "text/turtle")
            .header(header::CONTENT_LENGTH, length)
            .body(Body::from_stream(body))
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
        let everything = (ReadContext::all().infer(false), StatementPattern::default());
        let held = store.count(&everything.0, &everything.1).expect("count");
        answers.push((method, response.status(), retry_after, held));
    }
    let expected = [Method::PUT, Method::POST].map(|method| {
        let retry_after = Some(HeaderValue::from_static("1"));
        (method, StatusCode::SERVICE_UNAVAILABLE, retry_after, 0)
    });
    assert_eq!(answers, expected);
}

/// The graph store of a repository name that decodes to no text (`%FF`) answers 400 with the
/// server's own error document, whose `reasoner_reject` is null for a refusal that no
/// reasoner made; HEAD, without a body, has GET's `Content-Type` (RFC 9110 §9.3.2).
#[tokio::test]
async fn an_undecodable_repository_name_gets_the_servers_error_answer_from_the_graph_store() {
    let app = app();
    let methods = [
        Method::GET,
        Method::HEAD,
        Method::PUT,
        Method::POST,
        Method::DELETE,
    ];
    let mut answers = Vec::new();
    for method in methods.clone() {
        let request = Request::builder()
            .method(method.clone())
            .uri("/repositories/%FF/rdf-graphs/service?default")
            .header(header::CONTENT_TYPE, "text/turtle")
            .body(Body::empty())
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let status = response.status();
        let media = response.headers().get(header::CONTENT_TYPE).cloned();
        let text = body_text(response).await.expect("body");
        let document = serde_json::from_str::<serde_json::Value>(&text).ok();
        let reject = document.and_then(|d| d.get("reasoner_reject").cloned());
        answers.push((method, status, media, reject));
    }
    let expected = methods.map(|method| {
        let media = HeaderValue::from_static("application/problem+json");
        let reject = (method != Method::HEAD).then_some(serde_json::Value::Null);
        (method, StatusCode::BAD_REQUEST, Some(media), reject)
    });
    assert_eq!(answers, expected);
}

/// EXPLAIN inside a transaction (`explain=plan`, `explain=true`) would describe the
/// committed data, not the transaction's: it is refused. A plain query there sees the
/// transaction's changes (the guard row).
#[tokio::test]
async fn explain_inside_a_transaction_is_refused() {
    let app = app();
    let tx = transaction(&app).await;
    let (status, text) = send(
        &app,
        Method::PUT,
        &format!("{tx}?action=ADD"),
        Some("application/n-triples"),
        "<http://example.com/a> <http://example.com/p> \"1\" .\n".to_owned(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let query = "SELECT * WHERE { ?s ?p ?o }";
    let mut wrong = Vec::new();
    for explain in ["plan", "true"] {
        let pairs = [("action", "QUERY"), ("query", query), ("explain", explain)];
        let uri = format!(
            "{tx}?{}",
            serde_urlencoded::to_string(pairs).expect("query")
        );
        let (status, text) = send(&app, Method::PUT, &uri, None, String::new()).await;
        if status != StatusCode::BAD_REQUEST {
            wrong.push(format!("explain={explain}: {status} {text}"));
        }
    }
    let pairs = [("action", "QUERY"), ("query", query)];
    let uri = format!(
        "{tx}?{}",
        serde_urlencoded::to_string(pairs).expect("query")
    );
    let (status, text) = send(&app, Method::PUT, &uri, None, String::new()).await;
    if status != StatusCode::OK || !text.contains("http://example.com/a") {
        wrong.push(format!("a plain query: {status} {text}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
