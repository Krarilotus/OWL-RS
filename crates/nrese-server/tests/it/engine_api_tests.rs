//! The engine API (ADR-0007): every capability of the default repository's `/dataset/…`
//! routes reaches every repository under `/api/v1/repositories/{id}/…`, by the same
//! handlers, and each repository keeps its own data.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use tower::util::ServiceExt;

use crate::support::held_service::{HANG, HeldEndpoint};
use crate::support::{body_text, test_app_with_store, test_app_with_store_config};
use nrese_reasoner::ReasonerConfig;
use nrese_server::policy::{PolicyConfig, RequestTimeouts};
use nrese_store::{StoreConfig, StoreService};

pub(crate) async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT, "application/sparql-results+json, */*;q=0.1");
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    (status, body_text(response).await.unwrap())
}

const COUNT: &str = "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }";

/// Spec: versioned mutation, rebuild and import routes under the default QL
/// policy publish without assessment work, even when imports use a worker.
#[cfg(feature = "fault-points")]
#[tokio::test]
async fn ql_assessment_off_versioned_routes_skip_work() {
    if std::env::var_os("NRESE_TEST_REQUIRE_SKIPPED_QL").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "engine_api_tests::ql_assessment_off_versioned_routes_skip_work",
            ])
            .env("NRESE_TEST_REQUIRE_SKIPPED_QL", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }

    let files = tempfile::tempdir().unwrap();
    std::fs::write(files.path().join("input.nt"), "<urn:a> <urn:p> <urn:b> .\n").unwrap();
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig {
            import_directory: Some(files.path().to_owned()),
            ..PolicyConfig::default()
        },
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Ql),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let json = Some("application/json");
    for (suffix, body, expected) in [
        (
            "/data?default",
            "<urn:x> a <urn:C> .",
            StatusCode::NO_CONTENT,
        ),
        (
            "/data?default",
            "<urn:y> a <urn:C> .",
            StatusCode::NO_CONTENT,
        ),
        ("/import", "<urn:s> a <urn:C> .", StatusCode::OK),
        ("/reasoning/rematerialise", "", StatusCode::OK),
    ] {
        let (status, result) = send(
            &app,
            Method::POST,
            &format!("{base}{suffix}"),
            Some("text/turtle"),
            body,
        )
        .await;
        assert_eq!(status, expected, "{suffix}: {result}");
        if status == StatusCode::OK {
            let report: serde_json::Value = serde_json::from_str(&result).unwrap();
            let reasoning = report.get("reasoning").unwrap_or(&report);
            assert_eq!(
                reasoning["consistency"]["verdict"], "not-assessed",
                "{report}"
            );
        }
    }
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("{base}/import/files"),
        json,
        r#"{"files":["input.nt"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let job: serde_json::Value = serde_json::from_str(&body).unwrap();
    let report = finished(&app, job["path"].as_str().unwrap()).await;
    assert_eq!(report["state"], "done", "{report}");
    assert_eq!(
        report["report"]["reasoning"]["consistency"]["verdict"], "not-assessed",
        "{report}"
    );
    for patch in [
        r#"{"ql_rewriting":"off"}"#,
        r#"{"reasoning":"rdfs"}"#,
        r#"{"reasoning":"owl2-ql"}"#,
    ] {
        let (status, body) = send(&app, Method::PATCH, base, json, patch).await;
        assert_eq!(status, StatusCode::OK, "{patch}: {body}");
    }
    let (status, body) = send(
        &app,
        Method::PATCH,
        base,
        json,
        r#"{"ql_consistency":"on"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, _) = send(&app, Method::GET, "/readyz", None, "").await;
    assert_eq!(status, StatusCode::OK);
}

/// Spec: the OWL 2 QL consistency basis applies to the actual query, its
/// trace and its plan. Asserted-only answers still carry their own status.
#[tokio::test]
async fn ql_consistency_is_shared_by_the_query_plan_and_trace() {
    use nrese_store::QlConsistency::{Off, On};

    for (setting, label) in [(Off, "sound-only"), (On, "complete")] {
        let app = test_app_with_store_config(
            StoreConfig::in_memory().with_ql_consistency(setting),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Ql),
        )
        .unwrap();
        let (status, body) = send(
            &app,
            Method::POST,
            "/dataset/update",
            Some("application/sparql-update"),
            "INSERT DATA { <urn:x> a <urn:A> . <urn:A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:B> }",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        for suffix in ["", "?explain=plan", "?explain=true", "?infer=false"] {
            let response = app
                .clone()
                .oneshot(
                    Request::post(format!("/dataset/query{suffix}"))
                        .header(header::CONTENT_TYPE, "application/sparql-query")
                        .body(Body::from("ASK { <urn:x> a <urn:B> }"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{suffix}");
            let completeness = response.headers()["nrese-completeness"]
                .to_str()
                .unwrap()
                .to_owned();
            let content = body_text(response).await.unwrap();
            let result: serde_json::Value = serde_json::from_str(&content).unwrap();
            if suffix == "?infer=false" {
                assert_eq!(completeness, "complete");
                assert_eq!(result["boolean"], false);
            } else {
                assert_eq!(completeness.split(';').next(), Some(label), "{suffix}");
                assert_eq!(
                    completeness.contains("consistency-not-assessed"),
                    setting == Off,
                    "{suffix}"
                );
                if suffix.is_empty() {
                    assert_eq!(result["boolean"], true);
                } else {
                    assert_eq!(result["completeness"]["status"], label, "{suffix}");
                }
            }
        }
    }
}

fn count_of(json: &str) -> u64 {
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    value["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn every_capability_reaches_every_repository() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    // Unknown repositories are absent on every route.
    let (status, _) = send(
        &app,
        Method::GET,
        "/api/v1/repositories/second/info",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        &app,
        Method::PUT,
        "/repositories/second",
        Some("text/turtle"),
        "",
    )
    .await;
    assert!(status.is_success(), "{status}");

    let base = "/api/v1/repositories/second";
    let update = "PREFIX ex: <http://example.com/>
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
        INSERT DATA { ex:a rdfs:label \"Windmill of Sanssouci\" . ex:a a ex:Mill .
                      GRAPH ex:g { ex:b ex:p ex:c } }";
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/update"),
        Some("application/sparql-update"),
        update,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    // The query endpoint and the combined endpoint of that repository see it; the default
    // repository doesn't.
    for path in ["query", "sparql"] {
        let (status, text) = send(
            &app,
            Method::POST,
            &format!("{base}/{path}"),
            Some("application/sparql-query"),
            COUNT,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        assert_eq!(count_of(&text), 2, "{path}");
    }
    let (_, text) = send(
        &app,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-query"),
        COUNT,
    )
    .await;
    assert_eq!(count_of(&text), 0, "the default repository stays empty");
    // The default repository is reachable by its id too.
    let (status, text) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/query",
        Some("application/sparql-query"),
        COUNT,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(count_of(&text), 0);

    // Graph Store: the named graph, then a new one.
    let (status, text) = send(
        &app,
        Method::GET,
        &format!("{base}/data?graph=http%3A%2F%2Fexample.com%2Fg"),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("http://example.com/b"), "{text}");
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("{base}/data?graph=http%3A%2F%2Fexample.com%2Fh"),
        Some("text/turtle"),
        "<http://example.com/x> <http://example.com/p> 1 .",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Search, SHACL, classification, information and the service description.
    let (status, text) = send(
        &app,
        Method::GET,
        &format!("{base}/autocomplete?q=windm"),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("http://example.com/a"), "{text}");
    let shapes = "@prefix sh: <http://www.w3.org/ns/shacl#> . @prefix ex: <http://example.com/> .
        ex:S a sh:NodeShape ; sh:targetClass ex:Mill ;
             sh:property [ sh:path ex:built ; sh:minCount 1 ] .";
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/shacl"),
        Some("text/turtle"),
        shapes,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        text.contains("false") || text.contains("Violation"),
        "{text}"
    );
    for path in [
        "classification",
        "info",
        "summary",
        "reasoning",
        "service-description",
    ] {
        let (status, text) = send(&app, Method::GET, &format!("{base}/{path}"), None, "").await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
    }
    // A backup of that repository holds its statements.
    let (status, text) = send(&app, Method::GET, &format!("{base}/backup"), None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("Windmill of Sanssouci"), "{text}");
}

/// Spec: a request reaches the repository its path names, and the default one only where the
/// route names none (docs/adr/0007-one-engine-api.md). `%FF` decodes to no UTF-8 text, so it
/// names no repository: 400, with nothing read or written.
#[tokio::test]
async fn an_undecodable_repository_name_never_reaches_the_default_repository() {
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let turtle = Some("text/turtle");
    let put = async |uri: &str, object: &str| {
        let body = format!("<urn:s> <urn:p> <urn:{object}> .");
        send(&app, Method::PUT, uri, turtle, &body).await.0
    };
    let holds = async |object: &str| {
        let ask = format!("ASK {{ <urn:s> <urn:p> <urn:{object}> }}");
        let query = Some("application/sparql-query");
        let (_, text) = send(&app, Method::POST, "/dataset/query", query, &ask).await;
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        answer["boolean"].as_bool().unwrap()
    };
    // The route without a name is the default repository's.
    let stored = put("/dataset/data?default", "kept").await;
    assert_eq!(stored, StatusCode::NO_CONTENT);
    assert!(holds("kept").await);

    let undecodable = "/api/v1/repositories/%FF/data?default";
    let (read, answer) = send(&app, Method::GET, undecodable, None, "").await;
    assert!(!answer.contains("urn:kept"), "{read}: {answer}");
    let written = put(undecodable, "other").await;
    let refused = StatusCode::BAD_REQUEST;
    assert_eq!(
        (read, written, holds("kept").await, holds("other").await),
        (refused, refused, true, false),
        "(GET, PUT, the statement stored before, the one sent to the undecodable name)"
    );
}

#[tokio::test]
async fn repositories_and_namespaces_in_json() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let (status, _) = send(
        &app,
        Method::PUT,
        "/repositories/second",
        Some("text/turtle"),
        "",
    )
    .await;
    assert!(status.is_success());
    let (status, text) = send(&app, Method::GET, "/api/v1/repositories", None, "").await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&text).unwrap();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["nrese", "second"]);
    let base = "/api/v1/repositories/second/namespaces";
    let (status, _) = send(
        &app,
        Method::PUT,
        &format!("{base}/ex"),
        None,
        "http://example.com/",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, text) = send(&app, Method::GET, base, None, "").await;
    let map: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(map["ex"], "http://example.com/");
    assert_eq!(map["rdf"], "http://www.w3.org/1999/02/22-rdf-syntax-ns#");
    // The same prefixes through RDF4J; the default repository's are its own.
    let (_, text) = send(
        &app,
        Method::GET,
        "/repositories/second/namespaces/ex",
        None,
        "",
    )
    .await;
    assert_eq!(text.trim(), "http://example.com/");
    let (_, text) = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese/namespaces",
        None,
        "",
    )
    .await;
    assert!(!text.contains("example.com"), "{text}");
    let (status, _) = send(&app, Method::DELETE, &format!("{base}/ex"), None, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&app, Method::DELETE, &format!("{base}/ex"), None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn repositories_are_created_and_removed_in_json() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/third";
    let json = Some("application/json");
    let settings = r#"{"title": "Third", "reasoning": "rdfs"}"#;
    let (status, text) = send(&app, Method::PUT, base, json, settings).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, text) = send(&app, Method::PUT, base, json, settings).await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(text.contains("problems/conflict"), "{text}");
    let (status, text) = send(&app, Method::GET, base, None, "").await;
    assert_eq!(status, StatusCode::OK);
    let view: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(view["title"], "Third");
    assert_eq!(view["reasoning"], "rdfs");
    assert_eq!(view["settings"]["reasoning"], "rdfs");
    // It reasons by its own settings.
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("{base}/update"),
        Some("application/sparql-update"),
        "PREFIX ex: <http://example.com/> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { ex:C rdfs:subClassOf ex:D . ex:x a ex:C }",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, text) = send(
        &app,
        Method::GET,
        &format!(
            "{base}/query?query={}",
            urlencoding("ASK { <http://example.com/x> a <http://example.com/D> }")
        ),
        None,
        "",
    )
    .await;
    assert!(text.contains("true"), "{text}");
    // Settings that name no reasoning mode are refused.
    let (status, _) = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/fourth",
        json,
        r#"{"reasoning": "owl-full"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(&app, Method::DELETE, base, None, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&app, Method::GET, base, None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(&app, Method::DELETE, "/api/v1/repositories/nrese", None, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

