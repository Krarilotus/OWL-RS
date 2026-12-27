#![cfg(feature = "fault-points")]
//! A write that stops because its repository was reconfigured is told 503 with
//! `Retry-After` and the reconfiguration message, never 408; nothing of it is
//! published; and once the switch completes, the repository serves the new
//! reasoning and the same write sent again succeeds.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::{MutationPipeline, StoreConfig};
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
const DL_UNION_SEED: &str = "PREFIX : <http://example.com/> \
    PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    INSERT DATA { \
        :A owl:equivalentClass [ owl:unionOf ( :B :C ) ] . \
        :B owl:disjointWith :D . \
        :C owl:disjointWith :D . \
    }";
const DL_INCONSISTENT_UPDATE: &str = "PREFIX : <http://example.com/> \
    INSERT DATA { :x a :A , :D . }";
const DL_INCONSISTENT_TRIPLE: &str = "<http://example.com/x> a <http://example.com/D>";
const DISJOINT_SEED: &str = "INSERT DATA { \
    <urn:x:A> <http://www.w3.org/2002/07/owl#disjointWith> <urn:x:B> . \
}";
const DISJOINT_UPDATE: &str = "INSERT DATA { \
    <urn:x:bad> a <urn:x:A> , <urn:x:B> . \
}";
const DISJOINT_TRIPLE: &str = "<urn:x:bad> a <urn:x:A>";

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
        let app = crate::support::build_app(state.clone());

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

