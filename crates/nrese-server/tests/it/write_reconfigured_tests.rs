#![cfg(feature = "fault-points")]
//! A write that stops because its repository was reconfigured is told 503 with
//! `Retry-After` and the reconfiguration message, never 408; nothing of it is
//! published; and once the switch completes, the repository serves the new
//! reasoning and the same write sent again succeeds.

use std::fmt;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use serde_json::Value;
use tower::util::ServiceExt;

use crate::support::{body_text, test_state_with_store_config};

const DEADLINE: Duration = Duration::from_secs(10);
const RECONFIGURED: &str = "the repository was reconfigured while the write waited; send it again";
const SEED_UPDATE: &str = "INSERT DATA { \
    <urn:x:p> a <http://www.w3.org/2002/07/owl#TransitiveProperty> . \
    <urn:x:a> <urn:x:p> <urn:x:b> . \
    <urn:x:b> <urn:x:p> <urn:x:c> . \
}";
const WRITTEN_TRIPLE: &str = "<urn:x:c> <urn:x:p> <urn:x:d>";
const WRITTEN_UPDATE: &str = "INSERT DATA { <urn:x:c> <urn:x:p> <urn:x:d> }";
const WRITTEN_TURTLE: &str = "<urn:x:c> <urn:x:p> <urn:x:d> .\n";

#[derive(Clone, Copy, Debug)]
enum Route {
    SparqlUpdate,
    Rdf4jCommit,
    Rdf4jStatements,
    GraphStore,
}

impl Route {
    const ALL: [Self; 4] = [
        Self::SparqlUpdate,
        Self::Rdf4jCommit,
        Self::Rdf4jStatements,
        Self::GraphStore,
    ];

    fn success_status(self) -> StatusCode {
        match self {
            Self::Rdf4jCommit => StatusCode::OK,
            Self::SparqlUpdate | Self::Rdf4jStatements | Self::GraphStore => StatusCode::NO_CONTENT,
        }
    }
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SparqlUpdate => f.write_str("POST /dataset/update"),
            Self::Rdf4jCommit => f.write_str("RDF4J transaction COMMIT"),
            Self::Rdf4jStatements => f.write_str("POST /repositories/nrese/statements"),
            Self::GraphStore => f.write_str("POST /dataset/data?default"),
        }
    }
}

#[derive(Debug)]
struct Answer {
    status: StatusCode,
    retry_after: Option<String>,
    location: Option<String>,
    body: String,
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: &str,
) -> Result<Answer, String> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT, "application/sparql-results+json, */*;q=0.1");
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    let request = request
        .body(Body::from(body.to_owned()))
        .map_err(|error| error.to_string())?;
    let response = app
        .clone()
        .oneshot(request)
        .await
        .map_err(|error| error.to_string())?;
    let (retry_after, location) = {
        let header_text = |name: header::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        (
            header_text(header::RETRY_AFTER),
            header_text(header::LOCATION),
        )
    };
    let status = response.status();
    let body = body_text(response)
        .await
        .map_err(|error| error.to_string())?;
    Ok(Answer {
        status,
        retry_after,
        location,
        body,
    })
}

async fn ask(app: &Router, pattern: &str) -> Result<bool, String> {
    let query = format!("ASK {{ {pattern} }}");
    let answer = send(
        app,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-query"),
        &query,
    )
    .await?;
    if answer.status != StatusCode::OK {
        return Err(format!("ASK failed: {} ({})", answer.status, answer.body));
    }
    let json: Value = serde_json::from_str(&answer.body).map_err(|error| error.to_string())?;
    json["boolean"]
        .as_bool()
        .ok_or_else(|| format!("ASK response has no boolean: {}", answer.body))
}

async fn send_write(app: Router, route: Route) -> Result<Answer, String> {
    match route {
        Route::SparqlUpdate => {
            send(
                &app,
                Method::POST,
                "/dataset/update",
                Some("application/sparql-update"),
                WRITTEN_UPDATE,
            )
            .await
        }
        Route::Rdf4jCommit => {
            let begun = send(
                &app,
                Method::POST,
                "/repositories/nrese/transactions",
                None,
                "",
            )
            .await?;
            if begun.status != StatusCode::CREATED {
                return Err(format!(
                    "transaction begin failed: {} ({})",
                    begun.status, begun.body
                ));
            }
            let tx = begun
                .location
                .ok_or_else(|| "transaction begin returned no Location".to_owned())?;
            let add_uri = format!("{tx}?action=ADD");
            let added = send(
                &app,
                Method::PUT,
                &add_uri,
                Some("text/turtle"),
                WRITTEN_TURTLE,
            )
            .await?;
            if added.status != StatusCode::OK {
                return Err(format!(
                    "transaction ADD failed: {} ({})",
                    added.status, added.body
                ));
            }
            let commit_uri = format!("{tx}?action=COMMIT");
            send(&app, Method::PUT, &commit_uri, None, "").await
        }
        Route::Rdf4jStatements => {
            send(
                &app,
                Method::POST,
                "/repositories/nrese/statements",
                Some("text/turtle"),
                WRITTEN_TURTLE,
            )
            .await
        }
        Route::GraphStore => {
            send(
                &app,
                Method::POST,
                "/dataset/data?default",
                Some("text/turtle"),
                WRITTEN_TURTLE,
            )
            .await
        }
    }
}

