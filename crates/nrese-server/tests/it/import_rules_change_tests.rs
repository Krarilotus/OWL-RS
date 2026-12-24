//! Changing a repository's rules over HTTP while an import job is loading must
//! leave the new rules in effect once both finish: an unrestricted SPARQL query
//! must not return statements inferred only under the retired rules, and its
//! `nrese-completeness` header must not claim a regime other than the new
//! rules' regime.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use serde_json::{Value, json};
use tower::util::ServiceExt;

use crate::support::{body_text, test_state_with_store_config};

const VERSION: &str = "line";
const CASE: &str = "import_http_rl_to_rdfs_custom";

const SCHEMA_FILE: &str = "01-schema.ttl";
const BULK_FILE: &str = "02-bulk.ttl";
// Sized for >= ~2 s of bulk load on an 8-core debug test host while keeping the
// temp file small (~20.5 MiB, ~1.5 M unique IRIs) and producing zero filler
// derivations under either owl2-rl or rdfs + p1.n3:
// - release 8-lane bulk load: 1.78 M triples in 0.320 s (bulk_load.rs), 10 M
//   entities in 2.255 s (~4.4-5.6 M triples/s);
// - release Turtle parallel parse: 357 MB/s on 16 threads vs 3,150 MB/s for
//   N-Triples, plus a sequential skim before splitting (step-3-io.md);
// - dev profile compiles the parser, engine and store crates at opt-level 0
//   with debug assertions (~8-15x slower than release), putting 750 k Turtle
//   triples at roughly 2.6-4.8 s for the load and ~0.5 s per rematerialisation.
const FILLER_TRIPLES: u64 = 750_000;

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const END_POLL_INTERVAL: Duration = Duration::from_millis(10);
const POLL_DEADLINE: Duration = Duration::from_secs(60);
const END_DEADLINE: Duration = Duration::from_secs(120);

const SCHEMA_TURTLE: &str = "\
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
const P1_REGIME: &str = "custom";

struct Answer {
    status: StatusCode,
    completeness: Option<String>,
    body: String,
}

