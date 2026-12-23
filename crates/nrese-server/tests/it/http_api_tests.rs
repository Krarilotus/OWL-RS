use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use tower::util::ServiceExt;

use crate::support::{test_app, test_app_with_posture, test_app_with_settings};
use nrese_server::DeploymentPosture;
use nrese_server::policy::PolicyConfig;

#[tokio::test]
async fn version_endpoint_exposes_capabilities() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(Request::builder().uri("/version").body(Body::empty())?)
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("x-request-id"));
    Ok(())
}

/// `/version` names the source revision the build was given (`NRESE_BUILD_REVISION` in the
/// build's environment, trimmed), and `null` when it was given none or an empty one: never a
/// guessed value.
#[tokio::test]
async fn version_names_the_revision_the_build_was_given() -> Result<(), Box<dyn std::error::Error>>
{
    let given = option_env!("NRESE_BUILD_REVISION")
        .map(str::trim)
        .filter(|revision| !revision.is_empty());
    let response = test_app()?
        .oneshot(Request::builder().uri("/version").body(Body::empty())?)
        .await?;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    println!(
        "build given {given:?}; /version build_revision {}",
        json["build_revision"]
    );
    assert!(
        json.get("build_revision").is_some(),
        "no build_revision in {json}"
    );
    assert_eq!(json["build_revision"], serde_json::json!(given));
    Ok(())
}

/// SYN-72 C-1105: every query answer carries `NRESE-Completeness`, `complete` where no
/// reasoning path can leave answers out (reasoning off, or `infer=false`), so a client can
/// read a missing header as a status it was not told, never as "complete".
#[tokio::test]
async fn answers_no_reasoning_can_shorten_say_complete() -> Result<(), Box<dyn std::error::Error>> {
    for (mode, uri) in [
        (
            ReasoningMode::Disabled,
            "/dataset/query?query=SELECT%20*%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
        ),
        (ReasoningMode::Disabled, "/dataset/query?query=ASK%20%7B%7D"),
        (
            ReasoningMode::Disabled,
            "/dataset/query?query=CONSTRUCT%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D",
        ),
        (
            ReasoningMode::Owl2Rl,
            "/dataset/query?query=SELECT%20*%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D&infer=false",
        ),
    ] {
        let app = test_app_with_settings(PolicyConfig::default(), ReasonerConfig::for_mode(mode))?;
        let response = app
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{mode:?} {uri}");
        let headers = response.headers();
        assert_eq!(
            headers
                .get("nrese-completeness")
                .and_then(|v| v.to_str().ok()),
            Some("complete"),
            "{mode:?} {uri}: {headers:?}"
        );
        assert_eq!(
            headers
                .get("access-control-expose-headers")
                .and_then(|v| v.to_str().ok()),
            Some("nrese-completeness"),
            "{mode:?} {uri}: {headers:?}"
        );
    }
    Ok(())
}

/// `/version` names the semantics the closure has, so a client can tell when an upgrade
/// changes what is inferred.
#[tokio::test]
async fn version_endpoint_names_the_reasoning_semantics() -> Result<(), Box<dyn std::error::Error>>
{
    for (mode, expected) in [
        (ReasoningMode::Owl2Rl, Some("owl2-rl v")),
        (ReasoningMode::Rdfs, Some("rdfs v")),
        (ReasoningMode::Disabled, None),
    ] {
        let app = test_app_with_settings(PolicyConfig::default(), ReasonerConfig::for_mode(mode))?;
        let response = app
            .oneshot(Request::builder().uri("/version").body(Body::empty())?)
            .await?;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        match expected {
            Some(prefix) => {
                let semantics = json["reasoning_semantics"].as_str().expect("semantics");
                assert!(semantics.starts_with(prefix), "{semantics}");
                assert_eq!(semantics.rsplit(' ').next().map(str::len), Some(16));
            }
            None => assert!(json["reasoning_semantics"].is_null()),
        }
    }
    Ok(())
}

/// Spec: the OWL 2 QL program that /version identifies also makes the store's
/// reasoning marker when the default consistency setting is off.
#[tokio::test]
async fn ql_version_endpoint_matches_the_reasoning_marker() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let state = crate::support::test_state_with_store_config(
        nrese_store::StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Ql),
    )?;
    let marker = state.store().reasoning_state().expect("reasoning marker");
    let response = crate::support::build_app(state)
        .oneshot(Request::builder().uri("/version").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    let expected = format!(
        "{} v{} {:016x}",
        marker.ruleset,
        nrese_reasoner::rulesets::SEMANTICS_VERSION,
        marker.fingerprint
    );
    assert_eq!(json["reasoning_semantics"], expected);
    Ok(())
}

