//! An import job that panics still ends, and its words claim only what its worker knew: a
//! panic after the load returned names the published revision (or that it published none),
//! one inside the load says the effect is unknown (`nrese_store::LoadPanic`).

use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use nrese_engine::fault_points::BulkInstallFailure;
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::{GateSeverity, LoadPanic, ShaclGate, StoreConfig};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::engine_api_tests::send;
use crate::support::test_state_with_store_config;

const IMPORT: &str = "/api/v1/repositories/nrese/import";
const STATEMENT: &str = "<urn:t:job> <urn:t:p> 1 .";
const ASK: &str = "ASK { <urn:t:job> <urn:t:p> 1 }";

/// An upload of [`STATEMENT`] as a job, its load panicking at `at`, into a store that holds
/// the statement already when `again`: the app, the revision the store serves once the load
/// ran (one past the one before, unless the statement was there), and the job once it ended,
/// or after 10 s.
async fn import_panicking_at(at: LoadPanic, again: bool) -> (Router, u64, Value) {
    let state = test_state_with_store_config(
        StoreConfig::in_memory(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let store = state.store();
    let app = crate::support::build_app(state);
    if again {
        let (status, body) = send(&app, Method::POST, IMPORT, Some("text/turtle"), STATEMENT).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let revision = store.current_revision() + u64::from(!again);
    store.panic_next_bulk_load(at);
    let uri = format!("{IMPORT}?async=true");
    let (status, body) = send(&app, Method::POST, &uri, Some("text/turtle"), STATEMENT).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let started: Value = serde_json::from_str(&body).unwrap();
    let job = wait_for_job(&app, &started).await;
    (app, revision, job)
}

async fn wait_for_job(app: &Router, started: &Value) -> Value {
    let path = started["path"].as_str().expect("job path");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = send(app, Method::GET, path, None, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let job: Value = serde_json::from_str(&body).unwrap();
        if job["state"] != "running" || Instant::now() >= deadline {
            return job;
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// C3–C4: a durable load followed by an engine error reports its own publication
/// and advises against retrying, in both synchronous and asynchronous imports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shacl_receipt_import_keeps_the_load_after_an_engine_install_error() {
    for asynchronous in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::on_disk(dir.path());
        config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
        let state = test_state_with_store_config(
            config,
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Disabled),
        )
        .unwrap();
        let store = state.store();
        let revision = store.current_revision() + 1;
        let app = crate::support::build_app(state);
        let _fault = BulkInstallFailure::arm(dir.path());
        let uri = format!("{IMPORT}?async={asynchronous}");
        let (status, body) = send(&app, Method::POST, &uri, Some("text/turtle"), STATEMENT).await;
        let response: Value = serde_json::from_str(&body).unwrap();
        let (answer, detail) = if asynchronous {
            assert_eq!(status, StatusCode::ACCEPTED, "{response}");
            let job = wait_for_job(&app, &response).await;
            assert_eq!(job["state"], "failed", "{job}");
            (job["report"].clone(), job["error"].clone())
        } else {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{response}");
            let detail = response["detail"].clone();
            (response, detail)
        };
        assert_eq!(
            answer["load_effect"],
            json!({"kind": "published", "revision": revision,
                "receipt": {"kind": "marked", "cause": "import"}}),
            "{answer}, {detail}"
        );
        assert!(answer.get("settle_effect").is_none(), "{answer}");
        assert!(detail.as_str().unwrap().contains("Don't send it again"));
        assert_eq!(store.current_revision(), revision);
    }
}

/// A failed settle leaves its rebuild receipt in the basis. The import's answer
/// still identifies the load it installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shacl_receipt_import_keeps_its_load_after_a_marker_error() {
    for asynchronous in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::on_disk(dir.path());
        config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
        let state = test_state_with_store_config(
            config,
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .unwrap();
        let store = state.store();
        let load_revision = store.current_revision() + 1;
        let app = crate::support::build_app(state);
        std::fs::create_dir(dir.path().join("reasoning.state.tmp")).unwrap();
        let uri = format!("{IMPORT}?async={asynchronous}");
        let (status, body) = send(
            &app, Method::POST, &uri, Some("text/turtle"),
            "<urn:a> a <urn:C> . <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> .",
        ).await;
        let answer: Value = serde_json::from_str(&body).unwrap();
        let report = if asynchronous {
            assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
            let job = wait_for_job(&app, &answer).await;
            assert_eq!(job["state"], "failed", "{job}");
            job["report"].clone()
        } else {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
            answer
        };
        assert_eq!(
            report["load_effect"],
            json!({"kind": "published", "revision": load_revision,
                "receipt": {"kind": "marked", "cause": "import"}}),
            "{report}"
        );
        assert!(report.get("settle_effect").is_none(), "{report}");
        assert_eq!(
            store.published_receipt().kind(),
            nrese_store::ReceiptKind::Marked(nrese_store::ShaclCause::Rebuild)
        );
    }
}

/// C3–C4: an explicit rebuild error still identifies the unchecked publication
/// if the engine returned the error after installing it, including at the same revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shacl_receipt_rebuild_answer_keeps_the_install_on_engine_error() {
    for change in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::on_disk(dir.path());
        config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
        let state = test_state_with_store_config(
            config,
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .unwrap();
        let store = state.store();
        if change {
            let input = dir.path().join("input.nt");
            std::fs::write(&input, "<urn:a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:C> .\n<urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> .\n").unwrap();
            store
                .bulk_load(&nrese_store::BulkLoadRequest {
                    files: vec![input],
                    replace: false,
                    graph: nrese_store::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .unwrap();
        }
        let revision = store.current_revision() + u64::from(change);
        let app = crate::support::build_app(state);
        let _fault = BulkInstallFailure::arm(dir.path());
        let (status, body) = send(
            &app,
            Method::POST,
            "/api/v1/repositories/nrese/reasoning/rematerialise",
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let problem: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            problem["write_effect"],
            json!({"kind": "published", "revision": revision,
                "receipt": {"kind": "marked", "cause": "rebuild"}}),
            "{problem}"
        );
        assert_eq!(store.current_revision(), revision);
    }
}

/// A rolled-back settings change has no receipt in its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shacl_receipt_rolled_back_settings_have_no_receipt_in_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = StoreConfig::on_disk(dir.path());
    config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
    let state = test_state_with_store_config(
        config,
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Disabled),
    )
    .unwrap();
    let store = state.store();
    let app = crate::support::build_app(state);
    let (status, body) = send(
        &app,
        Method::POST,
        IMPORT,
        Some("text/turtle"),
        "<urn:a> a <urn:C> . <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> .",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let revision = store.current_revision();
    std::fs::create_dir(dir.path().join("reasoning.state.tmp")).unwrap();
    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/v1/repositories/nrese",
        Some("application/json"),
        r#"{"reasoning":"rdfs"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let problem: Value = serde_json::from_str(&body).unwrap();
    for field in ["write_effect", "settle_effect", "rollback_effects"] {
        assert!(problem.get(field).is_none(), "{problem}");
    }
    assert_eq!(store.current_revision(), revision + 2);
}

/// A stale-closure preflight can publish while the candidate is refused. The
/// candidate's answer gives its conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shacl_receipt_refused_candidate_only_reports_the_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = StoreConfig::in_memory();
    config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
    let state = test_state_with_store_config(
        config,
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Rdfs),
    )
    .unwrap();
    let store = state.store();
    let input = dir.path().join("seed.trig");
    let shapes = nrese_store::DEFAULT_SHAPES_GRAPH;
    std::fs::write(
        &input,
        format!(
            "@prefix sh: <http://www.w3.org/ns/shacl#> .
         <{shapes}> {{ <urn:S> a sh:PropertyShape ; sh:targetNode <urn:a> ; sh:path \"bad\" . }}"
        ),
    )
    .unwrap();
    let load = store
        .bulk_load(&nrese_store::BulkLoadRequest {
            files: vec![input],
            replace: false,
            graph: nrese_store::GraphTarget::DefaultGraph,
            invalid: None,
        })
        .unwrap();
    let app = crate::support::build_app(state);
    let (status, body) = send(
        &app,
        Method::POST,
        "/dataset/update",
        Some("application/sparql-update"),
        "INSERT DATA { <urn:requested> <urn:p> 1 }",
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let problem: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        problem["type"], "https://nrese.dev/problems/shacl-shapes-unusable",
        "{problem}"
    );
    assert!(problem.get("preflight_effect").is_none(), "{problem}");
    assert_eq!(store.current_revision(), load.revision);
}

// Spec: docs/ops/http-api.md says an import job ends `done`, `failed` or `cancelled`, its
// error with retry advice. A panic after its load returned -> `failed`, naming the revision
// the load published (also in the report) and saying not to send it again; the statement
// is visible.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_after_the_load_returned_ends_the_job_at_its_published_revision() {
    let (app, revision, job) = import_panicking_at(LoadPanic::AfterReturn, false).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(
        job["error"],
        format!(
            "the load was published at revision {revision}, then the import stopped (an internal error); reasoning may not be up to date. Don't send it again."
        ),
        "{job}"
    );
    assert_eq!(job["report"]["revision"], revision, "{job}");
    let query = "/dataset/query?infer=false";
    let (status, body) = send(
        &app,
        Method::POST,
        query,
        Some("application/sparql-query"),
        ASK,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        answer["boolean"], true,
        "the published statement is visible"
    );
}

/// The job keeps the load's effect alongside the settling effect even if it fails
/// after the load has installed and before settling starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shacl_receipt_job_failure_preserves_both_effects() {
    for at in [LoadPanic::BeforeReturn, LoadPanic::AfterReturn] {
        let (_, revision, job) = import_panicking_at(at, false).await;
        assert_eq!(job["state"], "failed", "{job}");
        assert_eq!(job["report"]["load_effect"]["kind"], "published", "{job}");
        assert_eq!(job["report"]["load_effect"]["revision"], revision, "{job}");
        assert_eq!(
            job["report"]["load_effect"]["receipt"]["kind"], "off",
            "{job}"
        );
        assert!(job["report"].get("settle_effect").is_none(), "{job}");
    }
}