async fn start_switch_and_wait_retired(
    app: &Router,
    old_pipeline: &Arc<MutationPipeline>,
    reasoning: &'static str,
) -> tokio::task::JoinHandle<Result<Answer, String>> {
    let patch_app = app.clone();
    let body = format!(r#"{{"reasoning":"{reasoning}"}}"#);
    let patch_task = tokio::spawn(async move {
        send(
            &patch_app,
            Method::PATCH,
            "/api/v1/repositories/nrese",
            Some("application/json"),
            &body,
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
    patch_task
}

fn assert_reconfigured_body(answer: &Answer, context: &str) {
    let detail = serde_json::from_str::<Value>(&answer.body)
        .ok()
        .and_then(|json| json["detail"].as_str().map(str::to_owned));
    assert_eq!(
        detail.as_deref(),
        Some(RECONFIGURED),
        "{context}: unexpected detail (body: {})",
        answer.body
    );
    assert_eq!(
        answer.retry_after.as_deref(),
        Some("1"),
        "{context}: expected Retry-After: 1"
    );
}

/// Spec: under `owl2-dl`, an OWL 2 DL-inconsistent write (refused 4xx when nothing
/// interrupts it) whose DL gate is cut short by a real reasoning reconfiguration answers
/// 503 with `Retry-After` and the reconfiguration sentence, and publishes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dl_inconsistent_write_cut_in_dl_gate_by_reconfiguration_answers_503() {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Dl),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let seeded = send(
        &app,
        Method::POST,
        "/dataset/update",
        Some("application/sparql-update"),
        DL_UNION_SEED,
    )
    .await
    .expect("seed update");
    assert_eq!(
        seeded.status,
        StatusCode::NO_CONTENT,
        "seed failed: {}",
        seeded.body
    );

    // (a) Control: the same OWL 2 DL-inconsistent write with no reconfiguration is refused
    //     by the DL gate (4xx) and not published.
    let control = send(
        &app,
        Method::POST,
        "/dataset/update",
        Some("application/sparql-update"),
        DL_INCONSISTENT_UPDATE,
    )
    .await
    .expect("control update");
    let control_published = ask(&app, DL_INCONSISTENT_TRIPLE)
        .await
        .expect("control ask");
    eprintln!(
        "WRITE_RECONFIGURED_DL_CONTROL status={} published={control_published}",
        control.status.as_u16()
    );
    assert_eq!(
        control.status,
        StatusCode::BAD_REQUEST,
        "control DL-inconsistent write must be refused (400), got {} ({})",
        control.status,
        control.body
    );
    let control_json: Value =
        serde_json::from_str(&control.body).expect("control rejection problem JSON");
    assert_eq!(
        control_json["type"].as_str(),
        Some("https://nrese.dev/problems/reasoner-reject"),
        "control rejection type mismatch: {}",
        control.body
    );
    assert!(
        control_json["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("OWL 2 DL")),
        "control rejection detail must name OWL 2 DL: {}",
        control.body
    );
    assert!(
        !control_json["reasoner_reject"].is_null(),
        "control rejection must include reasoner_reject: {}",
        control.body
    );
    assert!(
        !control_published,
        "control refused DL-inconsistent write must not be published"
    );

    // (b)/(c) Hold the same write after delta reasoning's retirement check and before the
    //         DL bounds and gate, retire by a real reasoning change (`owl2-dl` -> `owl2-rl`),
    //         and release.
    let old_pipeline = state.pipeline();
    let hold = old_pipeline.hold_before_dl_gate();
    let write_app = app.clone();
    let write_task = tokio::spawn(async move {
        send(
            &write_app,
            Method::POST,
            "/dataset/update",
            Some("application/sparql-update"),
            DL_INCONSISTENT_UPDATE,
        )
        .await
    });
    hold.wait(DEADLINE);

    let patch_task = start_switch_and_wait_retired(&app, &old_pipeline, "owl2-rl").await;
    assert!(
        hold.release(DEADLINE),
        "held DL write resumed before release"
    );

    let answer = write_task
        .await
        .expect("write task joined")
        .expect("write request");
    let switched = patch_task
        .await
        .expect("patch task joined")
        .expect("patch request");
    assert_eq!(
        switched.status,
        StatusCode::OK,
        "PATCH to owl2-rl failed: {} ({})",
        switched.status,
        switched.body
    );

    let published = ask(&app, DL_INCONSISTENT_TRIPLE)
        .await
        .expect("post-switch ask");
    eprintln!(
        "WRITE_RECONFIGURED_DL status={} published={published} retry_after={:?}",
        answer.status.as_u16(),
        answer.retry_after
    );

    // 1. Status first (red before fix: 204 and published=true).
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "DL-inconsistent write stopped in DL gate must answer 503, got {} (published={published}, body={})",
        answer.status,
        answer.body
    );
    // 2. Body and Retry-After.
    assert_reconfigured_body(&answer, "DL gate stopped by reconfiguration");
    // 3. Nothing published.
    assert!(
        !published,
        "DL-inconsistent write stopped by reconfiguration must not be published"
    );
}

/// Spec: a rule-violating write whose rejection follow-up (explanation) is stopped by a
/// reasoning reconfiguration answers 503 with `Retry-After` and the reconfiguration
/// sentence rather than a 400 with a cut explanation, and publishes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_violating_write_stopped_in_rejection_followup_by_reconfiguration_answers_503() {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let seeded = send(
        &app,
        Method::POST,
        "/dataset/update",
        Some("application/sparql-update"),
        DISJOINT_SEED,
    )
    .await
    .expect("seed update");
    assert_eq!(
        seeded.status,
        StatusCode::NO_CONTENT,
        "seed failed: {}",
        seeded.body
    );

    let old_pipeline = state.pipeline();
    let hold = old_pipeline.hold_before_rejection_followup();
    let write_app = app.clone();
    let write_task = tokio::spawn(async move {
        send(
            &write_app,
            Method::POST,
            "/dataset/update",
            Some("application/sparql-update"),
            DISJOINT_UPDATE,
        )
        .await
    });
    hold.wait(DEADLINE);

    let patch_task = start_switch_and_wait_retired(&app, &old_pipeline, "rdfs").await;
    assert!(
        hold.release(DEADLINE),
        "held rejecting write resumed before release"
    );

    let answer = write_task
        .await
        .expect("write task joined")
        .expect("write request");
    let switched = patch_task
        .await
        .expect("patch task joined")
        .expect("patch request");
    assert_eq!(
        switched.status,
        StatusCode::OK,
        "PATCH to rdfs failed: {} ({})",
        switched.status,
        switched.body
    );

    let has_explanation = serde_json::from_str::<Value>(&answer.body)
        .ok()
        .is_some_and(|json| !json["reasoner_reject"].is_null());
    let published = ask(&app, DISJOINT_TRIPLE).await.expect("post-switch ask");
    eprintln!(
        "WRITE_RECONFIGURED_REJECT status={} has_explanation={has_explanation} published={published} retry_after={:?}",
        answer.status.as_u16(),
        answer.retry_after
    );

    // 1. Status first (red before fix: 400 with has_explanation=false).
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "write stopped in rejection follow-up must answer 503, got {} (has_explanation={has_explanation}, published={published}, body={})",
        answer.status,
        answer.body
    );
    // 2. Body and Retry-After.
    assert_reconfigured_body(&answer, "rejection follow-up stopped by reconfiguration");
    // 3. Nothing published.
    assert!(
        !published,
        "rule-violating write stopped by reconfiguration must not be published"
    );
}