fn urlencoding(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn sessions_collect_writes_and_commit_them_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let (status, text) = send(&app, Method::POST, &format!("{base}/sessions"), None, "").await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let opened: serde_json::Value = serde_json::from_str(&text).unwrap();
    let session = opened["path"].as_str().unwrap().to_owned();
    assert!(opened["idle_seconds"].as_u64().unwrap() > 0);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("{session}/update"),
        Some("application/sparql-update"),
        "INSERT DATA { <http://example.com/a> <http://example.com/p> 1 }",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("{session}/data?graph=http%3A%2F%2Fexample.com%2Fg"),
        Some("text/turtle"),
        "<http://example.com/b> <http://example.com/p> 2 .",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let all = "SELECT (COUNT(*) AS ?n) WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{session}/query"),
        Some("application/sparql-query"),
        all,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(count_of(&text), 2, "the session sees its writes");
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        all,
    )
    .await;
    assert_eq!(count_of(&text), 0, "nothing committed yet");
    let (status, _) = send(&app, Method::POST, &format!("{session}/commit"), None, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        all,
    )
    .await;
    assert_eq!(count_of(&text), 2, "committed as one");
    // A committed session is closed.
    let (status, _) = send(&app, Method::DELETE, &session, None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(&app, Method::POST, &format!("{session}/commit"), None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn explanations_through_the_engine_api() {
    let app = crate::support::test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Rdfs),
    )
    .unwrap();
    let (status, _) = send(
        &app,
        Method::POST,
        "/dataset/update",
        Some("application/sparql-update"),
        "PREFIX ex: <http://example.com/> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { ex:a a ex:C . ex:C rdfs:subClassOf ex:D }",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let explain = |object: &str| {
        format!(
            "/api/v1/repositories/nrese/explain?subj=%3Chttp%3A%2F%2Fexample.com%2Fa%3E\
             &pred=%3Chttp%3A%2F%2Fwww.w3.org%2F1999%2F02%2F22-rdf-syntax-ns%23type%3E\
             &obj=%3Chttp%3A%2F%2Fexample.com%2F{object}%3E"
        )
    };
    let (status, text) = send(&app, Method::GET, &explain("D"), None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    // Each of the two bodies has the form the description gives it.
    let described = |body| {
        crate::support::body_is_as_described("get", "/api/v1/repositories/{id}/explain", body)
    };
    assert!(described(&body), "{text}");
    let steps = body["steps"].as_array().unwrap();
    assert_eq!(steps[0]["origin"], "inferred");
    assert_eq!(
        steps[0]["rule"], "rdfs9",
        "the RDFS name of the subclass rule"
    );
    assert_eq!(steps[0]["premises"].as_array().unwrap().len(), 2);
    let (status, _) = send(&app, Method::GET, &explain("X"), None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Justifications: the two asserted statements, as one set, checked.
    let justify = |mode: &str| format!("{}&justifications={mode}", explain("D"));
    let (status, text) = send(&app, Method::GET, &justify("all"), None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(described(&body), "{text}");
    assert_eq!(body["mode"], "all");
    assert_eq!(body["complete"], true);
    assert_eq!(body["verified"], true);
    let sets = body["justifications"].as_array().unwrap();
    assert_eq!(sets.len(), 1, "{text}");
    assert_eq!(sets[0].as_array().unwrap().len(), 2, "{text}");
    assert!(
        sets[0]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["origin"] == "asserted")
    );
    let (status, text) = send(&app, Method::GET, &justify("core"), None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(described(&body), "{text}");
    assert_eq!(body["statements"].as_array().unwrap().len(), 2, "{text}");
    assert!(body.get("verified").is_none());
    let (status, text) = send(
        &app,
        Method::GET,
        &format!("{}&k=2", justify("top-k")),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _) = send(
        &app,
        Method::GET,
        &format!("{}&k=0", justify("top-k")),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(&app, Method::GET, &justify("some"), None, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn imports_load_documents_and_reason_over_them() {
    let app = crate::support::test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Rdfs),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let turtle = "@prefix ex: <http://example.com/> . @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        ex:a a ex:C . ex:b a ex:C . ex:C rdfs:subClassOf ex:D .";
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import"),
        Some("text/turtle"),
        turtle,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["inserted"], 3);
    assert!(
        report["reasoning"]["inferred"].as_u64().unwrap() >= 2,
        "{text}"
    );
    let ds = "SELECT (COUNT(*) AS ?n) WHERE { ?x a <http://example.com/D> }";
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        ds,
    )
    .await;
    assert_eq!(count_of(&text), 2, "the import was reasoned over");
    // Into a named graph; then replacing everything; a broken document (its bad
    // statement quarantined, by the older flag too).
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import?graph=http%3A%2F%2Fexample.com%2Fg"),
        Some("application/n-triples"),
        "<http://example.com/x> <http://example.com/p> \"1\" .\n",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let named = "SELECT (COUNT(*) AS ?n) WHERE { GRAPH <http://example.com/g> { ?s ?p ?o } }";
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        named,
    )
    .await;
    assert_eq!(count_of(&text), 1);
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import?replace=true&skip_errors=true"),
        Some("application/n-triples"),
        "<http://example.com/y> <http://example.com/p> \"2\" .\nthis is not a statement\n",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["skipped"], 1, "{text}");
    assert_eq!(report["quarantined"], 1, "{text}");
    assert_eq!(report["quarantined_at_least"], true, "{text}");
    assert_eq!(report["quarantined_records"], 1, "{text}");
    assert_eq!(report["examples"][0]["line"], 2, "{text}");
    let all = "SELECT (COUNT(*) AS ?n) WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } FILTER(?p != <http://www.w3.org/1999/02/22-rdf-syntax-ns#type>) }";
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        all,
    )
    .await;
    assert!(count_of(&text) >= 1);
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        ds,
    )
    .await;
    assert_eq!(
        count_of(&text),
        0,
        "replaced: the old statements and their inferences are gone"
    );
    // By default its bad statements are quarantined; strict, a broken document is
    // refused.
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import"),
        Some("application/n-triples"),
        "not rdf\n",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["quarantined"], 1, "{text}");
    assert!(report["load"].is_string(), "{text}");
    for strict in ["invalid=strict", "strict=true"] {
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("{base}/import?{strict}"),
            Some("application/n-triples"),
            "not rdf\n",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("{base}/import?invalid=skip"),
        Some("application/n-triples"),
        "<http://example.com/z> <http://example.com/p> \"3\" .\n",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Rematerialising on demand.
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/reasoning/rematerialise"),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["ruleset"],
        "rdfs"
    );
}