#[tokio::test]
async fn version_endpoint_reflects_disabled_optional_surfaces()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_settings(
        PolicyConfig {
            expose_operator_ui: false,
            expose_metrics: false,
            ..PolicyConfig::default()
        },
        ReasonerConfig::default(),
    )?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/version")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let text = String::from_utf8(body.to_vec())?;
    assert!(text.contains("\"operator_surface_enabled\":false"));
    assert!(text.contains("\"metrics_enabled\":false"));
    Ok(())
}

#[tokio::test]
async fn read_only_demo_reports_disabled_write_surfaces() -> Result<(), Box<dyn std::error::Error>>
{
    let app = test_app_with_posture(
        PolicyConfig::default(),
        ReasonerConfig::default(),
        DeploymentPosture::ReadOnlyDemo,
    )?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/version")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let text = String::from_utf8(body.to_vec())?;
    assert!(text.contains("\"deployment_posture\":\"read-only-demo\""));
    assert!(text.contains("\"graph_write_enabled\":false"));
    assert!(text.contains("\"sparql_update_enabled\":false"));
    assert!(text.contains("\"tell_enabled\":false"));
    assert!(text.contains("\"admin_surface_enabled\":false"));
    Ok(())
}

#[tokio::test]
async fn metrics_endpoint_exposes_prometheus_text() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    Ok(())
}

/// Requests through the app are counted by kind and status class, with their latency.
#[tokio::test]
async fn metrics_count_requests_by_kind_and_outcome() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    for query in ["ASK { ?s ?p ?o }", "SELECT nonsense"] {
        let uri = format!(
            "/dataset/query?query={}",
            query
                .replace(' ', "%20")
                .replace('?', "%3F")
                .replace('{', "%7B")
                .replace('}', "%7D")
        );
        app.clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
    }
    let response = app
        .oneshot(Request::builder().uri("/metrics").body(Body::empty())?)
        .await?;
    let text = crate::support::body_text(response).await?;
    assert!(
        text.contains("nrese_http_responses_total{kind=\"query\",status=\"2xx\"} 1"),
        "{text}"
    );
    assert!(text.contains("nrese_http_responses_total{kind=\"query\",status=\"4xx\"} 1"));
    assert!(text.contains("nrese_http_request_duration_seconds_count{kind=\"query\"} 2"));
    assert!(text.contains("nrese_index_runs"));
    Ok(())
}

#[tokio::test]
async fn service_description_endpoint_serves_turtle() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/service-description")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/turtle; charset=utf-8")
    );
    Ok(())
}

#[tokio::test]
async fn read_only_demo_returns_not_found_for_mutation_surfaces()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_posture(
        PolicyConfig::default(),
        ReasonerConfig::default(),
        DeploymentPosture::ReadOnlyDemo,
    )?;

    let update_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("content-type", "application/sparql-update")
                .body(Body::from("INSERT DATA {}"))?,
        )
        .await?;
    assert_eq!(update_response.status(), StatusCode::NOT_FOUND);

    let tell_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/tell")
                .method(Method::POST)
                .header("content-type", "text/turtle")
                .body(Body::from(
                    "<http://example.com/s> <http://example.com/p> <http://example.com/o> .",
                ))?,
        )
        .await?;
    assert_eq!(tell_response.status(), StatusCode::NOT_FOUND);

    let graph_response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/data?default")
                .method(Method::PUT)
                .header("content-type", "text/turtle")
                .body(Body::from(
                    "<http://example.com/s> <http://example.com/p> <http://example.com/o> .",
                ))?,
        )
        .await?;
    assert_eq!(graph_response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn operator_ui_endpoint_serves_html() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/ops")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    Ok(())
}

#[tokio::test]
async fn root_redirects_to_user_console() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok()),
        Some("/console")
    );
    Ok(())
}

#[tokio::test]
async fn operator_capabilities_endpoint_exposes_ops_contracts()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/capabilities")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("deprecation").is_none());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let text = String::from_utf8(body.to_vec())?;
    assert!(text.contains("/api/v1/repositories/nrese/backup"));
    assert!(text.contains("/api/v1/repositories/nrese/restore"));
    assert!(text.contains("/api/v1/repositories/nrese/reasoning"));
    assert!(text.contains("/api/v1/ai/query-suggestions"));
    assert!(text.contains("/console"));
    Ok(())
}

