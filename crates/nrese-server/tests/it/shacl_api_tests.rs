//! SHACL validation over HTTP (plan step U2, design slice C1b): stored shapes and shapes
//! sent with the request, what is validated, and the report as JSON and as RDF.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::{PolicyConfig, RateLimitConfig};
use nrese_store::{GateSeverity, ShaclGate, StoreConfig, UndecidedPolicy};
use tower::util::ServiceExt;

use crate::access_control_tests::{policy_of, token};
use crate::support::{
    body_is_as_described, body_text, query_text, test_app, test_app_with_store_config,
    test_state_with_store_config,
};
use crate::upgrade_tests::{Server, configure};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SHAPES_GRAPH: &str = "http://rdf4j.org/schema/rdf4j#SHACLShapeGraph";
const PREFIXES: &str = "@prefix ex: <http://example.com/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
";
/// Every person needs a name.
const SHAPES: &str = "ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:property [ sh:path ex:name ; sh:minCount 1 ; sh:message \"a person needs a name\" ] .";

const NAMED_SHAPE: &str = "ex:NameShape a sh:PropertyShape ; sh:targetClass ex:Person ;
    sh:path ex:name ; sh:minCount 1 ; sh:message \"Name fehlt\"@de .";

fn restricted_shacl_app(
    read_shapes: bool,
    reject_results: Option<usize>,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let shapes = if read_shapes {
        format!(", \"{SHAPES_GRAPH}\"")
    } else {
        String::new()
    };
    let policy = format!(
        r#"default = "deny"
inferred = "hidden"
[[role]]
name = "writer"
read = ["http://example.com/open"{shapes}]
write = ["http://example.com/open"]"#
    );
    test_app_with_store_config(
        StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            shacl_reject_results: reject_results,
            ..StoreConfig::in_memory()
        },
        policy_of(&policy)?,
        ReasonerConfig::for_mode(ReasoningMode::Disabled),
    )
}

/// The SHACL gate identifies unchecked writes to a shapes reader. A writer who
/// cannot read shapes gets the same success header whether a check ran or not.
#[tokio::test]
async fn shacl_receipt_header_depends_on_mode_and_shapes_access() -> TestResult {
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let writer = format!("Bearer {}", token(&["writer"]));
    for (gate, visible, hidden) in [
        (ShaclGate::Off, None, None),
        (
            ShaclGate::Report,
            Some("unchecked; cause=no-shapes"),
            Some("not-shown"),
        ),
        (
            ShaclGate::Enforce(GateSeverity::Violation),
            Some("unchecked; cause=no-shapes"),
            Some("not-shown"),
        ),
    ] {
        for (checked, visible) in [(false, visible), (true, None)] {
            let app = receipt_app(gate, UndecidedPolicy::Mark)?;
            if checked {
                let response = send(
                    &app,
                    Method::PUT,
                    "/api/v1/repositories/nrese/shapes",
                    &[("content-type", "text/turtle"), ("authorization", &admin)],
                    format!("{PREFIXES}{NAMED_SHAPE}"),
                )
                .await?;
                assert!(
                    response.status().is_success(),
                    "{}",
                    body_text(response).await?
                );
            }
            for (auth, subject, expected) in [(&admin, "a", visible), (&writer, "b", hidden)] {
                let response =
                    receipt_update(&app, auth, &format!("<urn:{subject}> <urn:p> <urn:o>")).await?;
                assert_eq!(response.status(), StatusCode::NO_CONTENT);
                assert_eq!(
                    response
                        .headers()
                        .get("nrese-shacl")
                        .and_then(|v| v.to_str().ok()),
                    expected,
                    "{gate:?}, checked: {checked}"
                );
                assert_eq!(body_text(response).await?, "");
            }
        }
    }
    Ok(())
}

fn receipt_app(
    gate: ShaclGate,
    policy: UndecidedPolicy,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_store_config(
        StoreConfig {
            shacl_gate: gate,
            gates_undecided: policy,
            ..StoreConfig::in_memory()
        },
        receipt_policy()?,
        ReasonerConfig::for_mode(ReasoningMode::Disabled),
    )
}

fn receipt_policy() -> Result<PolicyConfig, Box<dyn std::error::Error>> {
    policy_of(
        "default = \"deny\"\n[[role]]\nname = \"writer\"\nread = [\"http://example.com/open\"]\nwrite = [\"http://example.com/open\"]",
    )
}

/// A settings write returns its committed settings and effective reasoning using
/// its write authorisation, even after the read budget is spent.
#[tokio::test]
async fn shacl_receipt_settings_writes_answer_with_the_read_bucket_exhausted() -> TestResult {
    let app = test_app_with_store_config(
        StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            ..StoreConfig::in_memory()
        },
        PolicyConfig {
            rate_limits: RateLimitConfig {
                read_requests_per_window: 1,
                ..RateLimitConfig::default()
            },
            ..PolicyConfig::default()
        },
        ReasonerConfig::for_mode(ReasoningMode::Disabled),
    )?;
    let base = "/api/v1/repositories/nrese";
    assert_eq!(
        send(&app, Method::GET, base, &[], "").await?.status(),
        StatusCode::OK
    );
    let rules = "@prefix : <http://e/> . { ?x :parent ?y } => { ?y :child ?x } .";
    for (method, uri, media, body) in [
        (
            Method::PATCH,
            base.to_owned(),
            "application/json",
            r#"{"reasoning":"rdfs","title":"Updated"}"#,
        ),
        (
            Method::PUT,
            format!("{base}/rules?name=family.n3"),
            "text/n3",
            rules,
        ),
    ] {
        let response = send(&app, method.clone(), &uri, &[("content-type", media)], body).await?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = body_text(response).await?;
        assert_eq!(status, StatusCode::OK, "{method}: {body}");
        assert_eq!(headers["nrese-shacl"], "unchecked; cause=rebuild");
        let view: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(view["reasoning"], "rdfs", "{view}");
        assert_eq!(view["settings"]["title"], "Updated", "{view}");
        if method == Method::PUT {
            assert_eq!(view["settings"]["rules"]["text"], rules, "{view}");
        }
    }
    Ok(())
}

async fn receipt_update(
    app: &axum::Router,
    auth: &str,
    triples: &str,
) -> Result<Response, Box<dyn std::error::Error>> {
    send(
        app,
        Method::POST,
        "/dataset/update",
        &[
            ("content-type", "application/sparql-update"),
            ("authorization", auth),
            ("x-request-id", "same-request"),
        ],
        format!("PREFIX ex: <http://example.com/> INSERT DATA {{ GRAPH ex:open {{ {triples} }} }}"),
    )
    .await
}

/// The same write whose refusal depends on unreadable shapes or data gets the
/// same problem response as an undecided refusal with an unreadable shapes graph.
#[tokio::test]
async fn shacl_receipt_refusals_have_one_response_for_unreadable_causes() -> TestResult {
    let writer = format!("Bearer {}", token(&["writer"]));
    let gate = ShaclGate::Enforce(GateSeverity::Violation);
    let mut replies = Vec::new();
    const UNUSABLE: &str = "ex:S a sh:PropertyShape ; sh:targetNode ex:a ; sh:path \"bad\" .";
    for (mode, shapes, preflight) in [
        (
            gate,
            Some(
                "ex:S a sh:PropertyShape ; sh:targetClass ex:Target ; sh:path ex:p ; sh:maxCount 0 .",
            ),
            false,
        ),
        (gate, Some(UNUSABLE), false),
        (gate, None, false),
        (ShaclGate::Report, Some(UNUSABLE), false),
        (gate, Some(UNUSABLE), true),
    ] {
        let dir = tempfile::tempdir()?;
        let mut config = StoreConfig::on_disk(dir.path().join("store"));
        let seed = shapes
            .map(|shapes| -> Result<_, std::io::Error> {
                let input = dir.path().join("seed.trig");
                std::fs::write(
                    &input,
                    format!(
                        "{PREFIXES}
                 <http://example.com/hidden> {{ ex:a a ex:Target . }}
                 <{SHAPES_GRAPH}> {{ {shapes} }}"
                    ),
                )?;
                Ok(nrese_store::BulkLoadRequest {
                    files: vec![input],
                    replace: false,
                    graph: nrese_store::GraphTarget::DefaultGraph,
                    invalid: None,
                })
            })
            .transpose()?;
        if !preflight && let Some(seed) = &seed {
            nrese_store::StoreService::new(config.clone())?.bulk_load(seed)?;
        }
        config.shacl_gate = mode;
        config.gates_undecided = if preflight {
            UndecidedPolicy::Mark
        } else {
            UndecidedPolicy::Refuse
        };
        let reasoning = if preflight {
            ReasoningMode::Rdfs
        } else {
            ReasoningMode::Disabled
        };
        let state = test_state_with_store_config(
            config,
            receipt_policy()?,
            ReasonerConfig::for_mode(reasoning),
        )?;
        let store = state.store();
        if preflight {
            store.bulk_load(seed.as_ref().unwrap())?;
            assert_eq!(
                store.published_receipt().kind(),
                nrese_store::ReceiptKind::Marked(nrese_store::ShaclCause::Import)
            );
        }
        let app = crate::support::build_app(state);
        let response = receipt_update(&app, &writer, "ex:a ex:p ex:o").await?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = body_text(response).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{mode:?}, {shapes:?}: {body}"
        );
        let problem: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(problem["type"], "https://nrese.dev/problems/commit-reject");
        assert!(problem.get("shacl").is_none(), "{problem}");
        if preflight {
            assert_eq!(
                store.published_receipt().kind(),
                nrese_store::ReceiptKind::Marked(nrese_store::ShaclCause::Rebuild)
            );
        }
        replies.push((headers, problem));
    }
    assert_eq!(replies[0], replies[1]);
    assert_eq!(replies[0], replies[2]);
    assert_eq!(replies[0], replies[3]);
    assert_eq!(replies[0], replies[4]);
    Ok(())
}