#[tokio::test]
async fn graphs_are_listed_with_their_sizes() {
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let (status, _) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/update",
        Some("application/sparql-update"),
        "INSERT DATA { <urn:a> <urn:p> 1 . GRAPH <urn:g:2> { <urn:a> <urn:p> 1 , 2 } \
         GRAPH <urn:g:1> { <urn:b> <urn:p> 3 } }",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, text) = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese/graphs",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let graphs: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        graphs,
        serde_json::json!([
            { "statements": 1 },
            { "graph": "urn:g:1", "statements": 1 },
            { "graph": "urn:g:2", "statements": 2 },
        ])
    );
}

/// A query in flight is listed with its text; cancelling it stops it, and its client gets
/// the cancellation's answer (408) instead of results. SILENT doesn't change that: a call
/// cancelled with its query is the query's cancellation, not an endpoint's failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_queries_are_listed_and_cancelled() {
    for service in ["SERVICE", "SERVICE SILENT"] {
        cancel_held(service).await;
    }
}

async fn cancel_held(service: &str) {
    // A query held in a SERVICE call that never answers, under a deadline (an hour) this
    // test never reaches: only the cancellation can stop it.
    let endpoint = HeldEndpoint::bind().await.unwrap();
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    store.set_service_client(endpoint.client().unwrap());
    let policy = PolicyConfig {
        timeouts: RequestTimeouts {
            query: std::time::Duration::from_secs(3_600),
            ..RequestTimeouts::default()
        },
        ..PolicyConfig::default()
    };
    let app = test_app_with_store(store, policy, ReasonerConfig::default()).unwrap();
    let held = format!(
        "SELECT * WHERE {{ {service} <{}> {{ ?s ?p ?o }} }}",
        endpoint.url()
    );
    let mut running = {
        let app = app.clone();
        tokio::spawn(async move {
            send(
                &app,
                Method::POST,
                "/api/v1/repositories/nrese/query",
                Some("application/sparql-query"),
                &held,
            )
            .await
        })
    };
    // Registered before it is evaluated: listed once its SERVICE call has connected.
    let call = endpoint.call(&mut running).await.unwrap();
    let (_, text) = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese/queries",
        None,
        "",
    )
    .await;
    let list: serde_json::Value = serde_json::from_str(&text).unwrap();
    let [query] = list.as_array().unwrap().as_slice() else {
        panic!("one running query: {list}");
    };
    assert!(query["query"].as_str().unwrap().contains(endpoint.url()));
    assert_eq!(query["origin"], "roles: anonymous");
    let id = query["id"].as_u64().expect("an id");
    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/api/v1/repositories/nrese/queries/{id}"),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = tokio::time::timeout(HANG, running)
        .await
        .expect("the cancelled query stops")
        .unwrap();
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{service}");
    call.closed().await.unwrap();
    let (_, text) = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese/queries",
        None,
        "",
    )
    .await;
    assert_eq!(text.trim(), "[]");
    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/api/v1/repositories/nrese/queries/{id}"),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A repository's reasoning changes at once through `PATCH`: the inferences are
