#![cfg(feature = "fault-points")]
//! Specs for registered-rules rebuilds over HTTP: held import and explicit rebuild
//! across rule changes, unavailable repository during import, and repository removal
//! while an import rebuild runs.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use jsonwebtoken::{EncodingKey, Header, encode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::auth::{AuthConfig, JwtBearerConfig};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use serde::Serialize;
use serde_json::{Value, json};
use tower::util::ServiceExt;

use crate::support::{body_text, test_state_with_store_config};

const DEADLINE: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const DELETE_BOUND: Duration = Duration::from_secs(1);
const HOLD_AFTER_DELETE: Duration = Duration::from_millis(1500);

const ACCESS_POLICY: &str = r#"
default = "deny"
inferred = "supported"

[[role]]
name = "analyst"
read = ["http://example.com/g/pub/*"]
default_graph = "read"
"#;

const IMPORT_TURTLE: &str = "\
<urn:rr:p> a <http://www.w3.org/2002/07/owl#TransitiveProperty> .
<urn:rr:a> <urn:rr:p> <urn:rr:b> .
<urn:rr:b> <urn:rr:p> <urn:rr:c> .
";

const P1_RULES_N3: &str = "\
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rr: <urn:rr:> .
{ ?x rr:p ?y } => { ?x rdf:type rr:P1Only } .
";

const ASK_P0: &str = "ASK { <urn:rr:a> <urn:rr:p> <urn:rr:c> }";
const ASK_P1: &str = "ASK { <urn:rr:a> a <urn:rr:P1Only> }";
const NT_P0: &str = "<urn:rr:a> <urn:rr:p> <urn:rr:c> .";
const NT_P1: &str =
    "<urn:rr:a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:rr:P1Only> .";
const PLAIN_UPDATE: &str = "INSERT DATA { <urn:rr:plain> <urn:rr:mark> <urn:rr:v1> }";

const ADMIN: &[&str] = &["nrese.admin"];
const RESTRICTED: &[&str] = &["nrese.read", "analyst"];

#[derive(Serialize)]
struct Claims {
    exp: usize,
    roles: Vec<String>,
}

fn token(roles: &[&str]) -> String {
    encode(
        &Header::default(),
        &Claims {
            exp: 4_102_444_800,
            roles: roles.iter().map(|role| (*role).to_owned()).collect(),
        },
        &EncodingKey::from_secret(b"test-secret"),
    )
    .expect("jwt")
}

fn policy_with_access() -> PolicyConfig {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("access.toml");
    std::fs::write(&path, ACCESS_POLICY).expect("write access policy");
    PolicyConfig {
        auth: AuthConfig::BearerJwt(JwtBearerConfig {
            shared_secret: "test-secret".to_owned(),
            issuer: None,
            audience: None,
            read_role: "nrese.read".to_owned(),
            admin_role: "nrese.admin".to_owned(),
            leeway_seconds: 0,
        }),
        access: Some(Arc::new(
            nrese_server::access::load(&path).expect("load access policy"),
        )),
        ..PolicyConfig::default()
    }
}

fn p1_patch_body() -> String {
    json!({
        "reasoning": "rdfs",
        "rules": {
            "name": "p1.n3",
            "format": "n3",
            "text": P1_RULES_N3,
        },
    })
    .to_string()
}

struct Answer {
    status: StatusCode,
    completeness: Option<String>,
    body: String,
}

async fn send(
    app: &Router,
    roles: Option<&[&str]>,
    method: Method,
    uri: &str,
    accept: Option<&str>,
    content_type: Option<&str>,
    body: &str,
) -> Answer {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(roles) = roles {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {}", token(roles)));
    }
    if let Some(accept) = accept {
        builder = builder.header(header::ACCEPT, accept);
    }
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let request = builder
        .body(Body::from(body.to_owned()))
        .expect("build request");
    let response = app.clone().oneshot(request).await.expect("oneshot");
    let status = response.status();
    let completeness = response
        .headers()
        .get("nrese-completeness")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = body_text(response).await.expect("response body");
    Answer {
        status,
        completeness,
        body,
    }
}

