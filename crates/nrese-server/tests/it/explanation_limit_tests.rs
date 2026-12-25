//! Why a statement holds (`GET …/explain`) when the search for its derivation passes its
//! limits.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use tower::util::ServiceExt;

use crate::support::{body_text, test_app_with_settings};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The fixtures' size.
const LINKS: usize = 4_200;

async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<(&str, String)>,
) -> TestResult<(StatusCode, String)> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ACCEPT, "application/sparql-results+json, */*;q=0.1");
    let body = match body {
        Some((media, text)) => {
            request = request.header(header::CONTENT_TYPE, media);
            Body::from(text)
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(request.body(body)?).await?;
    Ok((response.status(), body_text(response).await?))
}

fn explain(node: usize, class: &str) -> String {
    format!(
        "/api/v1/repositories/nrese/explain?subj=%3Curn%3Achain%3An{node}%3E\
         &pred=%3Chttp%3A%2F%2Fwww.w3.org%2F1999%2F02%2F22-rdf-syntax-ns%23type%3E\
         &obj=%3Curn%3Achain%3A{class}%3E"
    )
}

/// Loads `schema` and data under which `:n0 a class` holds, and checks that it does.
async fn chain_held(app: &axum::Router, schema: &str, class: &str) -> TestResult {
    let mut data = format!(
        "PREFIX : <urn:chain:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA {{ {schema}\n"
    );
    for i in 0..LINKS {
        data.push_str(&format!(":n{i} :next :n{} .\n", i + 1));
    }
    data.push_str(&format!(":n{LINKS} a :{class} }}"));
    let update = Some(("application/sparql-update", data));
    let (status, text) = send(app, Method::POST, "/dataset/update", update).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let ask = format!("ASK {{ <urn:chain:n0> a <urn:chain:{class}> }}");
    let query = Some(("application/sparql-query", ask));
    let (status, text) = send(app, Method::POST, "/dataset/query", query).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("true"), "the statement holds: {text}");
    Ok(())
}

/// The answer must be the incomplete-answer problem with a reason from the rules.
fn assert_incomplete_by_rules(status: StatusCode, text: &str) -> TestResult<serde_json::Value> {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{text}");
    let problem: serde_json::Value = serde_json::from_str(text)?;
    assert_eq!(
        problem["type"], "https://nrese.dev/problems/incomplete-answer",
        "{text}"
    );
    assert!(
        problem["reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|r| r["source"] == "rules")),
        "{text}"
    );
    Ok(problem)
}

/// Spec: docs/ops/http-api.md, `GET …/repositories/{id}/explain`: 404 only where the
/// statement doesn't hold (or reasoning is off); a statement that holds but whose
/// derivation the search doesn't find within its limits is answered 422 with the
/// incomplete-answer problem, its reason from `rules`. A statement whose derivation is
/// within reach is explained in full.
#[tokio::test]
async fn a_held_statement_beyond_the_search_is_an_incomplete_answer() -> TestResult {
    let app = test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
    )?;
    let schema = ":R owl:onProperty :next ; owl:someValuesFrom :R .";
    chain_held(&app, schema, "R").await?;

    let (status, text) = send(&app, Method::GET, &explain(LINKS - 1, "R"), None).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(body["steps"][0]["rule"], "cls-svf1", "{text}");

    let (status, text) = send(&app, Method::GET, &explain(0, "R"), None).await?;
    let problem = assert_incomplete_by_rules(status, &text)?;
    assert_eq!(problem["regime"], "owl2-rl", "{text}");
    Ok(())
}

/// Spec: docs/ops/http-api.md, `GET …/repositories/{id}/explain`, and
/// docs/spec/reasoning-semantics.md, user rules with `owl2-dl`: under `owl2-dl` a statement
/// that holds by a user rule, which OWL 2 DL doesn't read, and whose derivation the search
/// doesn't find within its limits stays the 422 incomplete answer of the rules, never a
/// 404, though OWL 2 DL doesn't entail it.
#[tokio::test]
async fn under_owl2_dl_a_user_rules_statement_beyond_the_search_is_incomplete() -> TestResult {
    let app = test_app_with_settings(
        PolicyConfig::default(),
        ReasonerConfig::for_mode(ReasoningMode::Owl2Dl),
    )?;
    let rules = "@prefix : <urn:chain:> .\n{ ?x :next ?y . ?y a :A . } => { ?x a :A . } .\n";
    let upload = Some(("text/n3", rules.to_owned()));
    let uri = "/api/v1/repositories/nrese/rules?name=chain.n3";
    let (status, text) = send(&app, Method::PUT, uri, upload).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    chain_held(&app, ":next a owl:ObjectProperty . :A a owl:Class .", "A").await?;

    let (status, text) = send(&app, Method::GET, &explain(0, "A"), None).await?;
    assert_incomplete_by_rules(status, &text)?;
    Ok(())
}