/// recomputed under the new rules, writes go on, and the default repository's change is
/// kept in the data directory.
#[tokio::test]
async fn repository_settings_change_at_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let json = Some("application/json");
    for base in ["/api/v1/repositories/r2", "/api/v1/repositories/nrese"] {
        if base.ends_with("r2") {
            let (status, text) = send(
                &app,
                Method::PUT,
                base,
                json,
                r#"{"reasoning": "disabled"}"#,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{text}");
        } else {
            let (status, text) = send(
                &app,
                Method::PATCH,
                base,
                json,
                r#"{"reasoning": "disabled"}"#,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{text}");
        }
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("{base}/update"),
            Some("application/sparql-update"),
            "INSERT DATA { <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> . \
             <urn:x> a <urn:C> }",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let ask = format!(
            "{base}/query?query={}",
            urlencoding("ASK { <urn:x> a <urn:D> }")
        );
        let (_, text) = send(&app, Method::GET, &ask, None, "").await;
        assert!(text.contains("false"), "{base}: {text}");
        let (status, text) = send(
            &app,
            Method::PATCH,
            base,
            json,
            r#"{"reasoning": "rdfs", "title": "With RDFS"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let view: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(view["reasoning"], "rdfs", "{text}");
        assert_eq!(view["title"], "With RDFS");
        let (_, text) = send(&app, Method::GET, &ask, None, "").await;
        assert!(text.contains("true"), "{base}: {text}");
        // Writes go on under the new rules.
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("{base}/update"),
            Some("application/sparql-update"),
            "INSERT DATA { <urn:y> a <urn:C> }",
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, text) = send(
            &app,
            Method::GET,
            &format!(
                "{base}/query?query={}",
                urlencoding("ASK { <urn:y> a <urn:D> }")
            ),
            None,
            "",
        )
        .await;
        assert!(text.contains("true"), "{base}: {text}");
        let (status, _) = send(&app, Method::PATCH, base, json, r#"{"reasoning": "bogus"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    // The default repository's settings are kept in the data directory.
    let stored = std::fs::read_to_string(dir.path().join("repository.json")).unwrap();
    assert!(stored.contains("rdfs"), "{stored}");
}

/// The repository list gives the default repository the title its settings hold, as its own
/// read does: after a change of its title, and after a restart on the same data directory.
#[tokio::test]
async fn the_repository_list_gives_the_default_repository_its_changed_title() {
    let dir = tempfile::tempdir().unwrap();
    let app = || {
        test_app_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            ReasonerConfig::default(),
        )
        .unwrap()
    };
    // The default repository's title in the list and in its own read.
    async fn titles(app: &Router) -> (serde_json::Value, serde_json::Value) {
        let (status, text) = send(app, Method::GET, "/api/v1/repositories", None, "").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let list: serde_json::Value = serde_json::from_str(&text).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == "nrese")
            .unwrap_or_else(|| panic!("no default repository in {text}"))["title"]
            .clone();
        let (status, text) = send(app, Method::GET, "/api/v1/repositories/nrese", None, "").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let own: serde_json::Value = serde_json::from_str(&text).unwrap();
        (listed, own["title"].clone())
    }
    {
        let app = app();
        let (status, text) = send(
            &app,
            Method::PATCH,
            "/api/v1/repositories/nrese",
            Some("application/json"),
            r#"{"title": "Renamed"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(titles(&app).await, ("Renamed".into(), "Renamed".into()));
    }
    let app = app();
    assert_eq!(titles(&app).await, ("Renamed".into(), "Renamed".into()));
}

/// Waits for job `path` to end; its last state.
async fn finished(app: &Router, path: &str) -> serde_json::Value {
    for _ in 0..500 {
        let (status, text) = send(app, Method::GET, path, None, "").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let job: serde_json::Value = serde_json::from_str(&text).unwrap();
        if job["state"] != "running" {
            return job;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the job didn't end");
}

const MIXED_UPLOAD: &str =
    "<urn:a> <urn:p> \"one\" .\nthis is not a statement\n_:b <urn:p> \"two\" .\n";
const INVALID_UPLOAD: &str = "this is not a statement\n";
const UNPUBLISHED_QUARANTINE_FAILURE: &str = "the load published nothing. The quarantine record couldn't be kept: simulated failure. It's safe to send it again once the cause is resolved.";

fn import_with_quarantine_failure() -> (Router, std::sync::Arc<StoreService>) {
    let state = crate::support::test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let store = state.store();
    store.quarantine().fail_next_commit();
    (crate::support::build_app(state), store)
}

#[tokio::test]
async fn quarantine_commit_failure_sync_import_names_published_revision() {
    let (app, store) = import_with_quarantine_failure();
    let revision = store.current_revision() + 1;
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import",
        Some("application/n-triples"),
        MIXED_UPLOAD,
    )
    .await;
    assert!(
        status == StatusCode::INTERNAL_SERVER_ERROR
            && body.contains(&format!(
                "the load completed at published revision {revision}. Its quarantine record couldn't be kept: simulated failure. Don't send it again."
            )),
        "{status}: {body}"
    );
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/query",
        Some("application/sparql-query"),
        "ASK { <urn:a> <urn:p> \"one\" . ?b <urn:p> \"two\" . FILTER(isBlank(?b)) }",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap()["boolean"],
        true
    );
}

#[tokio::test]
async fn quarantine_commit_failure_async_import_completes_with_warning() {
    let (app, store) = import_with_quarantine_failure();
    let revision = store.current_revision() + 1;
    let (_, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import?async=true",
        Some("application/n-triples"),
        MIXED_UPLOAD,
    )
    .await;
    let started: serde_json::Value = serde_json::from_str(&body).unwrap();
    let job = finished(&app, started["path"].as_str().expect(&body)).await;
    assert_eq!(job["state"], "done", "{job}");
    assert_eq!(
        job["report"]["warning"],
        "the quarantine record couldn't be kept: simulated failure. Don't send it again.",
        "{job}"
    );
    assert_eq!(job["report"]["revision"], revision, "{job}");
}

#[tokio::test]
async fn published_answer_followup_only_reports_actual_publications() {
    let (app, store) = import_with_quarantine_failure();
    let initial_revision = store.current_revision();
    let upload = INVALID_UPLOAD;
    let path = "/api/v1/repositories/nrese/import";
    eprintln!("POST {path}\nContent-Type: application/n-triples\n\n{upload}");
    let (status, body) = send(
        &app,
        Method::POST,
        path,
        Some("application/n-triples"),
        upload,
    )
    .await;
    eprintln!("{status}: {body}");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let problem: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(problem["detail"], UNPUBLISHED_QUARANTINE_FAILURE, "{body}");
    assert_eq!(store.current_revision(), initial_revision);

    let seed = "<urn:a> <urn:p> \"one\" .\n";
    eprintln!("POST {path}\nContent-Type: application/n-triples\n\n{seed}");
    let (status, body) = send(
        &app,
        Method::POST,
        path,
        Some("application/n-triples"),
        seed,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = store.current_revision() + 1;
    store.quarantine().fail_next_commit();
    let path = "/api/v1/repositories/nrese/import?replace=true";
    eprintln!("POST {path}\nContent-Type: application/n-triples\n\n{upload}");
    let (status, body) = send(
        &app,
        Method::POST,
        path,
        Some("application/n-triples"),
        upload,
    )
    .await;
    eprintln!("{status}: {body}");
    assert!(
        status == StatusCode::INTERNAL_SERVER_ERROR
            && body.contains(&format!(
                "the load completed at published revision {revision}."
            )),
        "{status}: {body}"
    );
    assert_eq!(store.current_revision(), revision);
}

#[tokio::test]
async fn quarantine_commit_failure_without_publication_fails_import_job() {
    let (app, store) = import_with_quarantine_failure();
    let initial_revision = store.current_revision();
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import?async=true",
        Some("application/n-triples"),
        INVALID_UPLOAD,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let started: serde_json::Value = serde_json::from_str(&body).unwrap();
    let job = finished(&app, started["path"].as_str().expect(&body)).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["error"], UNPUBLISHED_QUARANTINE_FAILURE, "{job}");
    assert_eq!(store.current_revision(), initial_revision);
}

#[tokio::test]
async fn quarantine_failure_in_server_file_import_says_load_again() {
    let files = tempfile::tempdir().unwrap();
    std::fs::write(files.path().join("invalid.nt"), INVALID_UPLOAD).unwrap();
    let state = crate::support::test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig {
            import_directory: Some(files.path().to_path_buf()),
            ..PolicyConfig::default()
        },
        ReasonerConfig::default(),
    )
    .unwrap();
    state.store().quarantine().fail_next_commit();
    let app = crate::support::build_app(state);
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import/files",
        Some("application/json"),
        r#"{"files":["invalid.nt"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let started: serde_json::Value = serde_json::from_str(&body).unwrap();
    let job = finished(&app, started["path"].as_str().expect(&body)).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(
        job["error"],
        "the load published nothing. The quarantine record couldn't be kept: simulated failure. It's safe to load it again once the cause is resolved.",
        "{job}"
    );
}

/// A server on a store on disk in `dir`, `fail` setting up its quarantine's next failures.
fn import_on_disk(
    dir: &std::path::Path,
    fail: impl FnOnce(&StoreService),
) -> (Router, std::sync::Arc<StoreService>) {
    let state = crate::support::test_state_with_store_config(
        StoreConfig::on_disk(dir),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let store = state.store();
    fail(&store);
    (crate::support::build_app(state), store)
}

/// The load of the one record the store's quarantine lists.
fn listed_load(store: &StoreService) -> String {
    let listed = store
        .quarantine()
        .list(&nrese_store::QuarantineFilter::default())
        .unwrap();
    assert_eq!(listed.len(), 1, "{listed:#?}");
    listed[0].statement.load.clone()
}

/// An upload that published nothing, whose quarantine file was placed but couldn't be made
/// durable or taken back: 500, naming the load whose record is listed, and saying when
/// sending the document again is safe.
#[tokio::test]
async fn kept_quarantine_without_publication_says_when_to_send_again() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = import_on_disk(dir.path(), |store| {
        store.quarantine().fail_next_placement_sync();
        store.quarantine().fail_next_record_removal();
    });
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import",
        Some("application/n-triples"),
        INVALID_UPLOAD,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let problem: serde_json::Value = serde_json::from_str(&body).unwrap();
    let detail = problem["detail"].as_str().expect(&body);
    let load = listed_load(&store);
    assert_eq!(
        detail,
        format!(
            "the load published nothing. The quarantine record couldn't be kept: the quarantine's directory sync failed (a test's). This load's quarantine may have been kept as quarantine/load-{load}.jsonl in the server's data directory. If that file is there, don't send it again. If it isn't, sending it again is safe. If the server restarts before you send it again, check again."
        )
    );
}

/// What `work` returns, and what it logged, its blocking tasks included. Each thread that runs
/// those calls `on_thread` first.
fn with_its_log<T>(
    on_thread: impl Fn() + Send + Sync + 'static,
    work: impl Future<Output = T>,
) -> (T, String) {
    use std::io::{Read, Seek};

    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(log.try_clone().unwrap())
            .finish(),
    );
    // While a process has a single subscriber, a line that another test's thread logs first
    // is switched off for every thread. With a second one it stays on.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    let logging = tracing::dispatcher::set_default(&subscriber);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(move || {
            std::mem::forget(tracing::dispatcher::set_default(&subscriber));
            on_thread();
        })
        .build()
        .unwrap();
    let answer = runtime.block_on(work);
    // Waits for the blocking tasks, which may log after they answered.
    drop(runtime);
    drop(logging);
    log.rewind().unwrap();
    let mut logged = String::new();
    log.read_to_string(&mut logged).unwrap();
    (answer, logged)
}

/// Spec (docs/ops/http-api.md, status 500): the server's log has the error. An import that
/// panics in the server: the log names the panic and the repository once, and the answer gives
/// only the advice.
#[test]
fn an_import_that_panics_logs_the_panic() {
    let dir = tempfile::tempdir().unwrap();
    let ((status, body), logged) = with_its_log(|| {}, async {
        let (app, _) = import_on_disk(dir.path(), |store| {
            store.panic_next_bulk_load(nrese_store::LoadPanic::BeforeRead);
        });
        send(
            &app,
            Method::POST,
            "/api/v1/repositories/nrese/import",
            Some("application/n-triples"),
            MIXED_UPLOAD,
        )
        .await
    });

    let panic = "simulated failure in a bulk load at BeforeRead";
    let errors = logged.lines().filter(|line| line.contains("ERROR"));
    let named = errors
        .filter(|line| line.contains(panic) && line.contains("repository=nrese"))
        .count();
    assert_eq!(named, 1, "{status}: {body}\n{logged}");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let problem: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        problem["detail"],
        "whether it was applied is unknown: read the data before sending it again",
        "{body}"
    );
    assert!(!body.contains(panic), "{body}");
}