/// The routes of the earlier release still answer, saying they are deprecated (RFC 9745)
/// and naming the route that replaces them.
#[tokio::test]
async fn earlier_routes_answer_and_name_their_successors() -> Result<(), Box<dyn std::error::Error>>
{
    let app = test_app()?;
    for (old, successor) in [
        ("/ops/api/capabilities", "/api/v1/capabilities"),
        ("/ops/api/health/extended", "/api/v1/health"),
        ("/ops/api/diagnostics/runtime", "/api/v1/diagnostics"),
        (
            "/ops/api/diagnostics/reasoning",
            "/api/v1/repositories/nrese/reasoning",
        ),
        ("/api/ai/status", "/api/v1/ai/status"),
        ("/api/v1/queries", "/api/v1/saved-queries"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(old).body(Body::empty())?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{old}");
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(
            header("deprecation").as_deref(),
            Some("@1790985600"),
            "{old}"
        );
        assert_eq!(
            header("link"),
            Some(format!("<{successor}>; rel=\"successor-version\"")),
            "{old}"
        );
        let new = app
            .clone()
            .oneshot(Request::builder().uri(successor).body(Body::empty())?)
            .await?;
        assert_eq!(new.status(), StatusCode::OK, "{successor}");
        assert!(new.headers().get("deprecation").is_none(), "{successor}");
    }
    Ok(())
}

#[tokio::test]
async fn operator_runtime_diagnostics_endpoint_returns_json()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/runtime")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    Ok(())
}

#[tokio::test]
async fn operator_reasoning_diagnostics_endpoint_exposes_reject_baseline()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/reasoning")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let text = String::from_utf8(body.to_vec())?;
    assert!(text.contains("reject_diagnostics"));
    assert!(text.contains("rule-premises-plus-commit-delta-attribution"));
    Ok(())
}

#[tokio::test]
async fn owl2_rl_update_surfaces_last_reasoning_run_in_operator_diagnostics()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl),
    )?;

    let update_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("content-type", "application/sparql-update")
                .body(Body::from(
                    "INSERT DATA {
                        <http://example.com/Child> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.com/Parent> .
                        <http://example.com/alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/Child> .
                    }",
                ))?,
        )
        .await?;

    assert_eq!(update_response.status(), StatusCode::NO_CONTENT);

    let diagnostics_response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/reasoning")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(diagnostics_response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(diagnostics_response.into_body(), usize::MAX).await?;
    let text = String::from_utf8(body.to_vec())?;
    assert!(text.contains("\"last_run\""));
    assert!(text.contains("\"completed\""));
    assert!(text.contains("\"ruleset\":\"owl2-rl\""));
    assert!(text.contains("\"inferred_inserted\""));
    assert!(text.contains("\"rounds\""));
    assert!(text.contains("\"elapsed_micros\""));
    Ok(())
}

#[tokio::test]
async fn owl2_rl_rejects_disjoint_type_conflicts_and_surfaces_reason()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl),
    )?;

    let update_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("content-type", "application/sparql-update")
                .body(Body::from(
                    "INSERT DATA {
                        <http://example.com/Parent> <http://www.w3.org/2002/07/owl#disjointWith> <http://example.com/Other> .
                        <http://example.com/Child> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.com/Parent> .
                        <http://example.com/alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/Child> .
                        <http://example.com/alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/Other> .
                    }",
                ))?,
        )
        .await?;

    assert_eq!(update_response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        update_response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/problem+json")
    );
    let update_body = axum::body::to_bytes(update_response.into_body(), usize::MAX).await?;
    let update_text = String::from_utf8(update_body.to_vec())?;
    let problem: serde_json::Value = serde_json::from_str(&update_text)?;
    assert_eq!(
        problem["type"],
        "https://nrese.dev/problems/reasoner-reject"
    );
    assert_eq!(problem["title"], "Reasoner Reject");
    assert!(update_text.contains("cax-dw"));
    assert!(update_text.contains("reasoner_reject"));
    assert!(update_text.contains("likely_commit_trigger"));
    assert!(update_text.contains("commit_attribution"));
    assert!(update_text.contains("\"evidence\""));
    assert!(update_text.contains("\"premise\""));
    assert!(update_text.contains("matched_evidence_roles"));
    assert!(update_text.contains("http://example.com/alice"));
    assert!(update_text.contains("Likely commit-local trigger"));

    let ask_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/query")
                .method(Method::POST)
                .header("content-type", "application/sparql-query")
                .body(Body::from(
                    "ASK WHERE { <http://example.com/alice> a <http://example.com/Other> }",
                ))?,
        )
        .await?;
    assert_eq!(ask_response.status(), StatusCode::OK);
    let ask_body = axum::body::to_bytes(ask_response.into_body(), usize::MAX).await?;
    let ask_text = String::from_utf8(ask_body.to_vec())?;
    assert!(ask_text.contains("false"));

    let diagnostics_response = app
        .oneshot(
            Request::builder()
                .uri("/ops/api/diagnostics/reasoning")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(diagnostics_response.status(), StatusCode::OK);
    let diagnostics_body =
        axum::body::to_bytes(diagnostics_response.into_body(), usize::MAX).await?;
    let diagnostics_text = String::from_utf8(diagnostics_body.to_vec())?;
    assert!(diagnostics_text.contains("\"rejected\""));
    assert!(diagnostics_text.contains("cax-dw"));
    assert!(diagnostics_text.contains("\"last_reject\""));
    assert!(diagnostics_text.contains("likely_commit_trigger"));
    assert!(diagnostics_text.contains("commit_attribution"));
    assert!(diagnostics_text.contains("\"evidence\""));
    assert!(diagnostics_text.contains("matched_evidence_roles"));
    Ok(())
}