// Spec: as above; a panic after a load returned that changed nothing (its statement was
// there already, so it published no revision) -> `failed`, saying it published no new
// revision and needn't be sent again, with the store's unchanged revision in the report;
// never that it was published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_after_a_load_that_changed_nothing_ends_the_job_as_unchanged() {
    let (_, revision, job) = import_panicking_at(LoadPanic::AfterReturn, true).await;
    assert_eq!(job["state"], "failed", "{job}");
    let error = job["error"].as_str().unwrap_or_default();
    assert!(!error.contains("was published"), "{job}");
    assert_eq!(
        error,
        "the load published no new revision (nothing in it changed the data), then the import stopped (an internal error). There's no need to send it again; any statements it couldn't read are in the quarantine list.",
        "{job}"
    );
    assert_eq!(job["report"]["revision"], revision, "{job}");
}

// Spec: as above; a panic inside the load, before it returned -> `failed`, saying whether
// any of it took effect is unknown (the worker never learned), with no revision reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_inside_the_load_ends_the_job_with_its_effect_unknown() {
    let (_, _, job) = import_panicking_at(LoadPanic::BeforeRead, false).await;
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(
        job["error"],
        "the import stopped (an internal error) before it finished; whether any of it took effect is unknown. Check the data and the quarantine list before you send it again.",
        "{job}"
    );
    assert!(job.get("report").is_none(), "{job}");
}