/// Spec (docs/ops/http-api.md, status 500): the server's log has the error. An upload whose
/// unreadable line can't be recorded, a file standing where the quarantine's directory
/// belongs, puts nothing in: one line of the log names that cause, and so does the answer.
#[test]
fn an_import_the_server_cannot_finish_logs_its_cause() {
    let dir = tempfile::tempdir().unwrap();
    let ((status, body), logged) = with_its_log(|| {}, async {
        let (app, _) = import_on_disk(dir.path(), |_| {});
        std::fs::write(dir.path().join("quarantine"), "").unwrap();
        send(
            &app,
            Method::POST,
            "/api/v1/repositories/nrese/import",
            Some("application/n-triples"),
            MIXED_UPLOAD,
        )
        .await
    });

    let cause = "quarantine is not a directory";
    let errors = logged.lines().filter(|line| line.contains("ERROR"));
    let named = errors.filter(|line| line.contains(cause)).count();
    assert_eq!(named, 1, "{status}: {body}\n{logged}");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains(cause), "{body}");
}

/// Spec (docs/ops/http-api.md, status 500): the server's log has the error. An update whose
/// commit can't be made durable, then a Graph Store write the store refuses because of it: the
/// log names each cause once. Whether the first is in isn't known: its answer gives only the
/// advice, and the log its repository. The second is refused before it begins: its answer says why.
#[test]
fn a_write_that_fails_in_its_commit_logs_its_cause() {
    let dir = tempfile::tempdir().unwrap();
    // A store found in place, not made: its first commit syncs the log's directory.
    drop(StoreService::new(StoreConfig::on_disk(dir.path())).unwrap());
    let wal = dir.path().join("wal");
    // The threads that run the writes can't sync that directory.
    let unsynced = move || {
        nrese_engine::fault_points::fail_dir_sync_of(Some((
            wal.as_path(),
            std::io::ErrorKind::Other,
        )));
    };
    let (answers, logged) = with_its_log(unsynced, async {
        let app = test_app_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Disabled),
        )
        .unwrap();
        let update = send(
            &app,
            Method::POST,
            "/dataset/update",
            Some("application/sparql-update"),
            "INSERT DATA { <urn:ex:s> <urn:ex:p> <urn:ex:o> }",
        )
        .await;
        let graph = send(
            &app,
            Method::PUT,
            "/dataset/data?graph=urn:ex:g",
            Some("application/n-triples"),
            "<urn:ex:s> <urn:ex:p> <urn:ex:o> .",
        )
        .await;
        [update, graph]
    });

    let causes = [
        "failed (a fault point's)",
        "the write-ahead log failed earlier",
    ];
    let count = |text: &str| {
        let errors = logged.lines().filter(|line| line.contains("ERROR"));
        errors.filter(|line| line.contains(text)).count()
    };
    assert_eq!(causes.map(count), [1, 1], "{answers:?}\n{logged}");
    let mut lines = logged.lines();
    let told = lines.find(|line| line.contains("a write's outcome is unknown"));
    let told = told.unwrap_or_else(|| panic!("{answers:?}\n{logged}"));
    assert!(told.contains("repository=nrese"), "{told}");
    let unknown = "whether it was applied is unknown: read the data before sending it again";
    let refused = "graph write failed: storage engine error: the write-ahead log failed earlier; reopen the engine to recover";
    for ((status, body), told) in answers.iter().zip([unknown, refused]) {
        assert_eq!(*status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let problem: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(problem["detail"], told, "{body}");
    }
}

/// An import job that published nothing, whose quarantine file was placed but couldn't be
/// made durable or taken back: failed, saying when sending (an upload) or loading (the
/// import directory's files) it again is safe, and to check again after a restart.
#[tokio::test]
async fn kept_quarantine_without_publication_fails_import_jobs_saying_when_to_retry() {
    let jobs = [
        (
            "/api/v1/repositories/nrese/import?async=true",
            "application/n-triples",
            INVALID_UPLOAD,
            "send",
        ),
        (
            "/api/v1/repositories/nrese/import/files",
            "application/json",
            r#"{"files":["invalid.nt"]}"#,
            "load",
        ),
    ];
    for (uri, content_type, body, retry) in jobs {
        let dir = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        std::fs::write(files.path().join("invalid.nt"), INVALID_UPLOAD).unwrap();
        let state = crate::support::test_state_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig {
                import_directory: Some(files.path().to_path_buf()),
                ..PolicyConfig::default()
            },
            ReasonerConfig::default(),
        )
        .unwrap();
        let store = state.store();
        store.quarantine().fail_next_placement_sync();
        store.quarantine().fail_next_record_removal();
        let app = crate::support::build_app(state);
        let (status, text) = send(&app, Method::POST, uri, Some(content_type), body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{uri}: {text}");
        let started: serde_json::Value = serde_json::from_str(&text).unwrap();
        let job = finished(&app, started["path"].as_str().expect(&text)).await;
        assert_eq!(job["state"], "failed", "{uri}: {job}");
        let load = listed_load(&store);
        assert_eq!(
            job["error"],
            format!(
                "the load published nothing. The quarantine record couldn't be kept: the quarantine's directory sync failed (a test's). This load's quarantine may have been kept as quarantine/load-{load}.jsonl in the server's data directory. If that file is there, don't {retry} it again. If it isn't, {retry}ing it again is safe. If the server restarts before you {retry} it again, check again."
            ),
            "{uri}"
        );
    }
}

/// An upload that published nothing, whose quarantine file may have been kept: the answer
/// names that file relative to the server's data directory, and it is where the store kept
/// the load's records, for the default repository and for another one.
#[tokio::test]
async fn kept_quarantine_answer_names_the_file_the_store_kept() {
    let dir = tempfile::tempdir().unwrap();
    let state = crate::support::test_state_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let app = crate::support::build_app(state.clone());
    let json = Some("application/json");
    let (status, text) = send(&app, Method::PUT, "/api/v1/repositories/r2", json, "{}").await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    for id in ["nrese", "r2"] {
        let repository = state.repositories().get(id).expect(id);
        let store = std::sync::Arc::clone(repository.observe().1.store());
        store.quarantine().fail_next_placement_sync();
        store.quarantine().fail_next_record_removal();
        let (status, body) = send(
            &app,
            Method::POST,
            &format!("/api/v1/repositories/{id}/import"),
            Some("application/n-triples"),
            INVALID_UPLOAD,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{id}: {body}");
        let problem: serde_json::Value = serde_json::from_str(&body).unwrap();
        let detail = problem["detail"].as_str().expect(&body);
        let named = detail
            .split_once("kept as ")
            .and_then(|(_, rest)| rest.split_once(" in the server's data directory"))
            .map(|(file, _)| std::path::Path::new(file))
            .expect(detail);
        let kept = std::fs::read_to_string(dir.path().join(named)).unwrap_or_default();
        let record: serde_json::Value =
            serde_json::from_str(kept.lines().next().unwrap_or("null")).unwrap();
        assert!(
            named.is_relative() && record["load"] == listed_load(&store),
            "{id}: {detail}"
        );
    }
}

/// An import job that published, whose quarantine file was placed but not made durable:
/// done, its warning naming the load whose record stays listed.
#[tokio::test]
async fn published_import_job_warning_names_the_kept_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    let (app, store) = import_on_disk(dir.path(), |store| {
        store.quarantine().fail_next_placement_sync();
    });
    let (_, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import?async=true",
        Some("application/n-triples"),
        MIXED_UPLOAD,
    )
    .await;
    let started: serde_json::Value = serde_json::from_str(&body).unwrap();
    let job = finished(&app, started["path"].as_str().expect(&body)).await;
    assert_eq!(job["state"], "done", "{job}");
    let warning = job["report"]["warning"].as_str().expect("a warning");
    let load = listed_load(&store);
    assert_eq!(
        warning,
        format!(
            "the quarantine record couldn't be kept: the quarantine's directory sync failed (a test's). This load's records are listed under load ID {load}, but a power loss may lose them. Don't send it again."
        )
    );
}

/// An import job of the server's import directory that published, whose quarantine record
/// couldn't be kept: done, its warning saying not to load the files again.
#[tokio::test]
async fn published_server_file_import_job_says_not_to_load_again() {
    let files = tempfile::tempdir().unwrap();
    std::fs::write(files.path().join("mixed.nt"), MIXED_UPLOAD).unwrap();
    let state = crate::support::test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig {
            import_directory: Some(files.path().to_path_buf()),
            ..PolicyConfig::default()
        },
        ReasonerConfig::default(),
    )
    .unwrap();
    state.store().quarantine().fail_next_commit();
    let app = crate::support::build_app(state);
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import/files",
        Some("application/json"),
        r#"{"files":["mixed.nt"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let started: serde_json::Value = serde_json::from_str(&body).unwrap();
    let job = finished(&app, started["path"].as_str().expect(&body)).await;
    assert_eq!(job["state"], "done", "{job}");
    assert_eq!(
        job["report"]["warning"],
        "the quarantine record couldn't be kept: simulated failure. Don't load it again.",
        "{job}"
    );
}

