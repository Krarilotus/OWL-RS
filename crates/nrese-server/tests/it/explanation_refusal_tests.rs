use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::build_app;
use nrese_store::{StoreConfig, StoreService};
use serde_json::Value;
use tower::util::ServiceExt;

use crate::access_control_tests::{policy_of, token};
use crate::support::test_state_with_store_config;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Response = (StatusCode, HeaderMap, Bytes);

const ADMIN: &[&str] = &["nrese.admin"];
const READER: &[&str] = &["nrese.read", "reader"];
const MODES: [Option<&str>; 6] = [
    None,
    Some("one"),
    Some("top-k"),
    Some("all"),
    Some("core"),
    Some("union"),
];
const PREFIXES: &str = "PREFIX : <urn:fixture:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
                        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const ROUTE: &str = "/api/v1/repositories/nrese/explain";
const TYPE: &str = "https://nrese.dev/problems/explanation-needs-every-graph";
const DETAIL: &str = "an explanation reads every graph, and the requester may read only some";

fn app(mode: ReasoningMode, inferred: &str) -> TestResult<(Router, std::sync::Arc<StoreService>)> {
    configured_app(mode, inferred, StoreConfig::in_memory())
}

fn configured_app(
    mode: ReasoningMode,
    inferred: &str,
    store: StoreConfig,
) -> TestResult<(Router, std::sync::Arc<StoreService>)> {
    let policy = policy_of(&format!(
        r#"default = "deny"
inferred = "{inferred}"
[[role]]
name = "reader"
read = ["urn:graph:visible"]
default_graph = "read"
"#
    ))?;
    let state = test_state_with_store_config(store, policy, ReasonerConfig::for_mode(mode))?;
    let store = state.store();
    Ok((build_app(state), store))
}

async fn request(
    app: &Router,
    roles: &[&str],
    uri: &str,
    body: Option<(&str, &str)>,
) -> TestResult<Response> {
    let mut request = Request::builder()
        .uri(uri)
        .header(
            "accept",
            "application/sparql-results+json, application/json",
        )
        .header("authorization", format!("Bearer {}", token(roles)))
        .header("x-request-id", "statement-explanation");
    let body = match body {
        Some((media, text)) => {
            request = request.method("POST").header("content-type", media);
            Body::from(format!("{PREFIXES}{text}"))
        }
        None => Body::empty(),
    };
    let (parts, body) = app.clone().oneshot(request.body(body)?).await?.into_parts();
    Ok((
        parts.status,
        parts.headers,
        to_bytes(body, usize::MAX).await?,
    ))
}

async fn insert(app: &Router, data: &str) -> TestResult {
    let update = format!("INSERT DATA {{ {data} }}");
    let (status, _, body) = request(
        app,
        ADMIN,
        "/dataset/update",
        Some(("application/sparql-update", &update)),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
    Ok(())
}

fn explain(subject: &str, object: &str, mode: Option<&str>) -> TestResult<String> {
    let terms = serde_urlencoded::to_string([
        ("subj", format!("<{subject}>")),
        ("pred", format!("<{RDF_TYPE}>")),
        ("obj", format!("<{object}>")),
    ])?;
    let mut uri = format!("{ROUTE}?{terms}");
    if let Some(mode) = mode {
        uri.push_str(&format!("&justifications={mode}"));
    }
    if mode == Some("top-k") {
        uri.push_str("&k=2");
    }
    Ok(uri)
}

fn refused(response: &Response) -> bool {
    let (status, headers, body) = response;
    let problem = serde_json::from_slice::<Value>(body).unwrap_or_default();
    *status == StatusCode::FORBIDDEN
        && headers
            .get("content-type")
            .is_some_and(|media| media == "application/problem+json")
        && !headers.contains_key("nrese-completeness")
        && problem["type"] == TYPE
        && problem["title"] == "Explanation needs every graph"
        && problem["detail"] == DETAIL
}

fn capture(label: &str, (status, headers, body): &Response) {
    if std::env::var_os("EXPLANATION_CAPTURE").is_some() {
        let mut headers: Vec<_> = headers
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_bytes()))
            .collect();
        headers.sort_unstable_by_key(|(name, _)| *name);
        println!("EXPLANATION_CONTROL {label} {status} {headers:?} {body:?}");
    }
}