/// Spec (docs/ops/backups.md): a repair that was published is told whatever fails after it, the
/// quarantine's record or the reasoning, by the answer or by the job's report; the store holds
/// the plain string.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_repair_is_told_when_a_later_step_fails() {
    let datatype = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";
    let repaired = format!("<urn:s> <urn:p> \"x\"^^<{datatype}> .\n");
    for (quarantine, asynchronous) in [(true, false), (true, true), (false, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .unwrap();
        let store = state.store();
        let app = crate::support::build_app(state);
        let document = if quarantine {
            store.quarantine().fail_next_commit();
            format!("{repaired}this is not a statement\n")
        } else {
            std::fs::create_dir(dir.path().join("reasoning.state.tmp")).unwrap();
            repaired.clone()
        };
        let uri = format!("{IMPORT}?replace=true&async={asynchronous}");
        let media = Some("application/n-triples");
        let (status, body) = send(&app, Method::POST, &uri, media, &document).await;
        let answer: Value = serde_json::from_str(&body).unwrap();
        if asynchronous {
            let job = wait_for_job(&app, &answer).await;
            let state = if quarantine { "done" } else { "failed" };
            assert_eq!(job["state"], state, "{job}");
            assert_eq!(job["report"]["repaired"], json!({"count": 1}), "{job}");
        } else {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
            let told = "Language strings without a language tag read as plain strings: 1.";
            assert!(
                answer["detail"].as_str().unwrap().contains(told),
                "{answer}"
            );
        }
        let scope = nrese_store::ReadScope::All;
        let export = store.export_dataset(&scope, nrese_store::DatasetBackupFormat::NQuads);
        let held = String::from_utf8(export.unwrap().payload).unwrap();
        assert!(held.contains("<urn:s> <urn:p> \"x\" ."), "{held}");
    }
}