/// A server configured to refuse unchecked writes refuses both import routes before
/// attempting to read their input, even when the upload asks to run as a job.
#[tokio::test]
async fn shacl_receipt_import_refusal_precedes_rdf_and_job_creation() -> TestResult {
    let app = receipt_app(
        ShaclGate::Enforce(GateSeverity::Violation),
        UndecidedPolicy::Refuse,
    )?;
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let import = "/api/v1/repositories/nrese/import";
    for (uri, media, body) in [
        (import.to_owned(), "text/turtle", "this is not RDF"),
        (
            format!("{import}?async=true"),
            "text/turtle",
            "this is not RDF",
        ),
        (
            format!("{import}/files"),
            "application/json",
            r#"{"files":["absent.nt"]}"#,
        ),
    ] {
        let response = send(
            &app,
            Method::POST,
            &uri,
            &[("content-type", media), ("authorization", &admin)],
            body,
        )
        .await?;
        let status = response.status();
        let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {problem}");
        assert!(
            problem["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("gates.undecided = mark"),
            "{uri}: {problem}"
        );
    }
    let response = send(
        &app,
        Method::GET,
        "/api/v1/jobs",
        &[("authorization", &admin)],
        "",
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let jobs: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(jobs, serde_json::json!([]));
    Ok(())
}

/// The synchronous import answers with the load's own revision, and either a
/// separate settling publication or no effect. An identical append publishes nothing.
#[tokio::test]
async fn shacl_receipt_import_reports_the_load_and_settle_separately() -> TestResult {
    let app = receipt_app(
        ShaclGate::Enforce(GateSeverity::Violation),
        UndecidedPolicy::Mark,
    )?;
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let mut loaded_revision = None;
    for first in [true, false] {
        let response = send(
            &app,
            Method::POST,
            "/api/v1/repositories/nrese/import",
            &[("content-type", "text/turtle"), ("authorization", &admin)],
            "<urn:s> <urn:p> <urn:o> .",
        )
        .await?;
        let status = response.status();
        let report: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert!(report.get("settle_effect").is_none(), "{report}");
        if first {
            loaded_revision = report["revision"].as_u64();
            assert_eq!(report["load_effect"]["kind"], "published", "{report}");
            assert_eq!(report["load_effect"]["revision"].as_u64(), loaded_revision);
            assert_eq!(
                report["load_effect"]["receipt"],
                serde_json::json!({ "kind": "marked", "cause": "import" })
            );
        } else {
            assert_eq!(report["revision"].as_u64(), loaded_revision);
            assert_eq!(
                report["load_effect"]["kind"], "nothing_published",
                "{report}"
            );
        }
    }
    Ok(())
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): an enforcing gate reports what the
/// committer's own graphs show and applies the result bound to that report. Equal
/// readable data gives the same list and omitted count.
#[tokio::test]
async fn a_restricted_shacl_refusal_body_depends_only_on_readable_graphs() -> TestResult {
    for reject_results in [None, Some(1)] {
        restricted_refusal_at_bound(reject_results).await?;
    }
    Ok(())
}

async fn restricted_refusal_at_bound(reject_results: Option<usize>) -> TestResult {
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let writer = format!("Bearer {}", token(&["writer"]));
    let mut replies = Vec::new();
    // Each hidden graph satisfies a different visible focus node and adds its own focus
    // when Candidate becomes a subclass of Person. Even filtering the full report by
    // visible focus nodes would leave different answers and lose a visible result.
    for hidden in [
        "ex:bob ex:name \"Bob\" . ex:secretOne a ex:Candidate ; ex:note \"Name fehlt\"@de",
        "ex:ada ex:name \"Ada\" . ex:secretTwo a ex:Candidate ; ex:note \"A name is required\"",
    ] {
        let app = restricted_shacl_app(true, reject_results)?;
        let update = "/dataset/update";
        let media = ("content-type", "application/sparql-update");
        let auth = ("authorization", admin.as_str());
        let seed = format!(
            "PREFIX ex: <http://example.com/> INSERT DATA {{ GRAPH ex:secret {{ {hidden} }} }}"
        );
        let response = send(&app, Method::POST, update, &[media, auth], seed).await?;
        assert!(
            response.status().is_success(),
            "{}",
            body_text(response).await?
        );
        let setup =
            format!("{PREFIXES}{NAMED_SHAPE}\nex:NameShape sh:message \"A name is required\" .");
        let response = send(
            &app,
            Method::PUT,
            "/api/v1/repositories/nrese/shapes",
            &[("content-type", "text/turtle"), auth],
            setup,
        )
        .await?;
        assert!(
            response.status().is_success(),
            "{}",
            body_text(response).await?
        );
        let response = send(
            &app,
            Method::POST,
            update,
            &[
                media,
                ("authorization", &writer),
                ("x-request-id", "same-request"),
            ],
            "PREFIX ex: <http://example.com/>
             INSERT DATA { GRAPH ex:open {
                ex:bob a ex:Person . ex:ada a ex:Person .
                ex:Candidate <http://www.w3.org/2000/01/rdf-schema#subClassOf> ex:Person
             } }",
        )
        .await?;
        replies.push((response.status(), body_text(response).await?));
    }
    assert_eq!(replies[0], replies[1]);
    let (status, body) = &replies[0];
    let problem: serde_json::Value = serde_json::from_str(body)?;
    let expected = [
        name_result(
            "ada",
            &[("A name is required", None), ("Name fehlt", Some("de"))],
        ),
        name_result(
            "bob",
            &[("A name is required", None), ("Name fehlt", Some("de"))],
        ),
    ];
    let listed = reject_results.unwrap_or(expected.len());
    assert_eq!(
        problem["shacl"]["results"],
        serde_json::json!(&expected[..listed]),
        "{body}"
    );
    assert_eq!(problem["shacl"]["results_omitted"], expected.len() - listed);
    assert_eq!(*status, StatusCode::BAD_REQUEST);
    assert_eq!(problem["type"], "https://nrese.dev/problems/shacl-reject");
    assert!(!body.contains("secret"), "{body}");
    Ok(())
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): unreadable shapes and SHACL-SPARQL
/// shapes supply no SHACL report to a committer who can read only some graphs.
#[tokio::test]
async fn a_restricted_shacl_refusal_can_withhold_the_report() -> TestResult {
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let writer = format!("Bearer {}", token(&["writer"]));
    for (read_shapes, shapes, data) in [
        (false, NAMED_SHAPE, "ex:bob a ex:Person"),
        (true, SPARQL_SHAPES, "ex:bob a ex:Person ; ex:name \"Bob\""),
    ] {
        let app = restricted_shacl_app(read_shapes, None)?;
        let setup = send(
            &app,
            Method::PUT,
            "/api/v1/repositories/nrese/shapes",
            &[("content-type", "text/turtle"), ("authorization", &admin)],
            format!("{PREFIXES}{shapes}"),
        )
        .await?;
        assert!(setup.status().is_success(), "{}", body_text(setup).await?);
        let response = send(
            &app,
            Method::POST,
            "/dataset/update",
            &[
                ("content-type", "application/sparql-update"),
                ("authorization", &writer),
            ],
            format!(
                "PREFIX ex: <http://example.com/> INSERT DATA {{ GRAPH ex:open {{ {data} }} }}"
            ),
        )
        .await?;
        let status = response.status();
        let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        assert_eq!(
            (problem["type"].as_str(), problem.get("shacl")),
            (Some("https://nrese.dev/problems/commit-reject"), None),
            "{problem}"
        );
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// Spec (docs/ops/http-api.md): the gate refuses data writes with
/// 409 when the stored shapes can't compile, and names the problem only to a writer
/// who can read the shapes graph.
#[tokio::test]
async fn unusable_stored_shapes_conflict_with_data_writes() -> TestResult {
    let app = restricted_shacl_app(false, None)?;
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let writer = format!("Bearer {}", token(&["writer"]));
    let uri = format!(
        "/api/v1/repositories/nrese/import?graph={}",
        encode(SHAPES_GRAPH)
    );
    let setup = send(
        &app,
        Method::POST,
        &uri,
        &[("content-type", "text/turtle"), ("authorization", &admin)],
        format!(
            "{PREFIXES}ex:NameShape a sh:PropertyShape ; sh:targetNode ex:a ; sh:path \"bad\" ."
        ),
    )
    .await?;
    assert_eq!(
        setup.status(),
        StatusCode::OK,
        "{}",
        body_text(setup).await?
    );

    for (authorization, expected_status, expected_type, detail) in [
        (
            admin.as_str(),
            StatusCode::CONFLICT,
            "https://nrese.dev/problems/shacl-shapes-unusable",
            "ill-formed SHACL shapes: shape <http://example.com/NameShape>: sh:path isn't an IRI or a path",
        ),
        (
            writer.as_str(),
            StatusCode::BAD_REQUEST,
            "https://nrese.dev/problems/commit-reject",
            "the mutation was rejected; the graphs you can read show no reason by themselves (within the operation's budget). Only statements in graphs you can read are shown.",
        ),
    ] {
        let response = send(
            &app,
            Method::POST,
            "/dataset/update",
            &[
                ("content-type", "application/sparql-update"),
                ("authorization", authorization),
            ],
            "PREFIX ex: <http://example.com/>
             INSERT DATA { GRAPH ex:open { ex:a a ex:Person } }",
        )
        .await?;
        let status = response.status();
        let body = body_text(response).await?;
        assert_eq!(status, expected_status, "{body}");
        let problem: serde_json::Value = serde_json::from_str(&body)?;
        assert_eq!(problem["type"], expected_type);
        assert_eq!(problem["detail"], detail);
        if authorization == writer.as_str() {
            assert!(!body.contains("NameShape"), "{body}");
        } else {
            assert_eq!(problem["title"], "SHACL Shapes Unusable");
        }
    }
    Ok(())
}

/// Control (the disclosure exception, docs/ops/http-api.md): a writer who may not read the
/// shapes graph sends the same data write in two states its view can't tell apart, the
/// stored shapes not compiling, and compiling with the write breaking one, and gets the same
/// answer: status, headers and problem.
#[tokio::test]
async fn hidden_unusable_shapes_and_a_hidden_violation_are_answered_alike() -> TestResult {
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let writer = format!("Bearer {}", token(&["writer"]));
    let uri = format!(
        "/api/v1/repositories/nrese/import?graph={}",
        encode(SHAPES_GRAPH)
    );
    let unusable = "ex:NameShape a sh:PropertyShape ; sh:targetClass ex:Person ; sh:path \"bad\" .";
    let mut answers = Vec::new();
    for shapes in [unusable, NAMED_SHAPE] {
        let app = restricted_shacl_app(false, None)?;
        let setup = send(
            &app,
            Method::POST,
            &uri,
            &[("content-type", "text/turtle"), ("authorization", &admin)],
            format!("{PREFIXES}{shapes}"),
        )
        .await?;
        assert_eq!(
            setup.status(),
            StatusCode::OK,
            "{}",
            body_text(setup).await?
        );
        let response = send(
            &app,
            Method::POST,
            "/dataset/update",
            &[
                ("content-type", "application/sparql-update"),
                ("authorization", &writer),
            ],
            "PREFIX ex: <http://example.com/>
             INSERT DATA { GRAPH ex:open { ex:bob a ex:Person } }",
        )
        .await?;
        answers.push(answer_of_its_request(response).await?);
    }
    assert_eq!(answers[0], answers[1]);
    let problem = &answers[0].2;
    assert_eq!(
        (answers[0].0, problem["type"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("https://nrese.dev/problems/commit-reject")
        ),
        "{problem}"
    );
    Ok(())
}

/// Control: the preflight's rebuild of a stale RDFS closure, which infers
/// from statements in a graph the writer may not read, refused at the process's memory
/// limit, is answered alike to that writer and to an administrator: status, headers and
/// problem, its advice included. The store is loaded and its inferences made without the
/// limit; it is served under one far below any process's memory, and its closure made stale.
#[tokio::test]
async fn a_preflight_refusal_is_answered_alike_to_a_restricted_writer() -> TestResult {
    let facts: String = (0..2_000)
        .map(|i| format!("ex:s{i} ex:says ex:o{i} . "))
        .collect();
    let trig = format!(
        "{PREFIXES}<http://example.com/secret> {{ {facts} }}
         ex:open {{ ex:says <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> ex:claims }}"
    );
    let policy = r#"default = "deny"
inferred = "hidden"
[[role]]
name = "writer"
read = ["http://example.com/open"]
write = ["http://example.com/open"]"#;
    let mut answers = Vec::new();
    for roles in [&["nrese.admin"][..], &["writer"][..]] {
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data.trig");
        std::fs::write(&data, &trig)?;
        let at = dir.path().join("store");
        let loaded = nrese_store::StoreService::new(StoreConfig::on_disk(&at))?;
        loaded.bulk_load(&nrese_store::BulkLoadRequest {
            files: vec![data],
            replace: false,
            graph: nrese_store::GraphTarget::DefaultGraph,
            invalid: None,
        })?;
        loaded.rematerialise(nrese_reasoner::rulesets::Ruleset::Rdfs)?;
        drop(loaded);
        let store = nrese_store::StoreService::new(StoreConfig {
            process_memory_bytes: nrese_store::ProcessMemory::Bytes(1 << 20),
            ..StoreConfig::on_disk(&at)
        })?;
        let app = crate::support::test_app_with_store(
            store.clone(),
            policy_of(policy)?,
            ReasonerConfig::for_mode(ReasoningMode::Rdfs),
        )?;
        store.invalidate_reasoning()?;
        let authorization = format!("Bearer {}", token(roles));
        let response = send(
            &app,
            Method::POST,
            "/dataset/update",
            &[
                ("content-type", "application/sparql-update"),
                ("authorization", &authorization),
            ],
            "PREFIX ex: <http://example.com/> INSERT DATA { GRAPH ex:open { ex:a ex:p ex:b } }",
        )
        .await?;
        answers.push(answer_of_its_request(response).await?);
    }
    assert!(!answers[0].0.is_success(), "{answers:?}");
    let detail = answers[0].2["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("memory limit"), "{answers:?}");
    assert_eq!(answers[0], answers[1]);
    Ok(())
}

/// What an answer tells of anything but its own request: its status, its headers but the
/// date and the request's id, and its problem but that id.
async fn answer_of_its_request(
    response: Response,
) -> Result<(StatusCode, Vec<(String, String)>, serde_json::Value), Box<dyn std::error::Error>> {
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "date" | "x-request-id"))
        .map(|(name, value)| (name.to_string(), format!("{value:?}")))
        .collect();
    let mut problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let id = problem
        .as_object_mut()
        .and_then(|problem| problem.remove("request_id"));
    assert!(id.is_some(), "a problem names its request: {problem}");
    Ok((status, headers, problem))
}

/// Spec (docs/ops/http-api.md): a reporting gate also refuses a data write
/// whose stored shapes can't compile, and says so the same way, with 409.
#[tokio::test]
async fn a_reporting_gate_answers_unusable_shapes_as_a_conflict_too() -> TestResult {
    let app = test_app_with_store_config(
        StoreConfig {
            shacl_gate: ShaclGate::Report,
            ..StoreConfig::in_memory()
        },
        policy_of("default = \"deny\"")?,
        ReasonerConfig::for_mode(ReasoningMode::Disabled),
    )?;
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let uri = format!(
        "/api/v1/repositories/nrese/import?graph={}",
        encode(SHAPES_GRAPH)
    );
    let setup = send(
        &app,
        Method::POST,
        &uri,
        &[("content-type", "text/turtle"), ("authorization", &admin)],
        format!(
            "{PREFIXES}ex:NameShape a sh:PropertyShape ; sh:targetNode ex:a ; sh:path \"bad\" ."
        ),
    )
    .await?;
    assert_eq!(
        setup.status(),
        StatusCode::OK,
        "{}",
        body_text(setup).await?
    );
    let response = send(
        &app,
        Method::POST,
        "/dataset/update",
        &[
            ("content-type", "application/sparql-update"),
            ("authorization", &admin),
        ],
        "INSERT DATA { <http://example.com/a> a <http://example.com/Person> }",
    )
    .await?;
    let status = response.status();
    let body = body_text(response).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let problem: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(
        problem["type"],
        "https://nrese.dev/problems/shacl-shapes-unusable"
    );
    Ok(())
}

/// A result of the name shapes as JSON, its `messages` as (text, language tag) pairs.
fn name_result(person: &str, messages: &[(&str, Option<&str>)]) -> serde_json::Value {
    let (texts, languages): (Vec<&str>, Vec<Option<&str>>) = messages.iter().copied().unzip();
    serde_json::json!({
        "focusNode": format!("http://example.com/{person}"),
        "resultPath": "http://example.com/name",
        "value": null,
        "sourceShape": "http://example.com/NameShape",
        "sourceConstraintComponent": "http://www.w3.org/ns/shacl#MinCountConstraintComponent",
        "resultSeverity": "http://www.w3.org/ns/shacl#Violation",
        "resultMessage": texts,
        "resultMessageLanguage": languages,
    })
}

/// What a store whose gate only reports logs for the write of `data`, which it accepts, with
/// `shapes` stored.
fn reporting_gate_log(shapes: &str, data: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::{Read, Seek};
    use std::sync::Arc;

    use nrese_store::{
        MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest,
        StoreService,
    };

    let store = StoreService::new(StoreConfig {
        shacl_gate: ShaclGate::Report,
        ..StoreConfig::in_memory()
    })?;
    let reasoner =
        nrese_reasoner::ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    let pipeline = MutationPipeline::new(Arc::new(store), Arc::new(reasoner));
    let apply = |body: &str| {
        let update = format!(
            "PREFIX ex: <http://example.com/> PREFIX sh: <http://www.w3.org/ns/shacl#> {body}"
        );
        pipeline.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(update)),
            &Requester::all(),
            &MutationTicket::new(),
        )
    };
    apply("INSERT DATA { ex:z ex:seed ex:z }")?;
    apply(&format!(
        "INSERT DATA {{ GRAPH <{SHAPES_GRAPH}> {{ {shapes} }} }}"
    ))?;
    let mut log = tempfile::tempfile()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.try_clone()?)
        .finish();
    let write = tracing::subscriber::with_default(subscriber, || {
        apply(&format!("INSERT DATA {{ {data} }}"))
    });
    log.rewind()?;
    let mut output = String::new();
    log.read_to_string(&mut output)?;
    write?;
    Ok(output)
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): report mode accepts the write and
/// logs its results, with the first result chosen by the same term order as a refusal.
#[test]
fn the_reporting_gate_logs_its_first_result_in_term_order() -> TestResult {
    let output = reporting_gate_log(NAMED_SHAPE, "ex:z a ex:Person . ex:a a ex:Person")?;
    assert!(
        output.lines().any(|line| {
            line.contains("first: focus node <http://example.com/a>")
                && line.contains("SHACL gate: not rejected")
        }),
        "{output}"
    );
    Ok(())
}

/// Spec (docs/design/shacl.md): report mode accepts the write and logs how many results and
/// failures it introduces. A constraint past the pattern size limit is one failure, one within it
/// gives its result.
#[test]
fn the_reporting_gate_logs_a_pattern_past_the_size_limit_as_a_failure() -> TestResult {
    for (pattern, logged) in [
        (PAST_THE_LIMIT, "0 SHACL result(s) and 1 failure(s)"),
        (WITHIN_THE_LIMIT, "1 SHACL result(s) and 0 failure(s)"),
    ] {
        let [_, (ask, _)] = pattern_constraints(pattern);
        let output = reporting_gate_log(&ask, "ex:a ex:p \"a\"")?;
        assert!(
            output.lines().any(|line| line.contains(logged)),
            "{pattern}: {output}"
        );
    }
    Ok(())
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): every committing protocol answers
/// a SHACL refusal with the same structured results and first-result explanation.
#[tokio::test]
async fn every_commit_protocol_carries_the_shacl_refusal() -> TestResult {
    let app = test_app_with_store_config(
        StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            ..StoreConfig::in_memory()
        },
        policy_of("default = \"deny\"")?,
        ReasonerConfig::for_mode(ReasoningMode::Disabled),
    )?;
    let admin = format!("Bearer {}", token(&["nrese.admin"]));
    let auth = ("authorization", admin.as_str());
    let update_media = ("content-type", "application/sparql-update");
    let turtle = ("content-type", "text/turtle");
    let data = "<http://example.com/bob> a <http://example.com/Person> .";
    let update = format!("INSERT DATA {{ {data} }}");
    let shapes = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/nrese/shapes",
        &[auth, turtle],
        format!("{PREFIXES}{NAMED_SHAPE}"),
    )
    .await?;
    assert!(shapes.status().is_success(), "{}", body_text(shapes).await?);

    let repo = "/repositories/nrese";
    let opened = send(
        &app,
        Method::POST,
        &format!("{repo}/transactions"),
        &[auth],
        Body::empty(),
    )
    .await?;
    let tx = opened.headers()["location"].to_str()?.to_owned();
    let staged = send(
        &app,
        Method::PUT,
        &format!("{tx}?action=ADD"),
        &[auth, turtle],
        data,
    )
    .await?;
    assert_eq!(
        staged.status(),
        StatusCode::OK,
        "{}",
        body_text(staged).await?
    );

    let opened = send(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/sessions",
        &[auth],
        Body::empty(),
    )
    .await?;
    let opened: serde_json::Value = serde_json::from_str(&body_text(opened).await?)?;
    let session = opened["path"].as_str().expect("session path");
    let staged = send(
        &app,
        Method::POST,
        &format!("{session}/update"),
        &[auth, update_media],
        update.clone(),
    )
    .await?;
    assert!(staged.status().is_success(), "{}", body_text(staged).await?);

    let restore = format!(
        "<http://example.com/bob> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/Person> .\n\
         <http://example.com/NameShape> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#PropertyShape> <{SHAPES_GRAPH}> .\n\
         <http://example.com/NameShape> <http://www.w3.org/ns/shacl#targetClass> <http://example.com/Person> <{SHAPES_GRAPH}> .\n\
         <http://example.com/NameShape> <http://www.w3.org/ns/shacl#path> <http://example.com/name> <{SHAPES_GRAPH}> .\n\
         <http://example.com/NameShape> <http://www.w3.org/ns/shacl#minCount> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> <{SHAPES_GRAPH}> .\n\
         <http://example.com/NameShape> <http://www.w3.org/ns/shacl#message> \"Name fehlt\"@de <{SHAPES_GRAPH}> .\n"
    );
    let expected = serde_json::json!({
        "results": [name_result("bob", &[("Name fehlt", Some("de"))])],
        "results_omitted": 0,
        "failures": [],
        "failures_omitted": 0
    });
    for (method, uri, media, payload) in [
        (
            Method::POST,
            "/dataset/update",
            update_media,
            update.as_str(),
        ),
        (Method::PUT, "/dataset/data?default", turtle, data),
        (Method::POST, "/dataset/tell", turtle, data),
        (Method::POST, "/repositories/nrese/statements", turtle, data),
        (Method::PUT, &format!("{tx}?action=COMMIT"), turtle, ""),
        (Method::POST, &format!("{session}/commit"), turtle, ""),
        (
            Method::POST,
            "/ops/api/admin/dataset/restore",
            ("content-type", "application/n-quads"),
            restore.as_str(),
        ),
    ] {
        let response = send(&app, method, uri, &[auth, media], payload.to_owned()).await?;
        let status = response.status();
        let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        assert_eq!(problem["shacl"], expected, "{uri}: {problem}");
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(problem["type"], "https://nrese.dev/problems/shacl-reject");
        let reason = &problem["reasoner_reject"];
        assert_eq!(
            reason["violated_constraint"],
            expected["results"][0]["sourceConstraintComponent"]
        );
        assert_eq!(reason["focus_resource"], "<http://example.com/bob>");
        assert_eq!(reason["evidence"], serde_json::json!([]));
    }
    let bad = send(
        &app,
        Method::POST,
        "/dataset/update",
        &[auth, update_media],
        "bad",
    )
    .await?;
    let problem: serde_json::Value = serde_json::from_str(&body_text(bad).await?)?;
    assert_eq!(problem.get("shacl"), None, "{problem}");
    Ok(())
}