async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    accept: Option<&str>,
    content_type: Option<&str>,
    body: &str,
) -> Answer {
    let mut builder = Request::builder().method(method).uri(uri);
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

fn write_import_files(dir: &Path) -> (u64, u64) {
    let schema_path = dir.join(SCHEMA_FILE);
    std::fs::write(&schema_path, SCHEMA_TURTLE).expect("write schema file");
    let schema_bytes = SCHEMA_TURTLE.len() as u64;

    let bulk_path = dir.join(BULK_FILE);
    let file = std::fs::File::create(&bulk_path).expect("create bulk file");
    let mut out = std::io::BufWriter::with_capacity(256 * 1024, file);
    out.write_all(b"@prefix rr: <urn:rr:> .\n")
        .expect("write prefix");
    for i in 0..FILLER_TRIPLES {
        writeln!(out, "rr:s{i} rr:f rr:o{i} .").expect("write filler triple");
    }
    out.flush().expect("flush bulk file");
    let bulk_bytes = std::fs::metadata(&bulk_path).expect("stat bulk file").len();
    (schema_bytes, bulk_bytes)
}

async fn get_job(app: &Router, path: &str) -> (StatusCode, Value) {
    let answer = send(app, Method::GET, path, Some("application/json"), None, "").await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "GET {path} failed: {} ({})",
        answer.status,
        answer.body
    );
    let job: Value = serde_json::from_str(&answer.body).expect("parse job view");
    (answer.status, job)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rules_change_during_import_load_serves_new_rules_after_both_end() {
    let import_dir = tempfile::tempdir().expect("import tempdir");
    let (schema_bytes, bulk_bytes) = write_import_files(import_dir.path());

    let policy = PolicyConfig {
        import_directory: Some(import_dir.path().to_path_buf()),
        ..PolicyConfig::default()
    };
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        policy,
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )
    .expect("server state");
    let app = crate::support::build_app(state);

    // Load the tiny schema file first so LoadProgress::parsed() reports > 0 as
    // soon as the import enters the bulk file while still holding the writer slot.
    let import_body = json!({
        "files": [SCHEMA_FILE, BULK_FILE],
        "invalid": "strict",
    })
    .to_string();
    let import_started_at = Instant::now();
    let started_answer = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import/files",
        Some("application/json"),
        Some("application/json"),
        &import_body,
    )
    .await;
    assert_eq!(
        started_answer.status,
        StatusCode::ACCEPTED,
        "POST import/files must start a job with 202: {} ({})",
        started_answer.status,
        started_answer.body
    );
    let started: Value = serde_json::from_str(&started_answer.body).expect("parse job started");
    let job_path = started["path"].as_str().expect("job path").to_owned();

    let send_progress = loop {
        let (_, job) = get_job(&app, &job_path).await;
        let state = job["state"].as_str().unwrap_or("none");
        let phase = job["phase"].as_str().unwrap_or("none");
        let parsed = job["parsed"].as_u64().unwrap_or(0);
        let left_loading = state != "running" || (phase != "loading" && phase != "none");
        if left_loading || (phase == "loading" && parsed > 0) {
            break job;
        }
        assert!(
            import_started_at.elapsed() < POLL_DEADLINE,
            "invalid test run: timed out waiting for import job to report parsed > 0 while loading \
             (state={state}, phase={phase}, parsed={parsed})"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    };

    let send_elapsed_ms = import_started_at.elapsed().as_millis();
    let send_state = send_progress["state"].as_str().unwrap_or("none");
    let send_phase = send_progress["phase"].as_str().unwrap_or("none");
    let send_parsed = send_progress["parsed"].as_u64().unwrap_or(0);
    let send_files_done = send_progress["files_done"].as_u64().unwrap_or(0);
    let send_files = send_progress["files"].as_u64().unwrap_or(0);
    let send_job_elapsed_ms = send_progress["elapsed_ms"].as_u64().unwrap_or(0);
    println!(
        "RETIRED_REBUILD route=switch_send version={VERSION} case={CASE} phase=before_switch \
         elapsed_ms={send_elapsed_ms} job_elapsed_ms={send_job_elapsed_ms} \
         state={send_state:?} job_phase={send_phase:?} parsed={send_parsed} \
         files_done={send_files_done} files={send_files} \
         schema_bytes={schema_bytes} bulk_bytes={bulk_bytes}"
    );
    assert!(
        send_state == "running" && send_phase == "loading" && send_parsed > 0,
        "invalid test run: import load did not stay in loading with parsed > 0 before sending \
         rules change (state={send_state}, phase={send_phase}, parsed={send_parsed}, \
         files_done={send_files_done}/{send_files})"
    );

    let patch_body = json!({
        "reasoning": "rdfs",
        "rules": {
            "name": "p1.n3",
            "format": "n3",
            "text": P1_RULES_N3,
        },
    })
    .to_string();
    let switch_app = app.clone();
    let switch_task = tokio::spawn(async move {
        let sent_at = Instant::now();
        let answer = send(
            &switch_app,
            Method::PATCH,
            "/api/v1/repositories/nrese",
            Some("application/json"),
            Some("application/json"),
            &patch_body,
        )
        .await;
        let done_at = Instant::now();
        (sent_at, done_at, answer)
    });

    tokio::task::yield_now().await;
    let mut polls_loading_after_send: u64 = 0;
    let mut last_loading_at: Option<Instant> = None;
    let mut first_not_loading_at: Option<Instant> = None;
    let (job_done_at, job_http_status, finished_job) = loop {
        let (status, job) = get_job(&app, &job_path).await;
        let state = job["state"].as_str().unwrap_or("none");
        let phase = job["phase"].as_str().unwrap_or("none");
        let now = Instant::now();
        if state == "running" && phase == "loading" {
            polls_loading_after_send += 1;
            last_loading_at = Some(now);
        } else if first_not_loading_at.is_none() {
            first_not_loading_at = Some(now);
        }
        if state != "running" || import_started_at.elapsed() >= END_DEADLINE {
            break (now, status, job);
        }
        tokio::time::sleep(END_POLL_INTERVAL).await;
    };

    let (switch_sent_at, switch_done_at, switched) = switch_task.await.expect("switch task joined");
    let switch_sent_ms = switch_sent_at
        .saturating_duration_since(import_started_at)
        .as_millis();
    let switch_done_ms = switch_done_at
        .saturating_duration_since(import_started_at)
        .as_millis();
    let job_done_ms = job_done_at
        .saturating_duration_since(import_started_at)
        .as_millis();
    let last_loading_ms = last_loading_at.map_or(0, |at| {
        at.saturating_duration_since(import_started_at).as_millis()
    });
    let first_not_loading_ms = first_not_loading_at.map_or(0, |at| {
        at.saturating_duration_since(import_started_at).as_millis()
    });
    let still_loading_when_sent = last_loading_at.is_some_and(|at| at > switch_sent_at);

    let job_state = finished_job["state"].as_str().unwrap_or("none");
    let job_error = finished_job["error"].as_str().unwrap_or("none");
    let report = finished_job.get("report");
    let import_ruleset = report
        .and_then(|json| json["reasoning"]["ruleset"].as_str())
        .unwrap_or("none");
    let import_rev = report
        .and_then(|json| json["revision"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    let import_inferred = report
        .and_then(|json| json["reasoning"]["inferred"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    let import_load_ms = report
        .and_then(|json| json["elapsed_ms"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    let import_parsed = report
        .and_then(|json| json["parsed"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    let import_inserted = report
        .and_then(|json| json["inserted"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());

    println!(
        "RETIRED_REBUILD route=switch_end version={VERSION} case={CASE} phase=after_both \
         switch_status={} switch_sent_ms={switch_sent_ms} switch_done_ms={switch_done_ms} \
         last_loading_ms={last_loading_ms} first_not_loading_ms={first_not_loading_ms} \
         job_done_ms={job_done_ms} polls_loading_after_send={polls_loading_after_send} \
         still_loading_when_sent={still_loading_when_sent} job_state={job_state:?} \
         job_error={job_error:?}",
        switched.status.as_u16(),
    );
    println!(
        "RETIRED_REBUILD route=import version={VERSION} case={CASE} phase=import_answer \
         status={} switch_status={} ruleset={import_ruleset:?} revision={import_rev} \
         inferred={import_inferred} load_ms={import_load_ms} job_state={job_state:?} \
         parsed={import_parsed} inserted={import_inserted}",
        job_http_status.as_u16(),
        switched.status.as_u16(),
    );

    let q_p0 = send(
        &app,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_P0,
    )
    .await;
    let q_p1 = send(
        &app,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-results+json"),
        Some("application/sparql-query"),
        ASK_P1,
    )
    .await;
    println!(
        "RETIRED_REBUILD route=sparql_query version={VERSION} case={CASE} phase=after_import \
         status={}/{} completeness={:?} completeness_p1={:?} has_p0={} has_p1={}",
        q_p0.status.as_u16(),
        q_p1.status.as_u16(),
        header_or_none(q_p0.completeness.as_deref()),
        header_or_none(q_p1.completeness.as_deref()),
        ask_boolean(&q_p0),
        ask_boolean(&q_p1),
    );

    let readyz = send(&app, Method::GET, "/readyz", None, None, "").await;
    let readyz_status = serde_json::from_str::<Value>(&readyz.body)
        .ok()
        .and_then(|json| json["status"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "none".to_owned());
    let info = send(&app, Method::GET, "/dataset/info", None, None, "").await;
    let info_json = serde_json::from_str::<Value>(&info.body).ok();
    let info_status = info_json
        .as_ref()
        .and_then(|json| json["status"].as_str())
        .unwrap_or("none");
    let info_consistency = info_json
        .as_ref()
        .and_then(|json| json["consistency"].as_str())
        .unwrap_or("none");
    let info_mode = info_json
        .as_ref()
        .and_then(|json| json["reasoning_mode"].as_str())
        .unwrap_or("none");
    let info_quads = info_json
        .as_ref()
        .and_then(|json| json["quad_count"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    let info_rev = info_json
        .as_ref()
        .and_then(|json| json["revision"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    println!(
        "RETIRED_REBUILD route=status_health version={VERSION} case={CASE} phase=after_import \
         readyz_http={} readyz={readyz_status:?} info_http={} info_status={info_status:?} \
         consistency={info_consistency:?} reasoning_mode={info_mode:?} \
         quad_count={info_quads} revision={info_rev}",
        readyz.status.as_u16(),
        info.status.as_u16(),
    );

    let repo = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese",
        None,
        None,
        "",
    )
    .await;
    let repo_reasoning = serde_json::from_str::<Value>(&repo.body)
        .ok()
        .and_then(|json| json["reasoning"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "none".to_owned());
    let diag = send(
        &app,
        Method::GET,
        "/api/v1/repositories/nrese/reasoning",
        None,
        None,
        "",
    )
    .await;
    let diag_json = serde_json::from_str::<Value>(&diag.body).ok();
    let diag_mode = diag_json
        .as_ref()
        .and_then(|json| json["mode"].as_str())
        .unwrap_or("none");
    let last_mat_ruleset = diag_json
        .as_ref()
        .and_then(|json| json["last_materialisation"]["ruleset"].as_str())
        .unwrap_or("none");
    let last_mat_inferred = diag_json
        .as_ref()
        .and_then(|json| json["last_materialisation"]["inferred"].as_u64())
        .map_or_else(|| "none".to_owned(), |value| value.to_string());
    println!(
        "RETIRED_REBUILD route=status_reasoning version={VERSION} case={CASE} phase=after_import \
         repo_http={} repo_reasoning={repo_reasoning:?} diag_http={} diag_mode={diag_mode:?} \
         last_mat_ruleset={last_mat_ruleset:?} last_mat_inferred={last_mat_inferred}",
        repo.status.as_u16(),
        diag.status.as_u16(),
    );

    assert_ne!(
        job_state, "running",
        "invalid test run: import job did not finish before deadline"
    );
    assert!(
        still_loading_when_sent,
        "invalid test run: import load ended before the rules change was sent \
         (switch_sent_ms={switch_sent_ms}, last_loading_ms={last_loading_ms}, \
         first_not_loading_ms={first_not_loading_ms}, load_ms={import_load_ms})"
    );
    assert!(
        switched.status == StatusCode::OK || switched.status == StatusCode::NO_CONTENT,
        "invalid test run: PATCH repository settings must answer 200 or 204, got {} ({})",
        switched.status,
        switched.body
    );
    assert_eq!(
        q_p0.status,
        StatusCode::OK,
        "unrestricted SPARQL query for P0-only statement must answer 200: {}",
        q_p0.body
    );
    assert_eq!(
        q_p1.status,
        StatusCode::OK,
        "unrestricted SPARQL query for P1-only statement must answer 200: {}",
        q_p1.body
    );

    assert_eq!(
        ask_boolean(&q_p0),
        "false",
        "after a rules change during an import load, an unrestricted SPARQL query must not \
         return a statement inferred only under the retired rules (completeness={:?})",
        header_or_none(q_p0.completeness.as_deref()),
    );
    if let Some(regime) = completeness_regime(q_p0.completeness.as_deref()) {
        assert_eq!(
            regime,
            P1_REGIME,
            "after a rules change during an import load, nrese-completeness must not claim a \
             regime other than the new rules' regime (header={:?})",
            header_or_none(q_p0.completeness.as_deref()),
        );
    }
    if let Some(regime) = completeness_regime(q_p1.completeness.as_deref()) {
        assert_eq!(
            regime,
            P1_REGIME,
            "after a rules change during an import load, nrese-completeness must not claim a \
             regime other than the new rules' regime (header={:?})",
            header_or_none(q_p1.completeness.as_deref()),
        );
    }
}