fn ask_boolean(answer: &Answer) -> String {
    if answer.status != StatusCode::OK {
        return "err".to_owned();
    }
    serde_json::from_str::<Value>(&answer.body)
        .ok()
        .and_then(|json| json["boolean"].as_bool())
        .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
}

fn header_or_none(value: Option<&str>) -> &str {
    value.unwrap_or("none")
}

fn completeness_regime(header: Option<&str>) -> Option<&str> {
    header?
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("regime="))
}

async fn wait_for_job_end(app: &Router, job_path: &str, deadline: Duration) -> Value {
    let started = Instant::now();
    loop {
        let answer = send(
            app,
            None,
            Method::GET,
            job_path,
            Some("application/json"),
            None,
            "",
        )
        .await;
        assert_eq!(
            answer.status,
            StatusCode::OK,
            "GET {job_path} failed: {} ({})",
            answer.status,
            answer.body
        );
        let job: Value = serde_json::from_str(&answer.body).expect("parse job view");
        let state = job["state"].as_str().unwrap_or("none");
        if state != "running" {
            return job;
        }
        assert!(
            started.elapsed() < deadline,
            "import job {job_path} did not end within {deadline:?} (last view: {job})"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn assert_registered_answers(
    app: &Router,
    roles: Option<&[&str]>,
    check_restricted: bool,
    case: &str,
    phase: &str,
    expected_regime: Option<&str>,
) {
    let q_p0 = send(
        app,
        roles,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_P0,
    )
    .await;
    let q_p1 = send(
        app,
        roles,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_P1,
    )
    .await;
    println!(
        "RETIRED_REBUILD route=sparql_query case={case} phase={phase} \
         status={}/{} completeness_p0={:?} completeness_p1={:?} has_p0={} has_p1={}",
        q_p0.status.as_u16(),
        q_p1.status.as_u16(),
        header_or_none(q_p0.completeness.as_deref()),
        header_or_none(q_p1.completeness.as_deref()),
        ask_boolean(&q_p0),
        ask_boolean(&q_p1),
    );
    assert_eq!(
        q_p0.status,
        StatusCode::OK,
        "{case}/{phase}: SPARQL ASK_P0 failed: {}",
        q_p0.body
    );
    assert_eq!(
        q_p1.status,
        StatusCode::OK,
        "{case}/{phase}: SPARQL ASK_P1 failed: {}",
        q_p1.body
    );
    assert_eq!(
        ask_boolean(&q_p0),
        "false",
        "{case}/{phase}: must not serve statement inferred only under retired owl2-rl rules \
         (completeness={:?})",
        header_or_none(q_p0.completeness.as_deref()),
    );
    assert_ne!(
        completeness_regime(q_p0.completeness.as_deref()),
        Some("owl2-rl"),
        "{case}/{phase}: nrese-completeness must not claim retired owl2-rl regime (header={:?})",
        header_or_none(q_p0.completeness.as_deref()),
    );
    assert_ne!(
        completeness_regime(q_p1.completeness.as_deref()),
        Some("owl2-rl"),
        "{case}/{phase}: nrese-completeness must not claim retired owl2-rl regime (header={:?})",
        header_or_none(q_p1.completeness.as_deref()),
    );

    let stmts = send(
        app,
        roles,
        Method::GET,
        "/repositories/nrese/statements?infer=true",
        Some("application/n-triples"),
        None,
        "",
    )
    .await;
    assert_eq!(
        stmts.status,
        StatusCode::OK,
        "{case}/{phase}: GET statements failed: {}",
        stmts.body
    );
    assert!(
        !stmts.body.contains(NT_P0),
        "{case}/{phase}: GET statements must not serve retired owl2-rl statement"
    );

    match expected_regime {
        Some(regime) => {
            assert_eq!(
                ask_boolean(&q_p1),
                "true",
                "{case}/{phase}: must serve statement inferred under new rules (completeness={:?})",
                header_or_none(q_p1.completeness.as_deref()),
            );
            assert_eq!(
                completeness_regime(q_p0.completeness.as_deref()),
                Some(regime),
                "{case}/{phase}: nrese-completeness must claim new rules' regime (header={:?})",
                header_or_none(q_p0.completeness.as_deref()),
            );
            assert_eq!(
                completeness_regime(q_p1.completeness.as_deref()),
                Some(regime),
                "{case}/{phase}: nrese-completeness must claim new rules' regime (header={:?})",
                header_or_none(q_p1.completeness.as_deref()),
            );
            assert!(
                stmts.body.contains(NT_P1),
                "{case}/{phase}: GET statements must include statement inferred under new rules"
            );
        }
        None => {
            assert_eq!(
                ask_boolean(&q_p1),
                "false",
                "{case}/{phase}: disabled reasoning must not serve inferred statements"
            );
            assert!(
                !stmts.body.contains(NT_P1),
                "{case}/{phase}: disabled reasoning must not serve inferred statements"
            );
        }
    }

    if check_restricted {
        let r_p0 = send(
            app,
            Some(RESTRICTED),
            Method::POST,
            "/dataset/query",
            Some("application/sparql-results+json"),
            Some("application/sparql-query"),
            ASK_P0,
        )
        .await;
        assert_eq!(
            r_p0.status,
            StatusCode::OK,
            "{case}/{phase}: restricted reader query failed: {} ({})",
            r_p0.status,
            r_p0.body
        );
        assert_eq!(
            ask_boolean(&r_p0),
            "false",
            "{case}/{phase}: restricted reader must not see retired owl2-rl statement"
        );
    }
}

async fn run_import_hold_case(case: &str, patch_body: String, expected_regime: Option<&str>) {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        policy_with_access(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let hold = state.hold_before_rebuild();
    let import_app = app.clone();
    let import_task = tokio::spawn(async move {
        send(
            &import_app,
            Some(ADMIN),
            Method::POST,
            "/api/v1/repositories/nrese/import",
            Some("application/json"),
            Some("text/turtle"),
            IMPORT_TURTLE,
        )
        .await
    });
    hold.wait(DEADLINE);

    let switched = send(
        &app,
        Some(ADMIN),
        Method::PATCH,
        "/api/v1/repositories/nrese",
        Some("application/json"),
        Some("application/json"),
        &patch_body,
    )
    .await;
    assert!(
        switched.status == StatusCode::OK || switched.status == StatusCode::NO_CONTENT,
        "{case}: PATCH repository settings failed: {} ({})",
        switched.status,
        switched.body
    );

    assert!(
        hold.release(DEADLINE),
        "{case}: held import resumed before release"
    );
    let imported = import_task.await.expect("import task joined");
    assert_eq!(
        imported.status,
        StatusCode::OK,
        "{case}: held import must succeed: {} ({})",
        imported.status,
        imported.body
    );

    assert_registered_answers(
        &app,
        Some(ADMIN),
        true,
        case,
        "after_import",
        expected_regime,
    )
    .await;

    let written = send(
        &app,
        Some(ADMIN),
        Method::POST,
        "/dataset/update",
        None,
        Some("application/sparql-update"),
        PLAIN_UPDATE,
    )
    .await;
    assert_eq!(
        written.status,
        StatusCode::NO_CONTENT,
        "{case}: plain write failed: {} ({})",
        written.status,
        written.body
    );

    assert_registered_answers(
        &app,
        Some(ADMIN),
        true,
        case,
        "after_plain_write",
        expected_regime,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn import_rebuild_held_across_rule_change_serves_new_rules_not_retired_rules() {
    run_import_hold_case("import_rl_to_rdfs_custom", p1_patch_body(), Some("custom")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn import_rebuild_held_across_disabling_reasoning_serves_no_retired_inferences() {
    let patch_body = json!({
        "reasoning": "disabled",
    })
    .to_string();
    run_import_hold_case("import_rl_to_disabled", patch_body, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_rebuild_held_across_rule_change_serves_new_rules_not_retired_rules() {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let seeded = send(
        &app,
        None,
        Method::POST,
        "/api/v1/repositories/nrese/import",
        Some("application/json"),
        Some("text/turtle"),
        IMPORT_TURTLE,
    )
    .await;
    assert_eq!(
        seeded.status,
        StatusCode::OK,
        "seed import failed: {} ({})",
        seeded.status,
        seeded.body
    );

    let hold = state.hold_before_rebuild();
    let rebuild_app = app.clone();
    let rebuild_task = tokio::spawn(async move {
        send(
            &rebuild_app,
            None,
            Method::POST,
            "/api/v1/repositories/nrese/reasoning/rematerialise",
            Some("application/json"),
            None,
            "",
        )
        .await
    });
    hold.wait(DEADLINE);

    let switched = send(
        &app,
        None,
        Method::PATCH,
        "/api/v1/repositories/nrese",
        Some("application/json"),
        Some("application/json"),
        &p1_patch_body(),
    )
    .await;
    assert!(
        switched.status == StatusCode::OK || switched.status == StatusCode::NO_CONTENT,
        "PATCH repository settings failed: {} ({})",
        switched.status,
        switched.body
    );

    assert!(
        hold.release(DEADLINE),
        "held explicit rebuild resumed before release"
    );
    let rebuilt = rebuild_task.await.expect("rebuild task joined");
    assert_eq!(
        rebuilt.status,
        StatusCode::OK,
        "explicit rebuild must succeed under new rules: {} ({})",
        rebuilt.status,
        rebuilt.body
    );

    assert_registered_answers(
        &app,
        None,
        false,
        "explicit_rebuild_rl_to_rdfs_custom",
        "after_rebuild",
        Some("custom"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn import_ends_with_load_revision_when_repository_becomes_unavailable_before_rebuild() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = test_state_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let repo_id = "unavailable-during-import";
    let created = send(
        &app,
        None,
        Method::PUT,
        &format!("/api/v1/repositories/{repo_id}"),
        Some("application/json"),
        None,
        "",
    )
    .await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "PUT repository failed: {} ({})",
        created.status,
        created.body
    );
    let repo_store = Arc::clone(
        state
            .repositories()
            .get(repo_id)
            .expect("created repository")
            .pipeline
            .read()
            .store(),
    );

    let hold = state.hold_before_rebuild();
    let started = send(
        &app,
        None,
        Method::POST,
        &format!("/api/v1/repositories/{repo_id}/import?async=true"),
        Some("application/json"),
        Some("text/turtle"),
        IMPORT_TURTLE,
    )
    .await;
    assert_eq!(
        started.status,
        StatusCode::ACCEPTED,
        "async import must start with 202: {} ({})",
        started.status,
        started.body
    );
    let started_json: Value = serde_json::from_str(&started.body).expect("parse job started");
    let job_path = started_json["path"].as_str().expect("job path").to_owned();

    hold.wait(DEADLINE);
    let load_rev = repo_store.current_revision();
    assert!(
        load_rev >= 1,
        "bulk load must have published before rebuild hold"
    );

    // Block reasoning.state.tmp so both the new rules' marker write and the rollback's fail,
    // leaving the repository unavailable.
    let blocker = dir
        .path()
        .join("repositories")
        .join(repo_id)
        .join("reasoning.state.tmp");
    std::fs::create_dir(&blocker).expect("block reasoning marker");

    let switched = send(
        &app,
        None,
        Method::PATCH,
        &format!("/api/v1/repositories/{repo_id}"),
        Some("application/json"),
        Some("application/json"),
        &p1_patch_body(),
    )
    .await;
    assert_eq!(
        switched.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "PATCH whose rollback fails must answer 500: {} ({})",
        switched.status,
        switched.body
    );
    assert!(
        repo_store.unavailable().is_some(),
        "repository store must be marked unavailable after failed rollback"
    );
    assert!(
        state.repositories().unavailable(repo_id).is_some(),
        "catalogue must list repository unavailable after failed rollback"
    );

    // Remove the filesystem fault before releasing the held import so the old unguarded
    // rematerialise would otherwise succeed instead of failing for unavailability.
    std::fs::remove_dir(&blocker).expect("remove marker blocker");

    assert!(hold.release(DEADLINE), "held import resumed before release");
    let finished_job = wait_for_job_end(&app, &job_path, DEADLINE).await;
    let job_state = finished_job["state"].as_str().unwrap_or("none");
    let job_error = finished_job["error"].as_str().unwrap_or("none");
    let report_rev = finished_job["report"]["revision"].as_u64();
    println!(
        "RETIRED_REBUILD route=import_unavailable load_rev={load_rev} \
         job_state={job_state:?} report_rev={report_rev:?} job_error={job_error:?}"
    );
    assert_eq!(
        job_state, "failed",
        "import job must fail when its repository became unavailable before rebuild \
         (job={finished_job})"
    );
    assert!(
        job_error.contains(&load_rev.to_string()),
        "failed import job error must name its published load revision {load_rev}: {job_error:?}"
    );
    assert_eq!(
        report_rev,
        Some(load_rev),
        "failed import job report must carry its published load revision: {finished_job}"
    );
}

const ASK_ANY: &str = "ASK { ?s ?p ?o }";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_repository_during_import_rebuild_ends_not_found_unserved_and_recreates_empty() {
    // Use rdfs-plus: it still derives the transitive closure over IMPORT_TURTLE (prp-trp)
    // while carrying no built-in axiomatic triples, so a freshly created empty repository
    // answers false to an unrestricted `ASK { ?s ?p ?o }`.
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::RdfsPlus),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let repo_id = "removed-during-import";
    let repo_uri = format!("/api/v1/repositories/{repo_id}");
    let query_uri = format!("{repo_uri}/query");
    let created = send(
        &app,
        None,
        Method::PUT,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "PUT repository failed: {} ({})",
        created.status,
        created.body
    );

    let hold = state.hold_before_rebuild();
    let started = send(
        &app,
        None,
        Method::POST,
        &format!("{repo_uri}/import?async=true"),
        Some("application/json"),
        Some("text/turtle"),
        IMPORT_TURTLE,
    )
    .await;
    assert_eq!(
        started.status,
        StatusCode::ACCEPTED,
        "async import must start with 202: {} ({})",
        started.status,
        started.body
    );
    let started_json: Value = serde_json::from_str(&started.body).expect("parse job started");
    let job_path = started_json["path"].as_str().expect("job path").to_owned();

    hold.wait(DEADLINE);
    let load_rev = state
        .repositories()
        .get(repo_id)
        .expect("repository exists before removal")
        .pipeline
        .read()
        .store()
        .current_revision();
    assert!(
        load_rev >= 1,
        "bulk load must have published before rebuild hold"
    );

    let delete_started = Instant::now();
    let deleted = tokio::time::timeout(
        Duration::from_secs(5),
        send(&app, None, Method::DELETE, &repo_uri, None, None, ""),
    )
    .await
    .expect("DELETE must answer without waiting for the held import rebuild");
    let delete_elapsed = delete_started.elapsed();
    assert_eq!(
        deleted.status,
        StatusCode::NO_CONTENT,
        "DELETE repository failed: {} ({})",
        deleted.status,
        deleted.body
    );

    // (i) Right after DELETE answered, no route serves the removed repository.
    let get_after_delete = send(
        &app,
        None,
        Method::GET,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    let query_after_delete = send(
        &app,
        None,
        Method::POST,
        &query_uri,
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_ANY,
    )
    .await;

    // Keep the rebuild held well beyond DELETE_BOUND so the rebuild duration clearly exceeds
    // the removal's response bound.
    tokio::time::sleep(HOLD_AFTER_DELETE).await;
    let held_until_release = hold.release(DEADLINE);
    let rebuild_held_ms = delete_started.elapsed().as_millis();

    let finished_job = wait_for_job_end(&app, &job_path, DEADLINE).await;
    let job_state = finished_job["state"].as_str().unwrap_or("none");
    let job_error = finished_job["error"].as_str().unwrap_or("none");

    // (i) Again after the import job ended, no route serves the removed repository.
    let get_after_job = send(
        &app,
        None,
        Method::GET,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    let query_after_job = send(
        &app,
        None,
        Method::POST,
        &query_uri,
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_ANY,
    )
    .await;

    // (iii) Re-creating the repository under the same id starts empty: neither the removed
    // repository's asserted statements nor its inferences appear.
    let recreated = send(
        &app,
        None,
        Method::PUT,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    let recreated_any = send(
        &app,
        None,
        Method::POST,
        &query_uri,
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_ANY,
    )
    .await;
    let recreated_size = send(
        &app,
        None,
        Method::GET,
        &format!("/repositories/{repo_id}/size?infer=true"),
        Some("text/plain"),
        None,
        "",
    )
    .await;

    println!(
        "RETIRED_REBUILD route=import_removed delete_ms={} rebuild_held_ms={rebuild_held_ms} \
         held_until_release={held_until_release} load_rev={load_rev} \
         after_delete={}/{} after_job={}/{} job_state={job_state:?} job_error={job_error:?} \
         recreated_status={} recreated_has_any={} recreated_size={:?}",
        delete_elapsed.as_millis(),
        get_after_delete.status.as_u16(),
        query_after_delete.status.as_u16(),
        get_after_job.status.as_u16(),
        query_after_job.status.as_u16(),
        recreated.status.as_u16(),
        ask_boolean(&recreated_any),
        recreated_size.body.trim(),
    );

    assert!(
        held_until_release,
        "held import rebuild resumed before release"
    );
    assert!(
        delete_elapsed < DELETE_BOUND,
        "repository removal must not wait for an in-flight import rebuild \
         (delete took {delete_elapsed:?}, bound={DELETE_BOUND:?}, rebuild held {rebuild_held_ms} ms)"
    );
    assert_eq!(
        get_after_delete.status,
        StatusCode::NOT_FOUND,
        "GET {repo_uri} must answer 404 right after DELETE: {}",
        get_after_delete.body
    );
    assert_eq!(
        query_after_delete.status,
        StatusCode::NOT_FOUND,
        "POST {query_uri} must answer 404 right after DELETE: {}",
        query_after_delete.body
    );
    assert_eq!(
        get_after_job.status,
        StatusCode::NOT_FOUND,
        "GET {repo_uri} must still answer 404 after the import job ends: {}",
        get_after_job.body
    );
    assert_eq!(
        query_after_job.status,
        StatusCode::NOT_FOUND,
        "POST {query_uri} must still answer 404 after the import job ends: {}",
        query_after_job.body
    );
    assert!(
        job_state == "failed" && job_error.contains(&format!("no repository '{repo_id}'")),
        "an import whose repository was removed while rebuilding must end failed with not-found \
         (state={job_state:?}, error={job_error:?})"
    );
    assert_eq!(
        recreated.status,
        StatusCode::CREATED,
        "re-creating {repo_uri} after removal must succeed with 201: {} ({})",
        recreated.status,
        recreated.body
    );
    assert_eq!(
        recreated_any.status,
        StatusCode::OK,
        "SPARQL query on re-created repository must answer 200: {}",
        recreated_any.body
    );
    assert_eq!(
        ask_boolean(&recreated_any),
        "false",
        "re-created repository must start without the removed repository's statements or inferences"
    );
    assert_eq!(
        recreated_size.status,
        StatusCode::OK,
        "size on re-created repository must answer 200: {}",
        recreated_size.body
    );
    assert_eq!(
        recreated_size.body.trim(),
        "0",
        "re-created repository must have 0 statements (asserted + inferred)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_on_disk_repository_during_import_refuses_recreate_until_old_store_drops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state = test_state_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::RdfsPlus),
    )
    .expect("server state");
    let app = crate::support::build_app(state.clone());

    let repo_id = "removed-on-disk-during-import";
    let repo_uri = format!("/api/v1/repositories/{repo_id}");
    let query_uri = format!("{repo_uri}/query");
    let created = send(
        &app,
        None,
        Method::PUT,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    assert_eq!(
        created.status,
        StatusCode::CREATED,
        "PUT repository failed: {} ({})",
        created.status,
        created.body
    );

    // Hold an Arc to the removed repository's store, modelling an in-flight reader or worker
    // that has not yet dropped its StoreService after DELETE returns.
    let held_store = Arc::clone(
        state
            .repositories()
            .get(repo_id)
            .expect("created repository")
            .pipeline
            .read()
            .store(),
    );

    let hold = state.hold_before_rebuild();
    let started = send(
        &app,
        None,
        Method::POST,
        &format!("{repo_uri}/import?async=true"),
        Some("application/json"),
        Some("text/turtle"),
        IMPORT_TURTLE,
    )
    .await;
    assert_eq!(
        started.status,
        StatusCode::ACCEPTED,
        "async import must start with 202: {} ({})",
        started.status,
        started.body
    );
    let started_json: Value = serde_json::from_str(&started.body).expect("parse job started");
    let job_path = started_json["path"].as_str().expect("job path").to_owned();

    hold.wait(DEADLINE);
    let load_rev = held_store.current_revision();
    assert!(
        load_rev >= 1,
        "bulk load must have published before rebuild hold"
    );

    let delete_started = Instant::now();
    let deleted = tokio::time::timeout(
        Duration::from_secs(5),
        send(&app, None, Method::DELETE, &repo_uri, None, None, ""),
    )
    .await
    .expect("DELETE must answer without waiting for the held import rebuild");
    let delete_elapsed = delete_started.elapsed();
    assert_eq!(
        deleted.status,
        StatusCode::NO_CONTENT,
        "DELETE repository failed: {} ({})",
        deleted.status,
        deleted.body
    );

    let get_after_delete = send(
        &app,
        None,
        Method::GET,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    let query_after_delete = send(
        &app,
        None,
        Method::POST,
        &query_uri,
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_ANY,
    )
    .await;

    tokio::time::sleep(HOLD_AFTER_DELETE).await;
    let held_until_release = hold.release(DEADLINE);
    let rebuild_held_ms = delete_started.elapsed().as_millis();

    let finished_job = wait_for_job_end(&app, &job_path, DEADLINE).await;
    let job_state = finished_job["state"].as_str().unwrap_or("none");
    let job_error = finished_job["error"].as_str().unwrap_or("none");

    // Wait until the finished import worker has dropped its cloned state so only `held_store`
    // keeps the removed on-disk engine alive.
    let release_deadline = Instant::now() + DEADLINE;
    while Arc::strong_count(&held_store) > 1 {
        assert!(
            Instant::now() < release_deadline,
            "finished import worker did not release its handle to the removed store \
             (strong_count={})",
            Arc::strong_count(&held_store),
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    // While the removed store is still open, re-creating the same id is refused: 409 Conflict
    // when reclaim stayed Pending (Windows open handles), or 500 Internal Server Error when
    // StoreLock::acquire refuses reopening the locked path in the same process (Linux).
    let recreated_while_held = send(
        &app,
        None,
        Method::PUT,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    let get_while_held = send(
        &app,
        None,
        Method::GET,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;

    drop(held_store);

    let recreated = send(
        &app,
        None,
        Method::PUT,
        &repo_uri,
        Some("application/json"),
        None,
        "",
    )
    .await;
    let recreated_any = send(
        &app,
        None,
        Method::POST,
        &query_uri,
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_ANY,
    )
    .await;
    let recreated_size = send(
        &app,
        None,
        Method::GET,
        &format!("/repositories/{repo_id}/size?infer=true"),
        Some("text/plain"),
        None,
        "",
    )
    .await;

    println!(
        "RETIRED_REBUILD route=import_removed_on_disk delete_ms={} \
         rebuild_held_ms={rebuild_held_ms} held_until_release={held_until_release} \
         load_rev={load_rev} after_delete={}/{} job_state={job_state:?} \
         recreate_while_held={} get_while_held={} recreated={} recreated_has_any={} \
         recreated_size={:?}",
        delete_elapsed.as_millis(),
        get_after_delete.status.as_u16(),
        query_after_delete.status.as_u16(),
        recreated_while_held.status.as_u16(),
        get_while_held.status.as_u16(),
        recreated.status.as_u16(),
        ask_boolean(&recreated_any),
        recreated_size.body.trim(),
    );

    assert!(
        held_until_release,
        "held import rebuild resumed before release"
    );
    assert!(
        delete_elapsed < DELETE_BOUND,
        "on-disk repository removal must not wait for an in-flight import rebuild \
         (delete took {delete_elapsed:?}, bound={DELETE_BOUND:?}, rebuild held {rebuild_held_ms} ms)"
    );
    assert_eq!(
        get_after_delete.status,
        StatusCode::NOT_FOUND,
        "GET {repo_uri} must answer 404 right after DELETE: {}",
        get_after_delete.body
    );
    assert_eq!(
        query_after_delete.status,
        StatusCode::NOT_FOUND,
        "POST {query_uri} must answer 404 right after DELETE: {}",
        query_after_delete.body
    );
    assert!(
        job_state == "failed" && job_error.contains(&format!("no repository '{repo_id}'")),
        "an import whose on-disk repository was removed while rebuilding must end failed with \
         not-found (state={job_state:?}, error={job_error:?})"
    );
    assert!(
        recreated_while_held.status == StatusCode::CONFLICT
            || recreated_while_held.status == StatusCode::INTERNAL_SERVER_ERROR,
        "re-creating an on-disk repository while the removed store is still alive must be \
         refused with 409 or 500, got {} ({})",
        recreated_while_held.status,
        recreated_while_held.body
    );
    assert!(
        recreated_while_held.body.contains("locked")
            || recreated_while_held.body.contains("still being removed"),
        "refusal while old on-disk store is held must explain the lock or pending removal: \
         {} ({})",
        recreated_while_held.status,
        recreated_while_held.body
    );
    assert_eq!(
        get_while_held.status,
        StatusCode::NOT_FOUND,
        "removed repository must stay 404 after a refused re-create: {}",
        get_while_held.body
    );
    assert_eq!(
        recreated.status,
        StatusCode::CREATED,
        "re-creating {repo_uri} after dropping the old store must succeed with 201: {} ({})",
        recreated.status,
        recreated.body
    );
    assert_eq!(
        recreated_any.status,
        StatusCode::OK,
        "SPARQL query on re-created on-disk repository must answer 200: {}",
        recreated_any.body
    );
    assert_eq!(
        ask_boolean(&recreated_any),
        "false",
        "re-created on-disk repository must start without the removed repository's data"
    );
    assert_eq!(
        recreated_size.status,
        StatusCode::OK,
        "size on re-created on-disk repository must answer 200: {}",
        recreated_size.body
    );
    assert_eq!(
        recreated_size.body.trim(),
        "0",
        "re-created on-disk repository must have 0 statements (asserted + inferred)"
    );
}