fn encode(text: &str) -> String {
    serde_urlencoded::to_string([("v", text)]).expect("encodes")[2..].to_owned()
}

async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> Result<Response, Box<dyn std::error::Error>> {
    let mut request = Request::builder().uri(uri).method(method);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    Ok(app.clone().oneshot(request.body(body.into())?).await?)
}

/// Puts `turtle` into the named graph `graph`.
async fn put(app: &axum::Router, graph: &str, turtle: &str) -> TestResult {
    let uri = format!("/dataset/data?graph={}", encode(graph));
    let body = format!("{PREFIXES}{turtle}");
    let response = send(
        app,
        Method::PUT,
        &uri,
        &[("content-type", "text/turtle")],
        body,
    )
    .await?;
    assert!(
        response.status().is_success(),
        "{graph}: {}",
        response.status()
    );
    Ok(())
}

async fn report(
    app: &axum::Router,
    uri: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let response = send(
        app,
        Method::GET,
        uri,
        &[("accept", "application/json")],
        Body::empty(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    Ok(serde_json::from_str(&body_text(response).await?)?)
}

fn focus_nodes(report: &serde_json::Value) -> Vec<&str> {
    let mut nodes: Vec<&str> = report["results"]
        .as_array()
        .expect("results")
        .iter()
        .filter_map(|result| result["focusNode"].as_str())
        .collect();
    nodes.sort_unstable();
    nodes
}

/// Shapes stored in the repository's shapes graph: the report, what the parameters
/// select, and that the shapes themselves aren't validated as data.
#[tokio::test]
async fn stored_shapes_validate_the_repository() -> TestResult {
    let app = test_app()?;
    // Without shapes there is nothing to violate.
    let empty = report(&app, "/dataset/shacl").await?;
    assert_eq!(empty["conforms"], true);
    assert_eq!(empty["shapes"], 0);

    put(&app, SHAPES_GRAPH, SHAPES).await?;
    put(
        &app,
        "http://example.com/g1",
        "ex:ada a ex:Person ; ex:name \"Ada\" .",
    )
    .await?;
    put(&app, "http://example.com/g2", "ex:bob a ex:Person .").await?;

    let all = report(&app, "/dataset/shacl").await?;
    assert_eq!(all["conforms"], false);
    assert_eq!(all["shapes"], 2, "the node shape and its property shape");
    assert_eq!(focus_nodes(&all), ["http://example.com/bob"]);
    let result = &all["results"][0];
    assert_eq!(result["resultPath"], "http://example.com/name");
    assert_eq!(
        result["sourceConstraintComponent"],
        "http://www.w3.org/ns/shacl#MinCountConstraintComponent"
    );
    assert_eq!(
        result["resultSeverity"],
        "http://www.w3.org/ns/shacl#Violation"
    );
    assert_eq!(result["resultMessage"][0], "a person needs a name");
    assert!(result["value"].is_null());
    assert!(
        result["sourceShape"]
            .as_str()
            .is_some_and(|shape| shape.starts_with("_:"))
    );

    // One graph at a time.
    let g1 = format!("/dataset/shacl?graph={}", encode("http://example.com/g1"));
    assert_eq!(report(&app, &g1).await?["conforms"], true);
    let g2 = format!("/dataset/shacl?graph={}", encode("http://example.com/g2"));
    assert_eq!(report(&app, &g2).await?["conforms"], false);
    assert_eq!(
        report(&app, "/dataset/shacl?default").await?["conforms"],
        true
    );
    let missing = format!("/dataset/shacl?graph={}", encode("http://example.com/none"));
    assert_eq!(report(&app, &missing).await?["conforms"], true);

    // Other stored shapes, by their graph.
    put(
        &app,
        "http://example.com/strict",
        "ex:Strict sh:targetClass ex:Person ; sh:path ex:email ; sh:minCount 1 ; sh:severity sh:Warning .",
    )
    .await?;
    let strict = format!(
        "/dataset/shacl?shapes-graph={}",
        encode("http://example.com/strict")
    );
    let strict = report(&app, &strict).await?;
    assert_eq!(
        focus_nodes(&strict),
        ["http://example.com/ada", "http://example.com/bob"]
    );
    assert_eq!(
        strict["results"][0]["resultSeverity"],
        "http://www.w3.org/ns/shacl#Warning"
    );

    for uri in [
        "/dataset/shacl?default&graph=http%3A%2F%2Fexample.com%2Fg1",
        "/dataset/shacl?infer=perhaps",
        "/dataset/shacl?shapes-graph=not%20an%20iri",
    ] {
        let response = send(&app, Method::GET, uri, &[], Body::empty()).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
    }
    Ok(())
}

/// The report is RDF by default, and it is the same report: stored as a graph, a query
/// finds what the JSON says.
#[tokio::test]
async fn the_report_round_trips_as_rdf() -> TestResult {
    let app = test_app()?;
    put(&app, SHAPES_GRAPH, SHAPES).await?;
    put(&app, "http://example.com/g", "ex:bob a ex:Person .").await?;

    let response = send(&app, Method::GET, "/dataset/shacl", &[], Body::empty()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/turtle")
    );
    let turtle = body_text(response).await?;

    let target = format!(
        "/dataset/data?graph={}",
        encode("http://example.com/report")
    );
    let response = send(
        &app,
        Method::PUT,
        &target,
        &[("content-type", "text/turtle")],
        turtle,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let found = query_text(
        app.clone(),
        "PREFIX sh: <http://www.w3.org/ns/shacl#> PREFIX ex: <http://example.com/>
         ASK { GRAPH ex:report {
           ?report a sh:ValidationReport ; sh:conforms false ; sh:result ?result .
           ?result a sh:ValidationResult ; sh:focusNode ex:bob ; sh:resultPath ex:name ;
             sh:sourceConstraintComponent sh:MinCountConstraintComponent ;
             sh:resultSeverity sh:Violation ; sh:resultMessage \"a person needs a name\" .
         } }",
    )
    .await?;
    assert!(found.contains("true"), "{found}");

    for (accept, marker) in [
        (
            "application/n-triples",
            "<http://www.w3.org/ns/shacl#conforms>",
        ),
        ("application/ld+json", "http://www.w3.org/ns/shacl#conforms"),
        ("application/rdf+xml", "ValidationReport"),
    ] {
        let response = send(
            &app,
            Method::GET,
            "/dataset/shacl",
            &[("accept", accept)],
            Body::empty(),
        )
        .await?;
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some(accept)
        );
        assert!(body_text(response).await?.contains(marker), "{accept}");
    }
    let response = send(
        &app,
        Method::GET,
        "/dataset/shacl",
        &[("accept", "image/png")],
        Body::empty(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    Ok(())
}

/// SHACL 1.0 §2.1.5: the values of `sh:message` are "xsd:string literals or literals with a
/// language tag", and §3.6.2.7: `sh:resultMessage` "may have multiple values", no two with the
/// same language tag, so a client picks one by its language. The JSON report keeps each
/// message's text in `resultMessage` and gives its language tag at the same position in
/// `resultMessageLanguage`, null for a message without one.
#[tokio::test]
async fn the_json_report_gives_each_message_its_language() -> TestResult {
    let app = test_app()?;
    put(
        &app,
        SHAPES_GRAPH,
        "ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ;
           sh:property [ sh:path ex:name ; sh:minCount 1 ;
             sh:message \"a person needs a name\" , \"every person needs a name\"@en ,
               \"eine Person braucht einen Namen\"@de ] .",
    )
    .await?;
    put(&app, "http://example.com/g", "ex:bob a ex:Person .").await?;
    let report = report(&app, "/dataset/shacl").await?;
    let results = report["results"].as_array().expect("results");
    assert_eq!(results.len(), 1, "{report}");
    let result = &results[0];
    let mut messages: Vec<(&str, Option<&str>)> = result["resultMessage"]
        .as_array()
        .expect("messages")
        .iter()
        .enumerate()
        .map(|(i, text)| {
            (
                text.as_str().expect("a message's text"),
                result["resultMessageLanguage"][i].as_str(),
            )
        })
        .collect();
    messages.sort_unstable();
    assert_eq!(
        messages,
        [
            ("a person needs a name", None),
            ("eine Person braucht einen Namen", Some("de")),
            ("every person needs a name", Some("en")),
        ],
        "{report}"
    );
    assert_eq!(
        result["resultMessageLanguage"].as_array().map(Vec::len),
        Some(3),
        "one entry per message: {report}"
    );
    Ok(())
}

/// Shapes sent with the request are validated against and leave nothing behind.
#[tokio::test]
async fn posted_shapes_validate_without_being_stored() -> TestResult {
    let app = test_app()?;
    put(
        &app,
        "http://example.com/g",
        "ex:bob a ex:Person . ex:ada a ex:Person ; ex:name \"Ada\" .",
    )
    .await?;
    let before = crate::support::dataset_info_text(app.clone()).await?;

    let post = |body: String, content_type: &'static str| {
        let app = app.clone();
        async move {
            send(
                &app,
                Method::POST,
                "/dataset/shacl",
                &[
                    ("content-type", content_type),
                    ("accept", "application/json"),
                ],
                body,
            )
            .await
        }
    };
    let response = post(format!("{PREFIXES}{SHAPES}"), "text/turtle").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let report: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(report["conforms"], false);
    assert_eq!(focus_nodes(&report), ["http://example.com/bob"]);

    // Nothing was committed: same revision and counts, no shapes anywhere, and the
    // writer is free.
    assert_eq!(
        crate::support::dataset_info_text(app.clone()).await?,
        before
    );
    let shapes = query_text(
        app.clone(),
        "ASK { GRAPH ?g { ?s <http://www.w3.org/ns/shacl#targetClass> ?c } }",
    )
    .await?;
    assert!(shapes.contains("false"), "{shapes}");
    put(
        &app,
        "http://example.com/g",
        "ex:bob a ex:Person ; ex:name \"Bob\" .",
    )
    .await?;
    let response = post(format!("{PREFIXES}{SHAPES}"), "text/turtle").await?;
    let report: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(report["conforms"], true);

    // Ill-formed shapes are the request's fault, and the answer says which shape.
    let broken = format!("{PREFIXES}ex:Broken sh:targetClass ex:Person ; sh:minCount \"many\" .");
    let response = post(broken, "text/turtle").await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem = body_text(response).await?;
    assert!(
        problem.contains("http://example.com/Broken") && problem.contains("sh:minCount"),
        "{problem}"
    );
    let response = post("not turtle {".to_owned(), "text/turtle").await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = post("{}".to_owned(), "application/json").await?;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    Ok(())
}

/// A pattern past the size limit of a compiled regular expression, and one within it. The value
/// "a" matches neither.
const PAST_THE_LIMIT: &str = "^([a-z]{1000}){1000}$";
const WITHIN_THE_LIMIT: &str = "^b$";

/// A SELECT constraint that the values of `ex:p` on `ex:a` violate by matching `pattern`, and an
/// ASK validator that they violate by not matching it, each with whether the value "a" conforms.
fn pattern_constraints(pattern: &str) -> [(String, bool); 2] {
    let select = format!(
        "ex:Select a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
         ex:Q sh:select '''SELECT $this WHERE {{
             $this <http://example.com/p> ?v FILTER REGEX(?v, \"{pattern}\") }}''' ."
    );
    let ask = format!(
        "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:checked ] ;
           sh:validator [ a sh:SPARQLAskValidator ;
             sh:ask '''ASK {{ FILTER REGEX($value, \"{pattern}\") }}''' ] .
         ex:Ask a sh:PropertyShape ; sh:targetNode ex:a ; sh:path ex:p ; ex:checked true ."
    );
    [(select, true), (ask, false)]
}

/// The answer of the ASK query `query`, which succeeds.
async fn ask(app: &axum::Router, query: String) -> Result<bool, Box<dyn std::error::Error>> {
    let headers = [
        ("content-type", "application/sparql-query"),
        ("accept", "application/sparql-results+json"),
    ];
    let response = send(app, Method::POST, "/dataset/query", &headers, query).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let answer: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    Ok(answer["boolean"].as_bool().ok_or("an ASK's answer")?)
}

/// Spec: a validation that needs a regular expression past this engine's size limit has no
/// verdict: 400 with the limit named, whichever report format is asked for, and no
/// `sh:conforms` in either. A constraint within the limit gives its verdict in both.
#[tokio::test]
async fn a_validation_past_the_pattern_size_limit_answers_no_verdict_in_any_format() -> TestResult {
    let app = test_app()?;
    put(&app, "http://example.com/g", "ex:a ex:p \"a\" .").await?;
    for accept in ["application/json", "text/turtle"] {
        let validate = |shape: String| {
            let headers = [("content-type", "text/turtle"), ("accept", accept)];
            let (app, body) = (app.clone(), format!("{PREFIXES}{shape}"));
            async move { send(&app, Method::POST, "/dataset/shacl", &headers, body).await }
        };
        for (shape, _) in pattern_constraints(PAST_THE_LIMIT) {
            let response = validate(shape.clone()).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{shape}");
            let answer = body_text(response).await?;
            assert!(answer.contains("1 MiB"), "{accept}, {shape}: {answer}");
            assert!(!answer.contains("conforms"), "{accept}, {shape}: {answer}");
        }
        for (shape, conforms) in pattern_constraints(WITHIN_THE_LIMIT) {
            let response = validate(shape.clone()).await?;
            assert_eq!(response.status(), StatusCode::OK, "{accept}, {shape}");
            let answer = body_text(response).await?;
            let told = if accept == "application/json" {
                let report: serde_json::Value = serde_json::from_str(&answer)?;
                report["conforms"] == conforms
            } else {
                put(&app, "http://example.com/report", &answer).await?;
                let verdict = format!(
                    "ASK {{ GRAPH <http://example.com/report> {{
                       ?report <http://www.w3.org/ns/shacl#conforms> {conforms} }} }}"
                );
                ask(&app, verdict).await?
            };
            assert!(told, "{accept}, {shape}, conforms {conforms}: {answer}");
        }
    }
    Ok(())
}

/// Spec: a write that the enforcing gate refuses because a constraint needs a regular expression
/// past this engine's size limit is answered 400 with the limit named, and nothing of it is
/// stored. A constraint within the limit lets a conforming write through.
#[tokio::test]
async fn a_write_refused_for_a_pattern_past_the_size_limit_is_answered_with_the_limit() -> TestResult
{
    for (pattern, status) in [
        (PAST_THE_LIMIT, StatusCode::BAD_REQUEST),
        (WITHIN_THE_LIMIT, StatusCode::NO_CONTENT),
    ] {
        let config = StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            ..StoreConfig::default()
        };
        let app =
            test_app_with_store_config(config, PolicyConfig::default(), ReasonerConfig::default())?;
        let [(select, _), _] = pattern_constraints(pattern);
        put(&app, SHAPES_GRAPH, &select).await?;
        let triple = "<http://example.com/a> <http://example.com/p> \"a\"";
        let response = send(
            &app,
            Method::POST,
            "/dataset/update",
            &[("content-type", "application/sparql-update")],
            format!("INSERT DATA {{ {triple} }}"),
        )
        .await?;
        assert_eq!(response.status(), status, "{pattern}");
        let answer = body_text(response).await?;
        assert_eq!(
            answer.contains("1 MiB"),
            status == StatusCode::BAD_REQUEST,
            "{pattern}: {answer}"
        );
        let stored = ask(&app, format!("ASK {{ {triple} }}")).await?;
        assert_eq!(stored, status == StatusCode::NO_CONTENT, "{pattern}");
    }
    Ok(())
}

/// The shapes graph is a managed object: shapes that don't compile are refused, with every
/// problem, whichever way they are written, and the graph stays as it was.
#[tokio::test]
async fn shapes_are_checked_before_they_are_stored() -> TestResult {
    let app = test_app()?;
    let shapes_uri = "/api/v1/repositories/nrese/shapes";
    let broken = format!(
        "{PREFIXES}ex:S a sh:NodeShape ; sh:targetClass ex:C ;
           sh:property [ sh:path ex:p ; sh:minCount \"many\" ] ."
    );
    let turtle = [("content-type", "text/turtle")];
    let response = send(&app, Method::PUT, shapes_uri, &turtle, broken.clone()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = body_text(response).await?;
    assert!(text.contains("minCount"), "{text}");
    // Nothing was stored.
    let response = send(&app, Method::GET, shapes_uri, &[], Body::empty()).await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let good = format!("{PREFIXES}{SHAPES}");
    let response = send(&app, Method::PUT, shapes_uri, &turtle, good).await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = send(
        &app,
        Method::GET,
        shapes_uri,
        &[("accept", "text/turtle")],
        Body::empty(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body_text(response).await?.contains("PersonShape"));

    // Through SPARQL too (the SHACL gate is off): the update is refused, the shapes stay.
    let update = format!(
        "PREFIX ex: <http://example.com/> PREFIX sh: <http://www.w3.org/ns/shacl#>
         INSERT DATA {{ GRAPH <{SHAPES_GRAPH}> {{ ex:PersonShape sh:minCount \"many\" }} }}"
    );
    let response = send(
        &app,
        Method::POST,
        "/dataset/update",
        &[("content-type", "application/sparql-update")],
        update,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = send(&app, Method::DELETE, shapes_uri, &[], Body::empty()).await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    Ok(())
}

/// A commit the SHACL gate rejects is answered as a SHACL rejection, not as the reasoner's:
/// a client that branches on the problem's type tells it from an inconsistency.
#[tokio::test]
async fn a_commit_the_shacl_gate_rejects_is_a_shacl_reject() -> TestResult {
    let config = StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        ..StoreConfig::default()
    };
    let app =
        test_app_with_store_config(config, PolicyConfig::default(), ReasonerConfig::default())?;
    let shapes = format!("{PREFIXES}{SHAPES}");
    let shapes_uri = "/api/v1/repositories/nrese/shapes";
    let turtle = [("content-type", "text/turtle")];
    let response = send(&app, Method::PUT, shapes_uri, &turtle, shapes).await?;
    assert_eq!(response.status(), StatusCode::CREATED);

    let response = send(
        &app,
        Method::POST,
        "/dataset/update",
        &[("content-type", "application/sparql-update")],
        "INSERT DATA { <http://example.com/bob> a <http://example.com/Person> }",
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(
        problem["type"], "https://nrese.dev/problems/shacl-reject",
        "{problem}"
    );
    assert_eq!(problem["title"], "SHACL Reject", "{problem}");
    Ok(())
}

/// SHACL-SPARQL constraints with messages (SHACL 1.0 §5.3.2): one whose `sh:message` names
/// the solution's `?name`, one whose query binds `?message`. Every person needs a full name.
const SPARQL_SHAPES: &str = "ex:FullName a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:sparql [ sh:message \"{?name} is not a full name\" ;
    sh:select '''SELECT $this ?name WHERE {
      $this <http://example.com/name> ?name . FILTER (!CONTAINS(?name, \" \")) }''' ] .
ex:Surname a sh:NodeShape ; sh:targetClass ex:Person ;
  sh:sparql [ sh:message \"never shown\" ;
    sh:select '''SELECT $this ?message WHERE {
      $this <http://example.com/name> ?name . FILTER (!CONTAINS(?name, \" \"))
      BIND (CONCAT(\"add a surname to \", ?name) AS ?message) }''' ] .";

/// The report of `GET /dataset/shacl` carries a SHACL-SPARQL result's message as §5.3.2 gives
/// it: the constraint's `sh:message` with the solution's value filled in, and a message the
/// query binds in place of the constraint's.
#[tokio::test]
async fn the_report_carries_sparql_constraint_messages() -> TestResult {
    let app = test_app()?;
    put(&app, SHAPES_GRAPH, SPARQL_SHAPES).await?;
    put(
        &app,
        "http://example.com/data",
        "ex:bob a ex:Person ; ex:name \"Bob\" .",
    )
    .await?;
    let report = report(&app, "/dataset/shacl").await?;
    // Each result's own messages, by its source shape: one result per shape.
    let mut messages: Vec<(String, Vec<String>)> = report["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|result| {
            let shape = result["sourceShape"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let messages = result["resultMessage"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|message| message.as_str().map(str::to_owned))
                .collect();
            (shape, messages)
        })
        .collect();
    messages.sort();
    assert_eq!(
        messages,
        [
            (
                "http://example.com/FullName".to_owned(),
                vec!["Bob is not a full name".to_owned()]
            ),
            (
                "http://example.com/Surname".to_owned(),
                vec!["add a surname to Bob".to_owned()]
            )
        ],
        "{report}"
    );
    Ok(())
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): a refused commit carries the filled
/// SHACL-SPARQL message and names its shape and component. The detail repeats the message.
#[tokio::test]
async fn a_shacl_reject_names_the_result_s_message() -> TestResult {
    let config = StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        ..StoreConfig::default()
    };
    let app =
        test_app_with_store_config(config, PolicyConfig::default(), ReasonerConfig::default())?;
    let only_filled = "ex:FullName a sh:NodeShape ; sh:targetClass ex:Person ;
      sh:sparql [ sh:message \"{?name} is not a full name\" ;
        sh:select '''SELECT $this ?name WHERE {
          $this <http://example.com/name> ?name . FILTER (!CONTAINS(?name, \" \")) }''' ] .";
    let shapes = format!("{PREFIXES}{only_filled}");
    let turtle = [("content-type", "text/turtle")];
    let response = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/nrese/shapes",
        &turtle,
        shapes,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = send(
        &app,
        Method::POST,
        "/dataset/update",
        &[("content-type", "application/sparql-update")],
        "INSERT DATA { <http://example.com/bob> a <http://example.com/Person> ;
           <http://example.com/name> \"Bob\" }",
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let result = &problem["shacl"]["results"][0];
    assert_eq!(
        (
            &result["resultMessage"],
            &result["sourceShape"],
            &result["sourceConstraintComponent"],
        ),
        (
            &serde_json::json!(["Bob is not a full name"]),
            &serde_json::json!("http://example.com/FullName"),
            &serde_json::json!("http://www.w3.org/ns/shacl#SPARQLConstraintComponent"),
        ),
        "{problem}"
    );
    assert_eq!(
        problem["type"], "https://nrese.dev/problems/shacl-reject",
        "{problem}"
    );
    let detail = problem["detail"].as_str().expect("a detail");
    assert!(
        detail.contains("message \"Bob is not a full name\""),
        "{detail}"
    );
    Ok(())
}

/// A refusal lists a result's messages by their text, not by the order the store happened to
/// learn the literals in, which other graphs decide: here the data's "zz" is learnt before the
/// shape's "aa", and the detail still lists "aa" first.
#[tokio::test]
async fn a_shacl_reject_lists_messages_by_their_text() -> TestResult {
    let config = StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        ..StoreConfig::default()
    };
    let app =
        test_app_with_store_config(config, PolicyConfig::default(), ReasonerConfig::default())?;
    put(&app, "http://example.com/other", "ex:x ex:note \"zz\" .").await?;
    let shapes = format!(
        "{PREFIXES}ex:Named a sh:NodeShape ; sh:targetClass ex:Person ;
           sh:property [ sh:path ex:name ; sh:minCount 1 ; sh:message \"zz\" , \"aa\" ] ."
    );
    let turtle = [("content-type", "text/turtle")];
    let response = send(
        &app,
        Method::PUT,
        "/api/v1/repositories/nrese/shapes",
        &turtle,
        shapes,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let response = send(
        &app,
        Method::POST,
        "/dataset/update",
        &[("content-type", "application/sparql-update")],
        "INSERT DATA { <http://example.com/bob> a <http://example.com/Person> }",
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let detail = problem["detail"].as_str().expect("a detail");
    assert!(detail.contains("message \"aa\", \"zz\""), "{detail}");
    Ok(())
}

/// The SHACL gate's state as the repository's info gives it.
async fn gate_state(app: &axum::Router) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let info = report(app, "/dataset/info").await?;
    Ok(info["shacl"].clone())
}

/// The info names an enforcing gate, the least severity it refuses, and the shapes it
/// checks against: their number, nested ones included, as a validation counts them.
#[tokio::test]
async fn the_info_names_the_enforcing_gate_and_its_shapes() -> TestResult {
    let config = StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Warning),
        ..StoreConfig::default()
    };
    let app =
        test_app_with_store_config(config, PolicyConfig::default(), ReasonerConfig::default())?;
    put(&app, SHAPES_GRAPH, SHAPES).await?;
    let gate = gate_state(&app).await?;
    assert_eq!(
        gate["shapes"], 2,
        "the node shape and its property shape: {gate}"
    );
    assert_eq!(gate["vacuous"], false, "{gate}");
    assert_eq!(gate["gate"], "enforce", "{gate}");
    assert_eq!(gate["severity"], "warning", "{gate}");
    Ok(())
}

/// With no shapes stored, the info says the gate checks nothing (0 shapes, `vacuous`: an
/// enforcing gate then accepts every write, docs/limits.md), and names the gate: `off` has
/// no severity.
#[tokio::test]
async fn without_shapes_the_info_says_the_gate_checks_nothing() -> TestResult {
    for (gate, name, severity) in [
        (ShaclGate::Off, "off", serde_json::Value::Null),
        (
            ShaclGate::Enforce(GateSeverity::Violation),
            "enforce",
            "violation".into(),
        ),
    ] {
        let config = StoreConfig {
            shacl_gate: gate,
            ..StoreConfig::default()
        };
        let app =
            test_app_with_store_config(config, PolicyConfig::default(), ReasonerConfig::default())?;
        let state = gate_state(&app).await?;
        assert_eq!(state["shapes"], 0, "{name}: {state}");
        assert_eq!(state["vacuous"], true, "{name}: {state}");
        assert_eq!(state["gate"], name, "{state}");
        assert_eq!(state["severity"], severity, "{name}: {state}");
    }
    Ok(())
}

/// A shapes graph with no shape but an `sh:entailment` isn't vacuous: every validation
/// against it fails (SHACL §1.5: no entailment regime is supported), as the gate treats it.
#[tokio::test]
async fn an_entailment_alone_is_counted_and_not_vacuous() -> TestResult {
    let app = test_app()?;
    put(
        &app,
        SHAPES_GRAPH,
        "<http://example.com/shapes> sh:entailment <http://www.w3.org/ns/entailment/RDFS> .",
    )
    .await?;
    let gate = gate_state(&app).await?;
    assert_eq!(gate["vacuous"], false, "{gate}");
    assert_eq!(gate["shapes"], 0, "{gate}");
    Ok(())
}

/// The shapes are compiled when the shapes graph changes (the owner's ruling): a commit of
/// data keeps the revision they were compiled at; one that adds a shape counts it, at its
/// own revision.
#[tokio::test]
async fn the_shapes_are_counted_again_when_the_shapes_graph_changes() -> TestResult {
    let app = test_app()?;
    put(&app, SHAPES_GRAPH, SHAPES).await?;
    let gate = gate_state(&app).await?;
    assert_eq!(gate["shapes"], 2, "{gate}");
    let compiled = gate["revision"].as_u64().expect("a revision");

    put(
        &app,
        "http://example.com/people",
        "ex:ada a ex:Person ; ex:name \"Ada\" .",
    )
    .await?;
    let info = report(&app, "/dataset/info").await?;
    assert!(
        info["revision"].as_u64().is_some_and(|now| now > compiled),
        "the data's commit is a later revision: {info}"
    );
    assert_eq!(info["shacl"]["revision"], compiled, "{info}");
    assert_eq!(info["shacl"]["shapes"], 2, "{info}");

    let more = format!(
        "{SHAPES}\nex:Named a sh:NodeShape ; sh:targetClass ex:Person ; sh:nodeKind sh:IRI ."
    );
    put(&app, SHAPES_GRAPH, &more).await?;
    let after = report(&app, "/dataset/info").await?;
    assert_eq!(after["shacl"]["shapes"], 3, "{after}");
    let written = info["revision"].as_u64().expect("the data revision") + 1;
    assert_eq!(after["revision"], written, "{after}");
    assert_eq!(after["shacl"]["revision"], written, "{after}");
    Ok(())
}

/// A bulk load passes no commit gate, so it can store shapes that don't compile
/// (docs/limits.md): the info then counts nothing, null and never 0, and says why. Shapes
/// stored in their place are counted again.
#[tokio::test]
async fn shapes_that_dont_compile_are_not_counted() -> TestResult {
    let app = test_app()?;
    let uri = format!(
        "/api/v1/repositories/nrese/import?graph={}",
        encode(SHAPES_GRAPH)
    );
    let unreadable = format!(
        "{PREFIXES}ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:property [ sh:path \"not a path\" ] ."
    );
    let turtle = [("content-type", "text/turtle")];
    let response = send(&app, Method::POST, &uri, &turtle, unreadable).await?;
    let status = response.status();
    assert_eq!(status, StatusCode::OK, "{}", body_text(response).await?);

    let gate = gate_state(&app).await?;
    assert_eq!(gate.get("shapes"), Some(&serde_json::Value::Null), "{gate}");
    assert_eq!(
        gate.get("vacuous"),
        Some(&serde_json::Value::Null),
        "{gate}"
    );
    assert!(
        gate["not_counted"]
            .as_str()
            .is_some_and(|why| why.contains("don't compile") && why.contains("sh:path")),
        "{gate}"
    );

    put(&app, SHAPES_GRAPH, SHAPES).await?;
    let gate = gate_state(&app).await?;
    assert_eq!(gate["shapes"], 2, "{gate}");
    assert_eq!(gate.get("not_counted"), None, "{gate}");
    Ok(())
}

/// The configuration of a server binary on `dir`'s data directory with its SHACL gate set
/// to `enforce` ([`configure`]).
fn enforcing(dir: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let data = dir.join("data");
    std::fs::create_dir_all(&data)?;
    let file = configure(dir, &data)?;
    let mut text = std::fs::read_to_string(&file)?;
    text.push_str("[shacl]\ngate = \"enforce\"\n");
    std::fs::write(&file, text)?;
    Ok(file)
}

/// At its start, a server warns when its enforcing gate checks nothing: a shapes graph that
/// holds only a label (metadata) compiles to no shape, so every write passes the gate.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_warns_when_the_shapes_graph_holds_no_shape() -> TestResult {
    let dir = tempfile::tempdir()?;
    let config = enforcing(dir.path())?;
    let server = Server::start(&config).await?;
    let label = format!(
        "INSERT DATA {{ GRAPH <{SHAPES_GRAPH}> {{ <http://example.com/shapes> \
         <http://www.w3.org/2000/01/rdf-schema#label> \"the shapes\" }} }}"
    );
    server.update("nrese", &label).await?;
    drop(server);

    let server = Server::start(&config).await?;
    let output = server.output();
    assert!(
        output.lines().any(|line| line.contains("WARN")
            && line.contains("SHACL gate: no shapes are compiled from the shapes graph")),
        "{output}"
    );
    Ok(())
}

/// After a restart on the same data, the info counts the shapes stored before it, and the
/// start doesn't warn.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_counts_the_stored_shapes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let config = enforcing(dir.path())?;
    let server = Server::start(&config).await?;
    let shapes = format!(
        "PREFIX ex: <http://example.com/> PREFIX sh: <http://www.w3.org/ns/shacl#>
         INSERT DATA {{ GRAPH <{SHAPES_GRAPH}> {{ ex:PersonShape a sh:NodeShape ;
           sh:targetClass ex:Person ; sh:property [ sh:path ex:name ; sh:minCount 1 ] }} }}"
    );
    server.update("nrese", &shapes).await?;
    drop(server);

    let server = Server::start(&config).await?;
    let info: serde_json::Value = serde_json::from_str(&server.get("/dataset/info").await?)?;
    assert_eq!(info["shacl"]["shapes"], 2, "{info}");
    assert_eq!(info["shacl"]["vacuous"], false, "{info}");
    let output = server.output();
    assert!(!output.contains("SHACL gate: no shapes"), "{output}");
    Ok(())
}

/// Spec (docs/ops/http-api.md): malformed stored shapes cause an enforcing gate to
/// warn at restart and refuse data writes with 409 until the shapes are repaired.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_with_malformed_shapes_warns_and_refuses_writes_until_repair() -> TestResult {
    let dir = tempfile::tempdir()?;
    let config = enforcing(dir.path())?;
    let file = dir.path().join("malformed.ttl");
    std::fs::write(
        &file,
        format!(
            "{PREFIXES}ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:property [ sh:path \"bad\" ] ."
        ),
    )?;
    {
        let store = nrese_store::StoreService::new(StoreConfig::on_disk(dir.path().join("data")))?;
        store.bulk_load(&nrese_store::BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: nrese_store::GraphTarget::NamedGraph(SHAPES_GRAPH.to_owned()),
            invalid: None,
        })?;
    }

    let server = Server::start(&config).await?;
    let info: serde_json::Value = serde_json::from_str(&server.get("/dataset/info").await?)?;
    assert_eq!(info["shacl"].get("shapes"), Some(&serde_json::Value::Null));
    let write = "INSERT DATA { <http://example.com/a> a <http://example.com/Person> }";
    assert_eq!(
        server.update_status("nrese", write).await?,
        StatusCode::CONFLICT
    );
    let output = server.output();
    assert!(
        output.lines().any(|line| line.contains("WARN")
            && line.contains("SHACL gate: the stored shapes don't compile")),
        "{output}"
    );

    let repair = format!("CLEAR GRAPH <{SHAPES_GRAPH}>");
    server.update("nrese", &repair).await?;
    let info: serde_json::Value = serde_json::from_str(&server.get("/dataset/info").await?)?;
    assert_eq!(info["shacl"]["shapes"], 0, "{info}");
    assert_eq!(info["shacl"]["vacuous"], true, "{info}");
    server.update("nrese", write).await?;
    Ok(())
}

/// Spec (docs/ops/http-api.md, the import): `shapes_problem` says why the stored shapes don't
/// compile, in the words of the info, whether the import waits or runs as a job: after an import
/// that stores such shapes, and after one of data into a repository that holds them already. It is
/// absent without shapes, with shapes that compile, and once the shapes graph is cleared; until
/// then an enforcing gate refuses data writes with 409.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_import_says_where_the_stored_shapes_dont_compile() -> TestResult {
    const REPOSITORY: &str = "/api/v1/repositories/nrese";
    let turtle = ("content-type", "text/turtle");
    let shapes = format!("graph={}", encode(SHAPES_GRAPH));
    let write = "INSERT DATA { <http://example.com/x> <http://example.com/p> 1 }";
    let mut wrong = Vec::new();
    for job in [false, true] {
        let app = test_app_with_store_config(
            StoreConfig {
                shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
                ..StoreConfig::in_memory()
            },
            PolicyConfig::default(),
            ReasonerConfig::default(),
        )?;
        let import = async |graph: &str, body: &str| -> Result<_, Box<dyn std::error::Error>> {
            let uri = format!("{REPOSITORY}/import?async={job}&{graph}");
            let body = format!("{PREFIXES}{body}");
            let response = send(&app, Method::POST, &uri, &[turtle], body).await?;
            let answer: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
            let report = match answer["path"].as_str() {
                Some(path) => crate::engine_api_tests::finished(&app, path).await["report"].clone(),
                None => answer,
            };
            assert!(report["parsed"].is_number(), "{report}");
            let path = "/api/v1/repositories/{id}/import";
            assert!(body_is_as_described("post", path, &report), "{report}");
            Ok(report.get("shapes_problem").cloned())
        };
        let update = async || -> Result<_, Box<dyn std::error::Error>> {
            let update = [("content-type", "application/sparql-update")];
            let uri = "/dataset/update";
            Ok(send(&app, Method::POST, uri, &update, write)
                .await?
                .status())
        };
        let broken = "ex:Broken a sh:NodeShape ; sh:property [ sh:path \"bad\" ] .";
        for (what, graph, body, named) in [
            ("no shapes", "", "ex:a ex:p 1 .", false),
            ("shapes that compile", shapes.as_str(), SHAPES, false),
            ("a shape that doesn't", shapes.as_str(), broken, true),
            ("data beside it", "", "ex:b ex:p 2 .", true),
        ] {
            let told = import(graph, body).await?;
            let info = send(&app, Method::GET, "/dataset/info", &[], "").await?;
            let info: serde_json::Value = serde_json::from_str(&body_text(info).await?)?;
            let why = info["shacl"].get("not_counted").cloned();
            assert_eq!(why.is_some(), named, "the setup, {what}: {info}");
            if told != why {
                wrong.push(format!("{what}, job {job}: {told:?}, not {why:?}"));
            }
        }
        assert_eq!(update().await?, StatusCode::CONFLICT);
        let cleared = format!("{REPOSITORY}/shapes");
        let response = send(&app, Method::DELETE, &cleared, &[], "").await?;
        assert!(response.status().is_success(), "{}", response.status());
        assert!(
            update().await?.is_success(),
            "a write after the shapes went"
        );
        assert_eq!(import("", "ex:c ex:p 3 .").await?, None, "cleared");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