/// Spec: a write whose reasoning completed without any stop firing still commits (2xx)
/// even if the pipeline retires before the commit claim, and the reconfiguration's
/// rebuild includes the committed write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_without_fired_stop_still_commits_before_reconfiguration_rebuild() {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Rdfs),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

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
        "seed failed: {}",
        seeded.body
    );
    assert!(
        !ask(&app, "<urn:x:a> <urn:x:p> <urn:x:c>")
            .await
            .expect("pre-switch ask"),
        "RDFS must not infer owl:TransitiveProperty before the switch"
    );

    let old_pipeline = state.pipeline();
    let hold = old_pipeline.hold_before_commit_claim();
    let write_app = app.clone();
    let write_task = tokio::spawn(async move {
        send(
            &write_app,
            Method::POST,
            "/dataset/update",
            Some("application/sparql-update"),
            WRITTEN_UPDATE,
        )
        .await
    });
    hold.wait(DEADLINE);

    let patch_task = start_switch_and_wait_retired(&app, &old_pipeline, "owl2-rl").await;
    assert!(
        hold.release(DEADLINE),
        "held write at commit claim resumed before release"
    );

    let answer = write_task
        .await
        .expect("write task joined")
        .expect("write request");
    let switched = patch_task
        .await
        .expect("patch task joined")
        .expect("patch request");
    assert_eq!(
        switched.status,
        StatusCode::OK,
        "PATCH to owl2-rl failed: {} ({})",
        switched.status,
        switched.body
    );

    eprintln!(
        "WRITE_RECONFIGURED_CONTROL status={}",
        answer.status.as_u16()
    );

    // 1. Status first: still commits (204).
    assert_eq!(
        answer.status,
        StatusCode::NO_CONTENT,
        "write without a fired stop must still commit (204), got {} ({})",
        answer.status,
        answer.body
    );
    // 2. Body: empty 204 response.
    assert!(
        answer.body.is_empty(),
        "expected empty 204 body, got {}",
        answer.body
    );
    // 3. What was published: both the write and the switch's owl2-rl rebuild over it.
    assert!(
        ask(&app, WRITTEN_TRIPLE).await.expect("post-commit ask"),
        "committed write must be published"
    );
    assert!(
        ask(&app, "<urn:x:a> <urn:x:p> <urn:x:d>")
            .await
            .expect("post-switch rebuild ask"),
        "switch rebuild under owl2-rl must include the committed write"
    );
}