/// Under `owl2-dl`, a write whose rules clash OWL 2 DL may read as consistent (an
/// annotation property's domain, disjoint with its subject's class) is refused as
/// undecided, and a program tells it from an inconsistency by the problem's type and title,
/// not by its sentence.
#[tokio::test]
async fn an_undecided_refusal_and_an_inconsistency_differ_in_their_problem_type()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Dl),
    )?;
    let ex = "http://example.com/";
    let owl = "http://www.w3.org/2002/07/owl#";
    let rdfs = "http://www.w3.org/2000/01/rdf-schema#";
    let undecided = format!(
        "INSERT DATA {{ <{ex}note> a <{owl}AnnotationProperty> ; <{rdfs}domain> <{ex}C> .
            <{ex}C> <{owl}disjointWith> <{ex}D> . <{ex}x> a <{ex}D> ; <{ex}note> \"v\" }}"
    );
    let inconsistent = format!(
        "INSERT DATA {{ <{ex}A> <{owl}disjointWith> <{ex}B> . <{ex}y> a <{ex}A> , <{ex}B> }}"
    );
    let mut seen = Vec::new();
    for write in [undecided, inconsistent] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/dataset/update")
                    .method(Method::POST)
                    .header("content-type", "application/sparql-update")
                    .body(Body::from(write))?,
            )
            .await?;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let problem: serde_json::Value = serde_json::from_slice(&body)?;
        eprintln!("{status} {} {}", problem["type"], problem["title"]);
        seen.push((status, problem["type"].clone(), problem["title"].clone()));
    }
    let expected = [
        (
            "https://nrese.dev/problems/undecided-reject",
            "Undecided Reject",
        ),
        (
            "https://nrese.dev/problems/reasoner-reject",
            "Reasoner Reject",
        ),
    ];
    for ((status, kind, title), (want_kind, want_title)) in seen.iter().zip(expected) {
        assert_eq!(*status, StatusCode::BAD_REQUEST, "{seen:?}");
        assert_eq!(
            (kind.as_str(), title.as_str()),
            (Some(want_kind), Some(want_title)),
            "{seen:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn graph_store_head_returns_content_type() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/data?default")
                .method(Method::HEAD)
                .header("accept", "text/turtle")
                .body(Body::empty())?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/turtle")
    );
    Ok(())
}

/// The user console comes out of the binary: the page, its hashed assets (cacheable) and
/// its runtime configuration. A binary built without the console says so instead.
#[tokio::test]
async fn the_console_is_served_from_the_binary() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let get = |uri: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
        }
    };
    let version: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(get("/version").await?.into_body(), usize::MAX).await?,
    )?;
    let page = get("/console").await?;
    if version["user_console_embedded"] != true {
        // No console build beside this checkout (the Rust CI job): the page explains it.
        assert_eq!(page.status(), StatusCode::SERVICE_UNAVAILABLE);
        return Ok(());
    }
    assert_eq!(page.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(page.into_body(), usize::MAX)
            .await?
            .to_vec(),
    )?;
    // Every script and stylesheet the page names is served, with its type.
    let mut assets = 0;
    for reference in html
        .split('"')
        .filter(|part| part.starts_with("/console/assets/"))
    {
        let uri: &'static str = Box::leak(reference.to_owned().into_boxed_str());
        let response = get(uri).await?;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        assert!(
            header("content-type").starts_with("text/javascript")
                || header("content-type").starts_with("text/css"),
            "{uri}: {}",
            header("content-type")
        );
        assert!(header("cache-control").contains("immutable"), "{uri}");
        assets += 1;
    }
    assert!(assets >= 1, "{html}");
    let config = get("/console/console-config.js").await?;
    assert_eq!(config.status(), StatusCode::OK);
    assert_eq!(
        config
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        get("/console/assets/missing.js").await?.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/console/../Cargo.toml").await?.status(),
        StatusCode::NOT_FOUND
    );
    Ok(())
}

