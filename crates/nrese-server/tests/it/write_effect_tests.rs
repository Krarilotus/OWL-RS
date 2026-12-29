//! What a client is told of a write whose steps don't all succeed: an import that fails after
//! its load, and a refusal in the first write after a load.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_engine::fault_points::fail_dir_sync_of;
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_server::state::AppState;
use nrese_store::{
    BulkLoadRequest, GateSeverity, GraphTarget, InvalidStatements, ShaclGate, StoreConfig,
    UndecidedPolicy,
};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};
use tower::util::ServiceExt;

use crate::access_api_tests::{ADMIN, get, policy, put};
use crate::access_control_tests::{policy_of, token};
use crate::engine_api_tests::send;
use crate::support::{body_text, test_state_with_store_config};

const IMPORT: &str = "/api/v1/repositories/nrese/import";

const BASELINE: &str = concat!(
    "<http://example.org/Dog> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.org/Animal> .\n",
    "<http://example.org/fido> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Dog> .\n",
);

const MIXED_ADDITION: &str = concat!(
    "<http://example.org/rex> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Dog> .\n",
    "not a statement\n",
);

async fn animals(app: &Router) -> BTreeSet<String> {
    let (status, body) = send(
        app,
        Method::POST,
        "/api/v1/repositories/nrese/query",
        Some("application/sparql-query"),
        "SELECT ?x WHERE { ?x a <http://example.org/Animal> }",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    answer["results"]["bindings"]
        .as_array()
        .expect("bindings")
        .iter()
        .filter_map(|row| row["x"]["value"].as_str().map(str::to_owned))
        .collect()
}

async fn ended_job(app: &Router, started: &str) -> Value {
    let started: Value = serde_json::from_str(started).unwrap();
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

/// An import's load is installed, then a later step of it fails: the inferences are still
/// recomputed before the answer, so a query misses nothing, and the answer still names the
/// load and says not to send it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_failing_after_its_install_still_recomputes_the_inferences() {
    for asynchronous in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
        )
        .unwrap();
        let store = state.store();
        let app = crate::support::build_app(state);
        let ntriples = Some("application/n-triples");
        let (status, body) = send(&app, Method::POST, IMPORT, ntriples, BASELINE).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let fault = nrese_engine::fault_points::BulkInstallFailure::arm(dir.path());
        let load_revision = store.current_revision() + 1;
        let uri = format!("{IMPORT}?async={asynchronous}");
        let (status, body) = send(&app, Method::POST, &uri, ntriples, MIXED_ADDITION).await;
        let (load_effect, told) = if asynchronous {
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let job = ended_job(&app, &body).await;
            (job["report"]["load_effect"].clone(), job["error"].clone())
        } else {
            let problem: Value = serde_json::from_str(&body).unwrap();
            (problem["load_effect"].clone(), problem["detail"].clone())
        };
        // Held until the job has ended: an armed fault that its load never reached would go
        // to a later one.
        drop(fault);

        let expected = ["fido", "rex"].map(|name| format!("http://example.org/{name}"));
        assert_eq!(
            animals(&app).await,
            BTreeSet::from(expected),
            "async={asynchronous}: right after the import"
        );
        assert_eq!(load_effect["revision"], load_revision, "{load_effect}");
        assert!(
            told.as_str()
                .unwrap_or_default()
                .contains("Don't send it again"),
            "async={asynchronous}: {told}"
        );
    }
}

const POLICY: &str = r#"
default = "deny"

[[role]]
name = "analyst"
read = ["http://example.org/g/*"]
write = ["http://example.org/g/analyst"]
default_graph = "read"
"#;

const SHAPES: &str = concat!(
    "@prefix ex: <http://example.org/> .\n",
    "@prefix sh: <http://www.w3.org/ns/shacl#> .\n",
    "ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;\n",
    "  sh:property [ sh:path ex:name ; sh:minCount 1 ; sh:message \"a person needs a name\" ] .\n",
);

/// The status and problem of a request by `role`, without the request's own id.
async fn answered(
    app: &Router,
    role: &str,
    (method, uri, content_type): (Method, &str, &str),
    body: &str,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {}", token(&[role])))
        .header("content-type", content_type)
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let text = body_text(response).await.unwrap();
    let mut problem = serde_json::from_str(&text).unwrap_or(Value::String(text));
    if let Some(problem) = problem.as_object_mut() {
        problem.remove("request_id");
    }
    (status, problem)
}