/// Imports run as jobs: an uploaded document with `async=true`, and files from the
/// server's import directory (administrators), whose paths can't leave it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn imports_run_as_jobs() {
    let files = tempfile::tempdir().unwrap();
    std::fs::write(files.path().join("a.ttl"), "<urn:a> <urn:p> 1 .").unwrap();
    std::fs::create_dir(files.path().join("sub")).unwrap();
    std::fs::write(
        files.path().join("sub").join("b.nt"),
        "<urn:b> <urn:p> \"2\" .\n",
    )
    .unwrap();
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig {
            import_directory: Some(files.path().to_path_buf()),
            ..PolicyConfig::default()
        },
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import?async=true&graph=urn:g"),
        Some("text/turtle"),
        "<urn:c> <urn:p> 3 .",
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
    let started: serde_json::Value = serde_json::from_str(&text).unwrap();
    let job = finished(&app, started["path"].as_str().unwrap()).await;
    assert_eq!(job["state"], "done", "{job}");
    assert_eq!(job["report"]["inserted"], 1);
    assert_eq!(job["files_done"], 1);

    let (status, text) = send(&app, Method::GET, &format!("{base}/import/files"), None, "").await;
    assert_eq!(status, StatusCode::OK);
    let listed: serde_json::Value = serde_json::from_str(&text).unwrap();
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a.ttl", "sub/b.nt"]);
    let import = |files: &str| format!(r#"{{"files": {files}}}"#);
    let json = Some("application/json");
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import/files"),
        json,
        &import(r#"["a.ttl", "sub/b.nt"]"#),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
    let started: serde_json::Value = serde_json::from_str(&text).unwrap();
    let job = finished(&app, started["path"].as_str().unwrap()).await;
    assert_eq!(job["state"], "done", "{job}");
    assert_eq!(job["report"]["inserted"], 2);
    assert_eq!(job["description"], "a.ttl, sub/b.nt");
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        COUNT,
    )
    .await;
    assert_eq!(count_of(&text), 2, "the default graph: a and b");
    for (files, expected) in [
        (r#"["../a.ttl"]"#, StatusCode::BAD_REQUEST),
        (r#"["/etc/passwd"]"#, StatusCode::BAD_REQUEST),
        (r#"["missing.ttl"]"#, StatusCode::NOT_FOUND),
        (r#"[]"#, StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = send(
            &app,
            Method::POST,
            &format!("{base}/import/files"),
            json,
            &import(files),
        )
        .await;
        assert_eq!(status, expected, "{files}");
    }
    let (status, text) = send(&app, Method::GET, "/api/v1/jobs", None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (status, _) = send(&app, Method::DELETE, "/api/v1/jobs/1", None, "").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a finished job isn't cancelled"
    );
    // Without an import directory, server-side imports don't exist.
    let plain = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let (status, _) = send(
        &plain,
        Method::GET,
        &format!("{base}/import/files"),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// User rules are a managed object: uploaded as a file, compiled before they are stored
/// (a mistake is refused with its line), in effect at once, and removed again.
#[tokio::test]
async fn rules_are_uploaded_checked_and_removed() {
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let n3 = Some("text/n3");
    let (status, text) = send(
        &app,
        Method::PUT,
        &format!("{base}/rules?name=broken.n3"),
        n3,
        "@prefix : <http://e/> .\n\n{ ?x :parent ?y } => { ?y :child ?x  .\n",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("line 4, column 1"), "{text}");
    let (status, _) = send(&app, Method::GET, &format!("{base}/rules"), None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing stored");

    let rules = "@prefix : <http://e/> .\n{ ?x :parent ?y } => { ?y :child ?x } .\n";
    let (status, text) = send(
        &app,
        Method::PUT,
        &format!("{base}/rules?name=family.n3"),
        n3,
        rules,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, text) = send(&app, Method::GET, &format!("{base}/rules"), None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let stored: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(stored["name"], "family.n3");
    assert_eq!(stored["format"], "n3");
    let (status, _) = send(
        &app,
        Method::POST,
        &format!("{base}/update"),
        Some("application/sparql-update"),
        "INSERT DATA { <http://e/ann> <http://e/parent> <http://e/bob> }",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let ask = "ASK { <http://e/bob> <http://e/child> <http://e/ann> }";
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        ask,
    )
    .await;
    assert!(text.contains("true"), "the rule derives: {text}");

    let (status, _) = send(&app, Method::DELETE, &format!("{base}/rules"), None, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(&app, Method::GET, &format!("{base}/rules"), None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        ask,
    )
    .await;
    assert!(text.contains("false"), "the inference is gone: {text}");
}

/// The result cache through the engine API: a query pinned by name is listed with its
/// result's size, EXPLAIN shows its answer coming from the cache, a query that can't be
/// cached can't be pinned, and unpinning a name twice finds nothing the second time.
#[tokio::test]
async fn query_results_are_pinned_listed_and_unpinned() {
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let data: String = (0..50)
        .map(|i| {
            format!(
                "<urn:s{i}> <urn:p> {i} . <urn:s{i}> <urn:q> <urn:s{}> . ",
                i / 2
            )
        })
        .collect();
    let (status, _) = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/update",
        Some("application/sparql-update"),
        &format!("INSERT DATA {{ {data} }}"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let query = "SELECT ?a ?x WHERE { ?a <urn:q> ?b . ?b <urn:p> ?x }";
    let (status, text) = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/nrese/cache/pins/pairs",
        Some("application/sparql-query"),
        query,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let pin: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (pin["name"].as_str(), pin["rows"].as_u64()),
        (Some("pairs"), Some(50))
    );
    let (status, text) = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese/cache",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cache: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(cache["pins"][0]["query"], query);
    assert!(cache["pinned_bytes"].as_u64().unwrap() > 0, "{cache}");
    // The pinned answer, from the cache.
    let (status, text) = send(
        &app,
        Method::GET,
        &format!(
            "/api/v1/repositories/nrese/query?explain=true&query={}",
            urlencoding(query)
        ),
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let explanation: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(explanation["steps"][0]["cache"], "hit", "{explanation}");
    let (status, _) = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/nrese/cache/pins/random",
        Some("application/sparql-query"),
        "SELECT (RAND() AS ?r) WHERE {}",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for expected in [StatusCode::NO_CONTENT, StatusCode::NOT_FOUND] {
        let (status, _) = send(
            &app,
            Method::DELETE,
            "/api/v1/repositories/nrese/cache/pins/pairs",
            None,
            "",
        )
        .await;
        assert_eq!(status, expected);
    }
    let (status, _) = send(
        &app,
        Method::DELETE,
        "/api/v1/repositories/nrese/cache",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// A pin request runs its query within the route's query memory (`budgets.query_memory`), as
/// every query route does: a query that needs more is refused as a query is, 413, though the
/// result cache has room for its result.
///
/// - Input: a 16 MiB result cache; 10,000 triples `<urn:sN> <urn:p> <urn:oN>`; a query memory
///   limit of 64 KiB; `SELECT ?s ?o WHERE { ?s <urn:p> ?o }` (160,000 bytes of rows) put as a
///   pin.
/// - Expected: 413, a problem naming the setting.
#[tokio::test]
async fn a_pin_request_keeps_to_the_routes_query_memory() {
    let store = StoreService::new(StoreConfig {
        query_cache_bytes: 16 << 20,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let data: String = (0..10_000)
        .map(|i| format!("<urn:s{i}> <urn:p> <urn:o{i}> . "))
        .collect();
    // Written within the default limits: an update keeps to the query memory too.
    let writer = test_app_with_store(
        store.clone(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let (status, text) = send(
        &writer,
        Method::POST,
        "/api/v1/repositories/nrese/update",
        Some("application/sparql-update"),
        &format!("INSERT DATA {{ {data} }}"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let mut policy = PolicyConfig::default();
    policy.limits.max_query_memory_bytes = 64 << 10;
    let app = test_app_with_store(store, policy, ReasonerConfig::default()).unwrap();
    let (status, text) = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/nrese/cache/pins/everything",
        Some("application/sparql-query"),
        "SELECT ?s ?o WHERE { ?s <urn:p> ?o }",
    )
    .await;
    eprintln!("{status}: {text}");
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
    let problem: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        problem["type"], "https://nrese.dev/problems/payload-too-large",
        "{problem}"
    );
    let detail = problem["detail"].as_str().unwrap_or_default();
    assert!(
        detail.ends_with("(budgets.query_memory, NRESE_MAX_QUERY_MEMORY_BYTES)"),
        "{problem}"
    );
}

/// Pinning a query whose client is gone stops: the server drops the handler, and the
/// pin's query ends at its next cancellation check instead of running on unobserved (the
/// contract of `http::blocking`, which the server's other blocking handlers follow).
///
/// The pinned query counts a three-way cross product of 1,000 rows (10⁹ rows through a
/// filter): it runs for tens of seconds on its own and checks its token while it runs. The
/// policy allows it an hour, so no time limit ends it. The runtime has one blocking thread,
/// which the pin takes; a probe given to the pool after the client has gone runs only once
/// the pin's query has ended. The bound, `STOPS_WITHIN`, is far above how long a cancelled
/// query takes to see its token and far below the query's own length.
#[test]
fn pinning_a_query_whose_client_is_gone_stops() {
    const STOPS_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);
    let blocking_threads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let pin_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .on_thread_start({
            let (blocking_threads, pin_started) = (
                std::sync::Arc::clone(&blocking_threads),
                std::sync::Arc::clone(&pin_started),
            );
            move || {
                blocking_threads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                pin_started.notify_one();
            }
        })
        .build()
        .unwrap();
    // The rows are loaded when the store opens, so no write uses the runtime's pool.
    let dir = tempfile::tempdir().unwrap();
    let rows = dir.path().join("rows.nt");
    let triples: String = (0..1_000)
        .map(|i| format!("<urn:s{i}> <urn:p> \"v{i}\" .\n"))
        .collect();
    std::fs::write(&rows, triples).unwrap();
    let policy = PolicyConfig {
        timeouts: RequestTimeouts {
            query: std::time::Duration::from_secs(3_600),
            ..RequestTimeouts::default()
        },
        ..PolicyConfig::default()
    };
    let stopped = runtime.block_on(async {
        let app = test_app_with_store_config(
            StoreConfig::in_memory().with_ontology(rows),
            policy,
            ReasonerConfig::default(),
        )
        .unwrap();
        let query = "SELECT (COUNT(*) AS ?n) \
                     WHERE { ?a <urn:p> ?b . ?c <urn:p> ?d . ?e <urn:p> ?f FILTER(?b != ?f) }";
        // Nothing before the pin has used the pool, so the first blocking thread the
        // runtime starts is the pin's.
        assert_eq!(
            blocking_threads.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let mut client = tokio::spawn({
            let app = app.clone();
            async move {
                send(
                    &app,
                    Method::PUT,
                    "/api/v1/repositories/nrese/cache/pins/runaway",
                    Some("application/sparql-query"),
                    query,
                )
                .await
            }
        });
        // A request that ends without starting its pin fails here instead of waiting on.
        tokio::select! {
            () = pin_started.notified() => {}
            ended = &mut client => panic!("the request ended before its pin started: {ended:?}"),
        }
        client.abort();
        let gone = client.await;
        assert!(
            gone.as_ref().is_err_and(|error| error.is_cancelled()),
            "the pin ended before its client left: {gone:?}"
        );
        let probe = tokio::task::spawn_blocking(|| ());
        tokio::time::timeout(STOPS_WITHIN, probe).await.is_ok()
    });
    // Not `drop`: a query that runs on would hold the runtime's shutdown until it ends.
    runtime.shutdown_background();
    assert!(
        stopped,
        "the pin's query ran on for {STOPS_WITHIN:?} after its client was gone"
    );
}

/// A change of the default repository's reasoning that fails after publishing its
/// inferences, and can't restore the old ones either (neither reasoning's state file can be
/// written: its staging name `reasoning.state.tmp` taken), leaves the default repository
/// unavailable until a restart: its requests get 503, while the repository list (which says why
/// to operators), `/readyz` (ready) and the other repositories go on.
#[tokio::test]
async fn a_default_repository_left_in_no_known_state_is_unavailable_alone() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let json = Some("application/json");
    let (status, text) = send(&app, Method::PUT, "/api/v1/repositories/r2", json, "{}").await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (status, text) = send(
        &app,
        Method::PATCH,
        "/api/v1/repositories/nrese",
        json,
        r#"{"reasoning": "rdfs"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    std::fs::create_dir(dir.path().join("reasoning.state.tmp")).unwrap();
    let (status, text) = send(
        &app,
        Method::PATCH,
        "/api/v1/repositories/nrese",
        json,
        r#"{"reasoning": "owl2-rl"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    let query = |base: &str| format!("{base}/query?query={}", urlencoding(COUNT));
    // By its path and by its id, plain or percent-encoded (the route decodes it), in
    // the engine API and in RDF4J's.
    for base in [
        "/dataset",
        "/api/v1/repositories/nrese",
        "/api/v1/repositories/%6Erese",
    ] {
        let (status, text) = send(&app, Method::GET, &query(base), None, "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{base}: {text}");
        assert!(text.contains("restart"), "{text}");
    }
    for rdf4j in ["/repositories/nrese", "/repositories/%6Erese"] {
        let uri = format!("{rdf4j}?query={}", urlencoding(COUNT));
        let (status, text) = send(&app, Method::GET, &uri, None, "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{rdf4j}: {text}");
    }
    let uri = format!("/repositories/r2?query={}", urlencoding(COUNT));
    let (status, text) = send(&app, Method::GET, &uri, None, "").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "RDF4J's other repository serves: {text}"
    );
    let (status, text) = send(
        &app,
        Method::GET,
        &query("/api/v1/repositories/r2"),
        None,
        "",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the other repository serves: {text}"
    );
    let (status, text) = send(&app, Method::GET, "/readyz", None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let ready: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(ready, serde_json::json!({"status": "ready"}));
    let (status, text) = send(&app, Method::GET, "/api/v1/repositories/r2/info", None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let ready: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        ready["degraded"],
        serde_json::json!(["nrese: unavailable"]),
        "{text}"
    );
    let (status, text) = send(&app, Method::GET, "/api/v1/repositories", None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let list: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(
        list[0]["unavailable"]
            .as_str()
            .is_some_and(|why| why.contains("restart")),
        "{text}"
    );
}

/// A repository left unavailable by a change of its reasoning that failed (as in
/// [`a_default_repository_left_in_no_known_state_is_unavailable_alone`]) keeps, in the
/// repository list, the title of its last accepted settings, not the one the failed change
/// sent: the default one and another alike, while each answers 503 to its own read.
#[tokio::test]
async fn an_unavailable_repository_keeps_its_title_in_the_repository_list() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let json = Some("application/json");
    let renamed = r#"{"title": "Renamed", "reasoning": "rdfs"}"#;
    let (status, text) = send(
        &app,
        Method::PATCH,
        "/api/v1/repositories/nrese",
        json,
        renamed,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, text) = send(&app, Method::PUT, "/api/v1/repositories/r2", json, renamed).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    for (id, store) in [
        ("nrese", dir.path().to_owned()),
        ("r2", dir.path().join("repositories").join("r2")),
    ] {
        std::fs::create_dir(store.join("reasoning.state.tmp")).unwrap();
        let (status, text) = send(
            &app,
            Method::PATCH,
            &format!("/api/v1/repositories/{id}"),
            json,
            r#"{"reasoning": "owl2-rl", "title": "Attempted"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{id}: {text}");
        let (status, text) = send(
            &app,
            Method::GET,
            &format!("/api/v1/repositories/{id}"),
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{id}: {text}");
    }
    let (status, text) = send(&app, Method::GET, "/api/v1/repositories", None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let list: serde_json::Value = serde_json::from_str(&text).unwrap();
    let rows: Vec<(&str, &str, bool)> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap(),
                entry["title"].as_str().unwrap(),
                entry["unavailable"].is_string(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [("nrese", "Renamed", true), ("r2", "Renamed", true)],
        "{text}"
    );
    // RDF4J's list gives the other repository the same title.
    let (status, text) = send(&app, Method::GET, "/repositories", None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let results: serde_json::Value = serde_json::from_str(&text).unwrap();
    let r2 = results["results"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"]["value"] == "r2")
        .unwrap_or_else(|| panic!("no r2 in {text}"))
        .clone();
    assert_eq!(r2["title"]["value"], "Renamed", "{text}");
}

/// Rounds of [`repository_patches_at_once_keep_each_other`]: without its fix, whether a
/// round loses a change depends on how its two requests interleave.
const PATCH_ROUNDS: usize = 20;

/// Two `PATCH`es of different settings of one repository at once (C-1001, SYN-63): neither
/// undoes the other. Specified: absent fields stay (the endpoint's contract), also against
/// a change made meanwhile. On disk, so each change writes its settings file, as in
/// production. Each round resets both, sends the two concurrently, and reads them back; the
/// rounds that lost a change are reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repository_patches_at_once_keep_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/r2";
    let json = Some("application/json");
    let (status, text) = send(
        &app,
        Method::PUT,
        base,
        json,
        r#"{"reasoning": "disabled"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let patch = |body: String| {
        let app = app.clone();
        tokio::spawn(async move { send(&app, Method::PATCH, base, json, &body).await })
    };
    let mut lost = Vec::new();
    for round in 0..PATCH_ROUNDS {
        let reset = r#"{"title": null, "query_timeout_ms": null}"#.to_owned();
        let (status, text) = patch(reset).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{text}");
        let titled = patch(format!(r#"{{"title": "round {round}"}}"#));
        let timed = patch(r#"{"query_timeout_ms": 5000}"#.to_owned());
        let (titled, timed) = (titled.await.unwrap(), timed.await.unwrap());
        assert_eq!(
            (titled.0, timed.0),
            (StatusCode::OK, StatusCode::OK),
            "{titled:?} {timed:?}"
        );
        let (status, text) = send(&app, Method::GET, base, None, "").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let view: serde_json::Value = serde_json::from_str(&text).unwrap();
        let settings = &view["settings"];
        if settings["title"] != format!("round {round}") || settings["query_timeout_ms"] != 5000 {
            lost.push(format!("round {round}: {settings}"));
        }
    }
    assert!(
        lost.is_empty(),
        "{} of {PATCH_ROUNDS} rounds lost a change: {lost:#?}",
        lost.len()
    );
}

/// Repository `base`'s settings, as its view gives them.
async fn settings_of(app: &Router, base: &str) -> serde_json::Value {
    let (status, text) = send(app, Method::GET, base, None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let view: serde_json::Value = serde_json::from_str(&text).unwrap();
    view["settings"].clone()
}

/// A `PATCH` changes only the settings it names: `null` removes one, an absent one stays.
/// An unknown setting, or a value of the wrong type, is refused with 400 and changes
/// nothing; the unknown setting is named with the settings there are.
#[tokio::test]
async fn a_repository_patch_changes_only_the_settings_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/r2";
    let json = Some("application/json");
    let created = r#"{"reasoning": "disabled", "title": "Two", "query_timeout_ms": 5000}"#;
    let (status, text) = send(&app, Method::PUT, base, json, created).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let before = settings_of(&app, base).await;
    assert_eq!(before["title"], "Two", "{before}");
    assert_eq!(before["query_timeout_ms"], 5000, "{before}");

    let (status, text) = send(&app, Method::PATCH, base, json, r#"{"title": null}"#).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let mut expected = before.clone();
    expected.as_object_mut().unwrap().remove("title");
    assert_eq!(settings_of(&app, base).await, expected);

    let (status, text) = send(&app, Method::PATCH, base, json, r#"{"colour": "blue"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(
        text.contains("repository settings: unknown field `colour`, expected one of `title`"),
        "{text}"
    );
    assert!(!text.contains(" at line "), "{text}");
    assert_eq!(settings_of(&app, base).await, expected);

    for wrong in [
        r#"{"query_timeout_ms": "soon"}"#,
        r#"{"title": ["Two"]}"#,
        r#"{"title": "Three", "reasoning": 5}"#,
        r#"{"query_timeout_ms": 6000, "title": []}"#,
    ] {
        let (status, text) = send(&app, Method::PATCH, base, json, wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong}: {text}");
        assert!(text.contains("repository settings: invalid type"), "{text}");
        assert_eq!(settings_of(&app, base).await, expected, "{wrong}");
    }
    // Every occurrence of a setting is read, a later one doesn't hide an earlier one's
    // fault; a key that is no setting is refused whatever its value.
    for (refused, why) in [
        (
            r#"{"title": "\uD800", "title": "ok"}"#,
            "unexpected end of hex escape",
        ),
        (r#"{"title": 1e400, "title": "ok"}"#, "number out of range"),
        (
            r#"{"title": ["Two"], "title": "Four"}"#,
            "invalid type: sequence, expected a string",
        ),
        (r#"{"colour": null}"#, "unknown field `colour`"),
        (
            r#"{"rules": {"colour": "blue"}}"#,
            "unknown field `colour`, expected one of `name`",
        ),
        (
            r#"{"title": {"text": "Two"}}"#,
            "invalid type: map, expected a string",
        ),
        (r#"{"title": []}x"#, "trailing characters"),
        (
            r#"{"rules": ["", "", "", ""], "rules": null}"#,
            "invalid length 4, expected fewer elements in array",
        ),
        (
            r#"{"rules": [null, "n3", "", 0]}"#,
            "invalid length 4, expected fewer elements in array",
        ),
    ] {
        let (status, text) = send(&app, Method::PATCH, base, json, refused).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}: {text}");
        assert!(text.contains(why), "{text}");
        assert_eq!(settings_of(&app, base).await, expected, "{refused}");
    }
}

/// A setting given twice takes its last value, at the top and inside `rules`.
#[tokio::test]
async fn a_repository_patch_takes_a_repeated_setting_s_last_value() {
    let dir = tempfile::tempdir().unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/r2";
    let json = Some("application/json");
    let (status, text) = send(
        &app,
        Method::PUT,
        base,
        json,
        r#"{"reasoning": "disabled"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let patch = r#"{"title": "Three", "title": "Four", "reasoning": "owl2-rl",
        "rules": {"name": "first.n3", "name": "last.n3", "format": "n3",
                  "text": "{ ?x <urn:p> ?y } => { ?x <urn:q> ?y } ."}}"#;
    let (status, text) = send(&app, Method::PATCH, base, json, patch).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let settings = settings_of(&app, base).await;
    assert_eq!(settings["title"], "Four", "{settings}");
    assert_eq!(settings["rules"]["name"], "last.n3", "{settings}");
}

/// An import that stops changes no answer: under `owl2-ql`, an answer through the rewriting
/// the reasoning certificate switches on stays after a cut document fails, imported at once
/// (400) or as a job (`failed`), and the marker on disk stays. (A restart can't show the
/// marker lost: the server reasons at its start where the certificate isn't current. The
/// store's reopen without reasoning is in `document_end_tests`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_import_changes_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    let first = test_app_with_store_config(
        StoreConfig::on_disk(&store_dir),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Ql),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let prefixes = "@prefix : <http://example.com/> . \
        @prefix owl: <http://www.w3.org/2002/07/owl#> . \
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";
    // `:a :p ?o` holds only through the rewriting of the existential.
    let ontology = format!(
        "{prefixes}:A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; \
         owl:someValuesFrom owl:Thing ] .\n:a a :A .\n"
    );
    let cut = format!("{prefixes}:c a :A .\n:d a :");
    let ask = |app: Router| async move {
        let query = "ASK { <http://example.com/a> <http://example.com/p> ?o }";
        let (status, text) = send(
            &app,
            Method::POST,
            &format!("{base}/query"),
            Some("application/sparql-query"),
            query,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        value["boolean"].as_bool().expect("a boolean")
    };
    let marker = || std::fs::read(store_dir.join("reasoning.state")).ok();
    let import = format!("{base}/import");
    let (status, text) = send(
        &first,
        Method::POST,
        &import,
        Some("text/turtle"),
        &ontology,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        ask(first.clone()).await,
        "the rewriting answers the existential"
    );
    let written = marker();
    assert!(
        written.is_some(),
        "the import's reasoning certified the store"
    );
    let mut wrong = Vec::new();
    let (status, text) = send(&first, Method::POST, &import, Some("text/turtle"), &cut).await;
    if status != StatusCode::BAD_REQUEST {
        wrong.push(format!("the cut import: {status} {text}"));
    }
    if !ask(first.clone()).await || marker() != written {
        wrong.push("the cut import changed the answer or the marker".to_owned());
    }
    let jobs = format!("{import}?async=true");
    let (status, text) = send(&first, Method::POST, &jobs, Some("text/turtle"), &cut).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
    let started: serde_json::Value = serde_json::from_str(&text).unwrap();
    let job = finished(&first, started["path"].as_str().unwrap()).await;
    if job["state"] != "failed" {
        wrong.push(format!("the cut job: {job}"));
    }
    if !ask(first.clone()).await || marker() != written {
        wrong.push("the cut job changed the answer or the marker".to_owned());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A node object without an `@id` is a blank node of its own document (JSON-LD 1.1 §3.3), so two
/// files of one import that each hold one give two nodes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nodes_without_an_id_in_two_imported_json_ld_files_stay_apart() {
    let files = tempfile::tempdir().unwrap();
    for name in ["a", "b"] {
        let document = format!(r#"{{"http://example.com/{name}": "x"}}"#);
        std::fs::write(files.path().join(format!("{name}.jsonld")), document).unwrap();
    }
    let app = test_app_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig {
            import_directory: Some(files.path().to_path_buf()),
            ..PolicyConfig::default()
        },
        ReasonerConfig::default(),
    )
    .unwrap();
    let base = "/api/v1/repositories/nrese";
    let (status, text) = send(
        &app,
        Method::POST,
        &format!("{base}/import/files"),
        Some("application/json"),
        r#"{"files": ["a.jsonld", "b.jsonld"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
    let started: serde_json::Value = serde_json::from_str(&text).unwrap();
    let job = finished(&app, started["path"].as_str().unwrap()).await;
    assert_eq!(job["state"], "done", "{job}");
    assert_eq!(job["report"]["inserted"], 2, "{job}");
    let (_, text) = send(
        &app,
        Method::POST,
        &format!("{base}/query"),
        Some("application/sparql-query"),
        "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }",
    )
    .await;
    assert_eq!(count_of(&text), 2, "nodes of two imported files");
}