/// Spec: a write holding the writer slot whose delta reasoning stops because a
/// reasoning reconfiguration retired its pipeline is told 503 with `Retry-After`
/// and the reconfiguration sentence, publishes nothing, and succeeds when sent
/// again under the new reasoning. Every route is checked; failures are reported
/// together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_stopped_by_reconfiguration_answer_service_unavailable() {
    let mut wrong = Vec::new();
    for route in Route::ALL {
        let state = test_state_with_store_config(
            StoreConfig::in_memory(),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .expect("server state");
        let app = nrese_server::build_app(state.clone());

        let seeded = send(
            &app,
            Method::POST,
            "/dataset/update",
            Some("application/sparql-update"),
            SEED_UPDATE,
        )
        .await
        .expect("seed update");
        assert_eq!(
            seeded.status,
            StatusCode::NO_CONTENT,
            "{route}: seed failed: {}",
            seeded.body
        );
        assert!(
            !ask(&app, "<urn:x:a> <urn:x:p> <urn:x:c>")
                .await
                .expect("pre-switch ask"),
            "{route}: RDFS must not infer owl:TransitiveProperty before the switch"
        );

        // 1 & 2. Admit a write on the current pipeline and hold it with the writer slot
        //        held just before delta reasoning starts.
        let old_pipeline = state.pipeline();
        let hold = old_pipeline.hold_before_delta_reasoning();
        let write_task = tokio::spawn(send_write(app.clone(), route));
        hold.wait(DEADLINE);

        // 3. Start a real reasoning switch (`rdfs` -> `owl2-rl`) and wait until it has
        //    retired the old pipeline before blocking on the writer slot in `settle`.
        let patch_app = app.clone();
        let patch_task = tokio::spawn(async move {
            send(
                &patch_app,
                Method::PATCH,
                "/api/v1/repositories/nrese",
                Some("application/json"),
                r#"{"reasoning":"owl2-rl"}"#,
            )
            .await
        });
        tokio::time::timeout(DEADLINE, async {
            while !old_pipeline.is_retired() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("PATCH did not retire the old pipeline in time");

        // 4. Release the write so its delta reasoning sees retirement, then await both.
        assert!(
            hold.release(DEADLINE),
            "{route}: held write resumed before release"
        );
        let answer = write_task
            .await
            .expect("write task joined")
            .expect("write request");
        let switched = patch_task
            .await
            .expect("patch task joined")
            .expect("patch request");

        eprintln!(
            "WRITE_RECONFIGURED_ROW route={route} status={} retry_after={:?}",
            answer.status.as_u16(),
            answer.retry_after
        );

        // 1. Status is 503 (408 before the fix).
        if answer.status != StatusCode::SERVICE_UNAVAILABLE {
            wrong.push(format!(
                "{route}: status {} where 503 belongs (body: {})",
                answer.status, answer.body
            ));
        } else {
            // 2. Body's sentence and `Retry-After`.
            let detail = serde_json::from_str::<Value>(&answer.body)
                .ok()
                .and_then(|json| json["detail"].as_str().map(str::to_owned));
            if detail.as_deref() != Some(RECONFIGURED) {
                wrong.push(format!(
                    "{route}: detail was {detail:?}, expected {RECONFIGURED:?} (body: {})",
                    answer.body
                ));
            }
            if answer.retry_after.as_deref() != Some("1") {
                wrong.push(format!(
                    "{route}: Retry-After was {:?}, expected Some(\"1\")",
                    answer.retry_after
                ));
            }
        }

        // 3. Nothing of the write was published.
        if ask(&app, WRITTEN_TRIPLE).await.expect("post-abort ask") {
            wrong.push(format!("{route}: stopped write was published"));
        }

        // 4. After the switch completes, the repository serves the new reasoning and
        //    the same write sent again succeeds.
        if switched.status != StatusCode::OK {
            wrong.push(format!(
                "{route}: PATCH failed: {} ({})",
                switched.status, switched.body
            ));
        } else {
            let reasoning = serde_json::from_str::<Value>(&switched.body)
                .ok()
                .and_then(|json| json["reasoning"].as_str().map(str::to_owned));
            if reasoning.as_deref() != Some("owl2-rl") {
                wrong.push(format!(
                    "{route}: PATCH reported reasoning {reasoning:?}, expected Some(\"owl2-rl\")"
                ));
            }
        }
        if !ask(&app, "<urn:x:a> <urn:x:p> <urn:x:c>")
            .await
            .expect("post-switch reasoning ask")
        {
            wrong.push(format!(
                "{route}: repository does not serve owl2-rl transitivity after switch"
            ));
        }
        let retried = send_write(app.clone(), route)
            .await
            .expect("retried write request");
        if retried.status != route.success_status() {
            wrong.push(format!(
                "{route}: retried write returned {} where {} belongs ({})",
                retried.status,
                route.success_status(),
                retried.body
            ));
        }
        if !ask(&app, WRITTEN_TRIPLE).await.expect("post-retry ask") {
            wrong.push(format!("{route}: retried write was not published"));
        }
        if !ask(&app, "<urn:x:a> <urn:x:p> <urn:x:d>")
            .await
            .expect("post-retry reasoning ask")
        {
            wrong.push(format!(
                "{route}: retried write was not reasoned under owl2-rl"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