/// The first write after a load recomputes the inferences before it is judged. Refused then,
/// it is answered as the same write is with no recomputation before it: the request's own
/// fault, with the same words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_in_the_first_write_after_a_load_is_just_that_refusal() {
    let nameless = "INSERT DATA { <http://example.org/a> a <http://example.org/Person> }";
    let elsewhere = "INSERT DATA { GRAPH <http://example.org/g/other> { <http://example.org/a> <http://example.org/p> 1 } }";
    for (case, role, update, expected) in [
        (
            "a syntax error",
            "nrese.admin",
            "THIS IS NOT SPARQL",
            StatusCode::BAD_REQUEST,
        ),
        (
            "a SHACL refusal",
            "nrese.admin",
            nameless,
            StatusCode::BAD_REQUEST,
        ),
        (
            "a missing right",
            "analyst",
            elsewhere,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::on_disk(dir.path().join("store"));
        config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
        config.gates_undecided = UndecidedPolicy::Mark;
        let state = test_state_with_store_config(
            config,
            policy_of(POLICY).unwrap(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .unwrap();
        let store = state.store();
        let app = crate::support::build_app(state);
        let shapes = (
            Method::PUT,
            "/api/v1/repositories/nrese/shapes",
            "text/turtle",
        );
        let (status, body) = answered(&app, "nrese.admin", shapes, SHAPES).await;
        assert!(status.is_success(), "{status}: {body}");
        let seed = dir.path().join("seed.nt");
        std::fs::write(&seed, BASELINE).unwrap();
        store
            .bulk_load(&BulkLoadRequest {
                files: vec![seed],
                replace: false,
                graph: GraphTarget::DefaultGraph,
                invalid: Some(InvalidStatements::Strict),
            })
            .unwrap();

        let loaded = store.current_revision();
        let route = || (Method::POST, "/dataset/update", "application/sparql-update");
        let first = answered(&app, role, route(), update).await;
        let rebuilt = store.current_revision();
        assert!(rebuilt > loaded, "{case}: the first write recomputes");
        let second = answered(&app, role, route(), update).await;
        assert_eq!(store.current_revision(), rebuilt, "{case}: only the first");
        assert_eq!(first.0, expected, "{case}: {}", first.1);
        assert_eq!(first, second, "{case}");
    }
}

const UNKNOWN: &str = "whether it was applied is unknown: read the data before sending it again";

/// Runs `test` where every write runs on one thread, so that [`fail_syncs_of`] reaches it.
fn on_one_writing_thread(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(test);
}

/// The syncs of the directory `dir` fail from now on, on the writing thread and on this one,
/// where a route that hands its write to no other thread runs; `None` ends it.
async fn fail_syncs_of(dir: Option<PathBuf>) {
    let arm = move || fail_dir_sync_of(dir.as_deref().map(|dir| (dir, ErrorKind::Other)));
    arm();
    tokio::task::spawn_blocking(arm).await.unwrap();
}

/// A change of a workspace or of a saved query that is cut off in the system store's log: the
/// client is told that its outcome is unknown, the server goes on with what it served, the
/// next change is refused, and a restart finds the change.
#[test]
fn a_change_of_access_cut_off_in_the_log_is_told_as_unknown() {
    on_one_writing_thread(async {
        let workspace = "/api/v1/access/workspaces/alpha";
        let query = "/api/v1/saved-queries/alpha/mine";
        for uri in [workspace, query] {
            let titled =
                |title: &str| json!({ "title": title, "query": "ASK {}", "reason": "a test" });
            let body = |title: &str| {
                let mut body = titled(title);
                let unread = if uri == workspace { "query" } else { "reason" };
                body.as_object_mut().unwrap().remove(unread);
                body
            };
            let dir = tempfile::tempdir().unwrap();
            let open = || {
                let config = StoreConfig::on_disk(dir.path());
                let reasoner = ReasonerConfig::for_mode(ReasoningMode::Disabled);
                let state = test_state_with_store_config(config, policy(), reasoner).unwrap();
                crate::support::build_app(state)
            };
            {
                let app = open();
                let made = json!({ "title": "Before", "reason": "a test" });
                let (status, told) = put(&app, ADMIN, workspace, made).await;
                assert_eq!(status, StatusCode::OK, "{told}");
                let (status, told) = put(&app, ADMIN, uri, body("Before")).await;
                assert_eq!(status, StatusCode::OK, "{told}");
            }
            {
                let app = open();
                // The names an open leaves pending are synced by its first commit, after the
                // record.
                fail_syncs_of(Some(dir.path().join("system").join("wal"))).await;
                let (status, told) = put(&app, ADMIN, uri, body("After")).await;
                fail_syncs_of(None).await;
                let (_, served) = get(&app, ADMIN, uri).await;
                assert_eq!(served["title"], "Before", "{uri}: {served}");
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{told}");
                assert_eq!(told["detail"], UNKNOWN, "{uri}");
                let (status, told) = put(&app, ADMIN, uri, body("Later")).await;
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{told}");
                assert_ne!(told["detail"], UNKNOWN, "{uri}: nothing of it was written");
            }
            let (_, recovered) = get(&open(), ADMIN, uri).await;
            assert_eq!(recovered["title"], "After", "{uri}: {recovered}");
        }
    });
}

/// An update the store refuses before it writes anything of it, its directory moved away: the
/// client is told why, not that its outcome is unknown. Sent again with the directory back, it
/// is applied.
#[cfg(unix)]
#[tokio::test]
async fn an_update_refused_before_its_record_is_told_why() {
    let dir = tempfile::tempdir().unwrap();
    let (store, away) = (dir.path().join("store"), dir.path().join("away"));
    let open = || {
        let reasoner = ReasonerConfig::for_mode(ReasoningMode::Disabled);
        let config = StoreConfig::on_disk(&store);
        test_state_with_store_config(config, PolicyConfig::default(), reasoner).unwrap()
    };
    // A store found in place, not made: its first commit resolves the names it was found under.
    drop(open());
    let state = open();
    let app = crate::support::build_app(state.clone());
    let insert = || {
        let update = "INSERT DATA { <urn:ex:s> <urn:ex:p> <urn:ex:o> }";
        let sparql = Some("application/sparql-update");
        send(&app, Method::POST, "/dataset/update", sparql, update)
    };
    let before = state.store().current_revision();
    std::fs::rename(&store, &away).unwrap();
    let (status, told) = insert().await;
    std::fs::rename(&away, &store).unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{told}");
    let problem: Value = serde_json::from_str(&told).unwrap();
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.starts_with("update failed: "), "{told}");
    assert_eq!(state.store().current_revision(), before);
    let (status, told) = insert().await;
    assert!(status.is_success(), "{status}: {told}");
    assert_eq!(state.store().current_revision(), before + 1);
}

/// Settings or namespaces whose file is in place but may not last, and an import or a rebuild
/// whose checkpoint may not, the rebuild asked for or run before an update: each is told as
/// unknown, in the same words, not as a failure that changed nothing nor with the engine's own
/// text.
#[test]
fn an_unknown_outcome_is_told_in_the_same_words_on_every_route() {
    on_one_writing_thread(async {
        let settings = "/api/v1/repositories/nrese";
        let rebuild = "/api/v1/repositories/nrese/reasoning/rematerialise";
        let namespace = "/api/v1/repositories/nrese/namespaces/ex";
        let rdf4j = "/repositories/nrese/namespaces/ex";
        let insert = "INSERT DATA { <http://example.org/a> a <http://example.org/Dog> }";
        let added = "<http://example.org/a> <http://example.org/p> <http://example.org/b> .\n";
        let mut wrong = Vec::new();
        for (method, uri, content_type, body) in [
            (
                Method::PATCH,
                settings,
                "application/json",
                r#"{"title":"After"}"#,
            ),
            (Method::POST, rebuild, "application/json", ""),
            (Method::POST, IMPORT, "application/n-triples", added),
            (Method::PUT, namespace, "text/plain", "http://example.org/"),
            (Method::DELETE, namespace, "text/plain", ""),
            (Method::PUT, rdf4j, "text/plain", "http://example.org/"),
            (
                Method::POST,
                "/dataset/update",
                "application/sparql-update",
                insert,
            ),
        ] {
            let row = format!("{method} {uri}");
            let dir = tempfile::tempdir().unwrap();
            let state = test_state_with_store_config(
                StoreConfig::on_disk(dir.path().join("store")),
                PolicyConfig::default(),
                ReasonerConfig::for_mode(ReasoningMode::Rdfs),
            )
            .unwrap();
            // The load leaves the inferences to rebuild.
            let seed = dir.path().join("seed.nt");
            std::fs::write(&seed, BASELINE).unwrap();
            state
                .store()
                .bulk_load(&BulkLoadRequest {
                    files: vec![seed],
                    replace: false,
                    graph: GraphTarget::DefaultGraph,
                    invalid: Some(InvalidStatements::Strict),
                })
                .unwrap();
            let app = crate::support::build_app(state);
            fail_syncs_of(Some(dir.path().join("store"))).await;
            let (status, told) = send(&app, method, uri, Some(content_type), body).await;
            fail_syncs_of(None).await;
            let problem = serde_json::from_str(&told).unwrap_or(Value::Null);
            if status != StatusCode::INTERNAL_SERVER_ERROR || problem["detail"] != UNKNOWN {
                wrong.push(format!("{row}: {status}: {told}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    });
}

/// The server's state over a store in `dir` that holds [`BASELINE`], where no rebuild can
/// record its inferences from now on: their file's staging name is taken.
async fn unrecordable(dir: &std::path::Path, mode: ReasoningMode) -> (Router, AppState) {
    let state = test_state_with_store_config(
        StoreConfig::on_disk(dir),
        PolicyConfig::default(),
        ReasonerConfig::for_mode(mode),
    )
    .unwrap();
    let app = crate::support::build_app(state.clone());
    let ntriples = Some("application/n-triples");
    let (status, body) = send(&app, Method::POST, IMPORT, ntriples, BASELINE).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    std::fs::create_dir(dir.join("reasoning.state.tmp")).unwrap();
    (app, state)
}

/// A change of the reasoning that is installed and then fails is told after the way back: the
/// previous reasoning in place again, it gives the cause and claims no publication; where the
/// way back fails too, it names both, and what is published stays in the answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rules_change_is_told_after_its_way_back() {
    for (from, to, undone) in [
        (ReasoningMode::Disabled, "rdfs", true),
        (ReasoningMode::Rdfs, "owl2-rl", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (app, state) = unrecordable(dir.path(), from).await;
        let (status, body) = send(
            &app,
            Method::PATCH,
            "/api/v1/repositories/nrese",
            Some("application/json"),
            &format!(r#"{{"reasoning":"{to}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{to}: {body}");
        let problem: Value = serde_json::from_str(&body).unwrap();
        let told = problem["detail"].as_str().unwrap();
        let causes = told.matches("couldn't be recorded").count();
        assert_eq!(state.store().unavailable().is_none(), undone, "{to}");
        if undone {
            assert!(
                told.contains("previous reasoning is in place again"),
                "{told}"
            );
            assert!(!told.contains("published"), "{told}");
            assert_eq!((causes, problem.get("write_effect")), (1, None), "{body}");
        } else {
            assert!(told.contains("couldn't be restored"), "{told}");
            assert_eq!(causes, 2, "{told}");
            assert_eq!(problem["write_effect"]["kind"], "published", "{body}");
        }
    }
}

/// An import that changed no data and whose rebuild fails claims no publication, whichever
/// route it came by. Its statements were there already: the rebuild's failure is all there is
/// to tell. It kept a quarantine: that is named, and that it needn't be sent again. It read a
/// language string without a tag as the plain one: its answer says so, a job in its report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_that_changed_nothing_claims_no_publication() {
    let mut wrong = Vec::new();
    let untagged = r##"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://example.org/">
<r:Description r:about="http://example.org/fido"><e:name r:datatype="http://www.w3.org/1999/02/22-rdf-syntax-ns#langString">Fido</e:name></r:Description>
</r:RDF>"##;
    for (data, quarantined) in [
        (BASELINE, false),
        ("not a statement\n", true),
        (untagged, false),
    ] {
        for asynchronous in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (app, state) = unrecordable(dir.path(), ReasoningMode::Rdfs).await;
            let uri = format!("{IMPORT}?async={asynchronous}");
            let media = Some(match data == untagged {
                true => "application/rdf+xml",
                false => "application/n-triples",
            });
            if data == untagged {
                // The plain string is there already, as the import is to find it.
                send(&app, Method::POST, IMPORT, media, data).await;
            }
            let (status, body) = send(&app, Method::POST, &uri, media, data).await;
            let repaired = u64::from(data == untagged);
            let (effect, told) = if asynchronous {
                let job = ended_job(&app, &body).await;
                assert_eq!(job["state"], "failed", "{job}");
                assert_eq!(job["report"]["repaired"]["count"], repaired, "{job}");
                (job["report"]["load_effect"].clone(), job["error"].clone())
            } else {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
                let problem: Value = serde_json::from_str(&body).unwrap();
                let told = body.contains("read as plain strings: 1.");
                assert_eq!(told, repaired == 1, "{body}");
                (problem["load_effect"].clone(), problem["detail"].clone())
            };
            assert_eq!(effect["kind"], "nothing_published", "{effect}");
            let told = told.as_str().unwrap();
            let listed = state
                .store()
                .quarantine()
                .list(&Default::default())
                .unwrap();
            let kept = listed
                .iter()
                .any(|item| told.contains(&item.statement.load));
            let right = told.contains("couldn't be recorded")
                && !told.contains("published revision")
                && told.contains("Don't send it again") == quarantined
                && kept == quarantined;
            if !right {
                wrong.push(format!("async={asynchronous}, {data:?}: {told}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An import whose rebuild fails names the load it installed and the quarantine it kept, and
/// the rebuild's failure; as a job it ends failed, not done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_names_its_quarantine_and_its_failed_rebuild() {
    for asynchronous in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )
        .unwrap();
        let store = state.store();
        let app = crate::support::build_app(state);
        let revision = store.current_revision() + 1;
        // The rebuild can't record its inferences: their file's name is taken.
        std::fs::create_dir(dir.path().join("reasoning.state.tmp")).unwrap();
        let addition = format!("{BASELINE}{MIXED_ADDITION}");
        let uri = format!("{IMPORT}?async={asynchronous}");
        let ntriples = Some("application/n-triples");
        let (status, body) = send(&app, Method::POST, &uri, ntriples, &addition).await;
        let (effect, told) = if asynchronous {
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let job = ended_job(&app, &body).await;
            assert_eq!(job["state"], "failed", "{job}");
            (job["report"]["load_effect"].clone(), job["error"].clone())
        } else {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            let problem: Value = serde_json::from_str(&body).unwrap();
            (problem["load_effect"].clone(), problem["detail"].clone())
        };
        assert_eq!(effect["revision"], revision, "{effect}");
        let listed = store.quarantine().list(&Default::default()).unwrap();
        let told = told.as_str().unwrap();
        for part in [
            format!("published revision {revision}"),
            format!("load ID {}", listed[0].statement.load),
            "Reasoning failed".to_owned(),
            "Don't send it again".to_owned(),
        ] {
            assert!(
                told.contains(&part),
                "async={asynchronous}: no {part:?} in {told}"
            );
        }
    }
}

/// An update cut off in the log is told as unknown; the next one and an import, of which
/// nothing was written, as refused, with what to do about it.
#[test]
fn a_write_after_an_unknown_outcome_is_told_as_refused() {
    on_one_writing_thread(async {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let config = StoreConfig::on_disk(dir.path());
            let reasoner = ReasonerConfig::for_mode(ReasoningMode::Rdfs);
            test_state_with_store_config(config, PolicyConfig::default(), reasoner).unwrap()
        };
        drop(open());
        let app = crate::support::build_app(open());
        let insert = |app: Router, name: &'static str| async move {
            let update = format!("INSERT DATA {{ <http://example.org/{name}> a <urn:C> }}");
            let kind = Some("application/sparql-update");
            let (status, body) = send(&app, Method::POST, "/dataset/update", kind, &update).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}: {body}");
            let problem: Value = serde_json::from_str(&body).unwrap();
            problem["detail"].as_str().unwrap().to_owned()
        };
        fail_syncs_of(Some(dir.path().join("wal"))).await;
        let first = insert(app.clone(), "first").await;
        fail_syncs_of(None).await;
        assert_eq!(first, UNKNOWN);
        let second = insert(app.clone(), "second").await;
        assert!(second.contains("reopen the engine to recover"), "{second}");
        let ntriples = Some("application/n-triples");
        let (status, body) = send(&app, Method::POST, IMPORT, ntriples, BASELINE).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let import: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(import["load_effect"]["kind"], "nothing_published", "{body}");
        let told = import["detail"].as_str().unwrap();
        assert!(told.contains("reopen the engine to recover"), "{told}");
    });
}