/// The OWL 2 QL rewriting's completeness goes with every answer, in a header
/// (docs/design/ql-rewriting.md §7); the answers don't change for it.
#[tokio::test]
async fn query_answers_say_whether_answers_through_existentials_are_complete()
-> Result<(), Box<dyn std::error::Error>> {
    // `auto`, the default: on under owl2-ql.
    let app = crate::support::test_app_with_store_config(
        nrese_store::StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Ql),
    )?;
    let update = |text: &'static str| {
        Request::builder()
            .uri("/dataset/update")
            .method(Method::POST)
            .header("content-type", "application/sparql-update")
            .body(Body::from(text))
    };
    let query = || {
        Request::builder()
            .uri("/dataset/query")
            .method(Method::POST)
            .header("content-type", "application/sparql-query")
            .header("accept", "text/tab-separated-values")
            .body(Body::from(
                "SELECT ?x WHERE { ?x <http://example.com/worksFor> ?y }",
            ))
    };
    let response = app
        .clone()
        .oneshot(update(
            "PREFIX owl: <http://www.w3.org/2002/07/owl#>
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {
                <http://example.com/Employee> rdfs:subClassOf [ a owl:Restriction ;
                    owl:onProperty <http://example.com/worksFor> ;
                    owl:someValuesFrom owl:Thing ] .
                <http://example.com/bob> a <http://example.com/Employee> .
             }",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = app.clone().oneshot(query()?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let completeness = response.headers()["nrese-completeness"].to_str()?;
    assert_eq!(completeness, "complete; regime=owl2-ql");
    // Exposed to a console on another origin (CORS hides unexposed response headers).
    assert_eq!(
        response.headers()["access-control-expose-headers"],
        "nrese-completeness",
        "{:?}",
        response.headers()
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    assert!(String::from_utf8(body.to_vec())?.contains("<http://example.com/bob>"));

    // A transitive worksFor meets the existential: the same answers, sound only.
    let response = app
        .clone()
        .oneshot(update(
            "INSERT DATA { <http://example.com/worksFor> a <http://www.w3.org/2002/07/owl#TransitiveProperty> }",
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = app.oneshot(query()?).await?;
    let header = response.headers()["nrese-completeness"]
        .to_str()?
        .to_owned();
    assert!(
        header.starts_with("sound-only; regime=owl2-ql; reasons=\"ql: ")
            && header.contains("is transitive"),
        "{header}"
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    assert!(String::from_utf8(body.to_vec())?.contains("<http://example.com/bob>"));
    Ok(())
}

/// Under owl2-rl, `:a` is `:Aged` through an existential on `:age`, undeclared and with a
/// literal (OWL 2 Direct Semantics, DataSomeValuesFrom), but the rules lack dt-type2 for
/// it: the header of the closure's `false` never says complete, with the rewriting on or
/// not.
#[tokio::test]
async fn an_undeclared_data_existentials_answer_is_never_complete_in_its_header()
-> Result<(), Box<dyn std::error::Error>> {
    use nrese_store::{QlRewritingMode, StoreConfig};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("aged.ttl");
    std::fs::write(
        &path,
        "@prefix : <http://example.com/> . \
         @prefix owl: <http://www.w3.org/2002/07/owl#> . \
         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> . \
         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> . \
         :Aged a owl:Class . \
         [ a owl:Restriction ; owl:onProperty :age ; owl:someValuesFrom xsd:integer ] \
           rdfs:subClassOf :Aged . \
         :a :age 5 .",
    )?;
    for ql in [QlRewritingMode::Auto, QlRewritingMode::On] {
        let app = crate::support::test_app_with_store_config(
            StoreConfig {
                ql_rewriting: ql,
                ..StoreConfig::in_memory().with_ontology(path.clone())
            },
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
        )?;
        let request = Request::builder()
            .uri("/dataset/query")
            .method(Method::POST)
            .header("content-type", "application/sparql-query")
            .header("accept", "application/sparql-results+json")
            .body(Body::from(
                "ASK { <http://example.com/a> a <http://example.com/Aged> }",
            ))?;
        let response = app.oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let header = response.headers()["nrese-completeness"]
            .to_str()?
            .to_owned();
        let body = crate::support::body_text(response).await?;
        eprintln!("rewriting {ql:?}: {body} with {header}");
        assert!(
            body.contains("false") && !header.starts_with("complete"),
            "rewriting {ql:?}: {body} with {header}"
        );
    }
    Ok(())
}