/// Spec (docs/ops/http-api.md, `DELETE /api/v1/repositories/{id}`: the repository is removed
/// for good at once): a write that hasn't committed when the removal is answered is refused
/// as any write to a retired pipeline is (503 with `Retry-After`) and publishes nothing. Sent
/// again, it finds no repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_held_at_its_commit_while_its_repository_is_removed_is_refused() {
    const REPOSITORY: &str = "/api/v1/repositories/removed";
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Rdfs),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());
    let json = Some("application/json");
    let created = send(&app, Method::PUT, REPOSITORY, json, "{}")
        .await
        .expect("creation");
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let repository = state.repositories().get("removed").unwrap();
    let pipeline = repository.pipeline.read().clone();

    let hold = pipeline.hold_before_commit_claim();
    let write = |app: Router| async move {
        let uri = format!("{REPOSITORY}/update");
        let update = Some("application/sparql-update");
        send(&app, Method::POST, &uri, update, WRITTEN_UPDATE)
            .await
            .expect("write request")
    };
    let held = tokio::spawn(write(app.clone()));
    hold.wait(DEADLINE);
    let removed = send(&app, Method::DELETE, REPOSITORY, None, "")
        .await
        .expect("removal");
    assert_eq!(removed.status, StatusCode::NO_CONTENT, "{}", removed.body);
    assert!(hold.release(DEADLINE), "the write went on before release");

    let answer = held.await.expect("write task joined");
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        answer.body
    );
    assert_eq!(answer.retry_after.as_deref(), Some("1"));
    let published = pipeline
        .store()
        .execute_query_str(&format!("ASK {{ {WRITTEN_TRIPLE} }}"))
        .expect("the removed store's state");
    let published = String::from_utf8(published.payload).expect("UTF-8");
    assert!(published.contains("false"), "{published}");
    let again = write(app).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND, "{}", again.body);
}

/// Spec (docs/ops/http-api.md, `/healthz`: public liveness): a server with one thread for its
/// requests answers it while a removal waits, on either route, here for a change of the
/// repository's reasoning that itself waits for a held commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_server_answers_while_a_removal_waits_for_a_commit() {
    const REPOSITORY: &str = "/api/v1/repositories/removed";
    let json = Some("application/json");
    for route in [REPOSITORY, "/repositories/removed"] {
        let state = test_state_with_store_config(
            StoreConfig::in_memory(),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .expect("server state");
        let app = crate::support::build_app(state.clone());
        let request = |method, uri, content_type, body| {
            let app = app.clone();
            tokio::spawn(async move { send(&app, method, uri, content_type, body).await.unwrap() })
        };
        let created = request(Method::PUT, REPOSITORY, json, "{}").await.unwrap();
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
        let repository = state.repositories().get("removed").unwrap();
        let pipeline = repository.pipeline.read().clone();
        let hold = pipeline.hold_before_commit_claim();
        let update = Some("application/sparql-update");
        let uri = "/api/v1/repositories/removed/update";
        let write = request(Method::POST, uri, update, WRITTEN_UPDATE);
        hold.wait(DEADLINE);
        let rl = r#"{"reasoning":"owl2-rl"}"#;
        let change = request(Method::PATCH, REPOSITORY, json, rl);
        while !pipeline.is_retired() {
            assert!(!change.is_finished(), "the change doesn't wait");
            std::thread::sleep(Duration::from_millis(1));
        }
        // One task, the removal first: if it keeps the thread, the other isn't asked. This
        // thread waits without the runtime, whose clock would stand still too.
        let (answered, heard) = std::sync::mpsc::channel();
        let both = tokio::spawn(async move {
            let removal = send(&app, Method::DELETE, route, None, "");
            let alive = async {
                let answer = send(&app, Method::GET, "/healthz", None, "").await;
                answered.send(answer.unwrap().status).unwrap();
            };
            tokio::join!(removal, alive).0.unwrap()
        });
        let alive = heard.recv_timeout(DEADLINE);
        let waits = !both.is_finished();
        assert!(hold.release(DEADLINE), "the write went on before release");
        assert_eq!(alive, Ok(StatusCode::OK), "{route}");
        assert!(waits, "{route}: the removal didn't wait");
        assert_eq!(write.await.unwrap().status, StatusCode::NO_CONTENT);
        assert_eq!(change.await.unwrap().status, StatusCode::OK);
        assert_eq!(both.await.unwrap().status, StatusCode::NO_CONTENT);
    }
}