/// Spec: the explanation access rule in docs/limits.md. Across hidden/no-hidden pairs, an
/// admitted restricted request gets the same typed 403 in every mode, independent of what
/// it could infer or whether the goal holds. ASK and whole-reader replies are controls.
#[tokio::test]
async fn explanation_refusal_is_independent_of_unreadable_graphs() -> TestResult {
    let cases = [
        (
            "shared",
            ":x a :A . :A rdfs:subClassOf :C .",
            ":x a :B . :B rdfs:subClassOf :C .",
        ),
        (
            "asserted-hidden",
            ":x a :A . :A rdfs:subClassOf :C .",
            ":x a :C .",
        ),
        ("hidden-only", ":A rdfs:subClassOf :C .", ":x a :A ."),
    ];
    let mut wrong = Vec::new();
    for mode in [ReasoningMode::Rdfs, ReasoningMode::Owl2Rl] {
        for inferred in ["supported", "visible", "hidden"] {
            for (case, visible, hidden) in cases {
                let (without, _) = app(mode, inferred)?;
                let (with, _) = app(mode, inferred)?;
                for app in [&without, &with] {
                    insert(app, &format!("GRAPH <urn:graph:visible> {{ {visible} }}")).await?;
                }
                insert(&with, &format!("GRAPH <urn:graph:hidden> {{ {hidden} }}")).await?;
                let label = format!("{}/{inferred}/{case}", mode.as_str());
                for (presence, app) in [("without", &without), ("with", &with)] {
                    for (reader, roles) in [("restricted", READER), ("unrestricted", ADMIN)] {
                        let response = request(
                            app,
                            roles,
                            "/dataset/query",
                            Some(("application/sparql-query", "ASK { :x a :C }")),
                        )
                        .await?;
                        assert_eq!(response.0, StatusCode::OK, "{label}/{presence}/{reader}");
                        capture(&format!("{label}/{presence}/{reader}/ask"), &response);
                    }
                }
                pair(
                    &without,
                    &with,
                    &label,
                    "urn:fixture:x",
                    "urn:fixture:C",
                    &mut wrong,
                )
                .await?;
            }
        }
    }
    println!(
        "EXPLANATION_ROWS 144 supported/visible; 72 hidden-inference; 216 unrestricted; 72 ASK"
    );
    assert!(
        wrong.is_empty(),
        "{} failures:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    Ok(())
}

async fn pair(
    without: &Router,
    with: &Router,
    label: &str,
    subject: &str,
    object: &str,
    wrong: &mut Vec<String>,
) -> TestResult {
    for mode in MODES {
        let uri = explain(subject, object, mode)?;
        let label = format!("{label}/{}", mode.unwrap_or("plain"));
        let before = request(without, READER, &uri, None).await?;
        let after = request(with, READER, &uri, None).await?;
        for (presence, app, response) in [("without", without, &before), ("with", with, &after)] {
            let control = request(app, ADMIN, &uri, None).await?;
            capture(&format!("{label}/{presence}/unrestricted"), &control);
            if !refused(response) {
                wrong.push(format!(
                    "{label}/{presence}: expected typed 403, got {response:?}"
                ));
            }
        }
        if before != after {
            wrong.push(format!("{label}: status, headers or body differed"));
        }
    }
    Ok(())
}

/// Spec: even a built-in axiom or a statement that takes the DL fallback is refused at grant
/// resolution. The unrestricted DL control returns its exact justification.
#[tokio::test]
async fn explanation_refusal_covers_seeds_and_dl_fallback() -> TestResult {
    let mut wrong = Vec::new();
    for inferred in ["supported", "visible", "hidden"] {
        let (without, _) = app(ReasoningMode::Owl2Rl, inferred)?;
        let (with, _) = app(ReasoningMode::Owl2Rl, inferred)?;
        insert(&with, "GRAPH <urn:graph:hidden> { owl:Thing a owl:Class }").await?;
        if inferred != "hidden" {
            for app in [&without, &with] {
                assert!(holds(app, "ASK { owl:Thing a owl:Class }").await?);
            }
        }
        pair(
            &without,
            &with,
            inferred,
            "http://www.w3.org/2002/07/owl#Thing",
            "http://www.w3.org/2002/07/owl#Class",
            &mut wrong,
        )
        .await?;
    }
    let (without, _) = app(ReasoningMode::Owl2Dl, "supported")?;
    let (with, _) = app(ReasoningMode::Owl2Dl, "supported")?;
    for app in [&without, &with] {
        insert(
            app,
            ":B rdfs:subClassOf :D . :C rdfs:subClassOf :D . :w a [ owl:unionOf ( :B :C ) ] .",
        )
        .await?;
    }
    insert(&with, "GRAPH <urn:graph:hidden> { :unrelated a :Extra }").await?;
    let uri = explain("urn:fixture:w", "urn:fixture:D", None)?;
    let control = request(&without, ADMIN, &uri, None).await?;
    assert_eq!(control.0, StatusCode::OK, "{control:?}");
    let proof: Value = serde_json::from_slice(&control.2)?;
    assert_eq!(proof["owl2_dl"]["minimal"], true, "{proof}");
    pair(
        &without,
        &with,
        "dl",
        "urn:fixture:w",
        "urn:fixture:D",
        &mut wrong,
    )
    .await?;
    for app in [&without, &with] {
        check_modes(app, "urn:fixture:absent", "urn:fixture:D", &mut wrong).await?;
    }
    assert!(
        wrong.is_empty(),
        "{} failures:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    Ok(())
}

async fn holds(app: &Router, ask: &str) -> TestResult<bool> {
    let (status, _, body) = request(
        app,
        READER,
        "/dataset/query",
        Some(("application/sparql-query", ask)),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body:?}");
    serde_json::from_slice::<Value>(&body)?["boolean"]
        .as_bool()
        .ok_or_else(|| "missing ASK result".into())
}

async fn check_modes(
    app: &Router,
    subject: &str,
    object: &str,
    wrong: &mut Vec<String>,
) -> TestResult {
    for mode in MODES {
        let answer = request(app, READER, &explain(subject, object, mode)?, None).await?;
        if !refused(&answer) {
            wrong.push(format!(
                "{subject} a {object}, {mode:?}: expected typed 403, got {answer:?}"
            ));
        }
    }
    Ok(())
}

/// Spec: the explanation access rule in docs/limits.md. A readable named assertion, a
/// well-supported goal with repeated private premises, and absent goals under equality
/// and cyclic subclass rules all get the same refusal. Their ASK answers still describe
/// the reader's view.
#[tokio::test]
async fn explanation_refusal_applies_regardless_of_visible_membership() -> TestResult {
    let mut wrong = Vec::new();
    let (named, _) = app(ReasoningMode::Owl2Rl, "supported")?;
    insert(&named, "GRAPH <urn:graph:visible> { :x a :C }").await?;
    assert!(holds(&named, "ASK { GRAPH <urn:graph:visible> { :x a :C } }").await?);
    check_modes(&named, "urn:fixture:x", "urn:fixture:C", &mut wrong).await?;
    for mode in [ReasoningMode::Rdfs, ReasoningMode::Owl2Rl] {
        let (copies, _) = app(mode, "supported")?;
        insert(
            &copies,
            ":x :p :y . GRAPH <urn:graph:visible> { :x :p :y . :p rdfs:domain :C }",
        )
        .await?;
        let repeated: String = (0..300)
            .map(|i| format!("GRAPH <urn:graph:copy{i}> {{ :x :p :y }} "))
            .collect();
        insert(&copies, &repeated).await?;
        assert!(holds(&copies, "ASK { :x a :C }").await?);
        check_modes(&copies, "urn:fixture:x", "urn:fixture:C", &mut wrong).await?;
        let (cycle, _) = app(mode, "visible")?;
        insert(&cycle, "GRAPH <urn:graph:visible> { :C rdfs:subClassOf :A . :A rdfs:subClassOf :C } GRAPH <urn:graph:hidden> { :x a :C }").await?;
        for independently_derived in [false, true] {
            if independently_derived {
                insert(
                    &cycle,
                    "GRAPH <urn:graph:visible> { :x a :B . :B rdfs:subClassOf :C }",
                )
                .await?;
            }
            assert_eq!(
                holds(&cycle, "ASK { :x a :C }").await?,
                independently_derived
            );
            check_modes(&cycle, "urn:fixture:x", "urn:fixture:C", &mut wrong).await?;
        }
    }
    for inferred in ["supported", "visible"] {
        let (compact, _) = configured_app(
            ReasoningMode::Owl2Rl,
            inferred,
            StoreConfig {
                equality_compact: true,
                ..StoreConfig::in_memory()
            },
        )?;
        insert(&compact, "GRAPH <urn:graph:visible> { :x a :A . :A rdfs:subClassOf :C } GRAPH <urn:graph:hidden> { :x a :C }").await?;
        assert!(!holds(&compact, "ASK { :x a :C }").await?);
        check_modes(&compact, "urn:fixture:x", "urn:fixture:C", &mut wrong).await?;
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Spec: the admitted grant decides before inference visibility, terms, mode, reasoning
/// availability and proof work. Count actual work at each stage across the blocking task.
#[tokio::test]
async fn explanation_refusal_precedes_parameters_and_work() -> TestResult {
    let (enabled, store) = app(ReasoningMode::Rdfs, "supported")?;
    insert(&enabled, ":x a :A . :A rdfs:subClassOf :C .").await?;
    let (hidden, _) = app(ReasoningMode::Rdfs, "hidden")?;
    let (off, _) = app(ReasoningMode::Disabled, "supported")?;
    let valid = explain("urn:fixture:x", "urn:fixture:C", None)?;
    let malformed = format!("{ROUTE}?subj=invalid");
    let zero = format!("{valid}&justifications=top-k&k=0");
    let unknown = format!("{valid}&justifications=unknown");
    let mut wrong = Vec::new();
    for (app, uri) in [
        (&enabled, &malformed),
        (&enabled, &unknown),
        (&enabled, &zero),
        (&hidden, &malformed),
        (&off, &valid),
    ] {
        let answer = request(app, READER, uri, None).await?;
        if !refused(&answer) {
            wrong.push(format!("{uri}: expected typed 403, got {answer:?}"));
        }
    }
    for mode in MODES {
        let uri = explain("urn:fixture:x", "urn:fixture:C", mode)?;
        let before = store.explanation_work();
        let answer = request(&enabled, READER, &uri, None).await?;
        if !refused(&answer) {
            wrong.push(format!("{mode:?}: expected typed 403, got {answer:?}"));
        }
        let after = store.explanation_work();
        if before != after {
            wrong.push(format!(
                "{mode:?}: explanation did work: {before:?} -> {after:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}
