//! Why a statement holds, asked for its justifications (`GET …/explain` with
//! `justifications=…`), under `owl2-dl` above all: in every mode a statement that holds is told so, whoever derives it, and
//! `complete` is told only where nothing can be missing.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::{DlConfig, StoreConfig};
use serde_json::Value;
use tower::util::ServiceExt;

use crate::support::{body_is_as_described, body_text, test_app_with_store_config};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const MODES: [&str; 5] = ["one", "core", "union", "top-k&k=2", "all"];
/// `:w` is a `:D` only as a `:B` or a `:C`, which no rule reads; `:x` is one that way too, and as
/// an `:A`, which the rules read.
const DATA: &str = ":B rdfs:subClassOf :D . :C rdfs:subClassOf :D . \
     :w a [ owl:unionOf ( :B :C ) ] . :x a [ owl:unionOf ( :B :C ) ] . \
     :x a :A . :A rdfs:subClassOf :D . :E rdfs:subClassOf :F .";

async fn send(app: &Router, request: Request<Body>) -> TestResult<(StatusCode, String, String)> {
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let header = response.headers().get("nrese-completeness");
    let header = header.map_or(Ok(""), |value| value.to_str())?.to_owned();
    Ok((status, header, body_text(response).await?))
}

async fn update(app: &Router, operation: &str) -> TestResult {
    let prefixes = "PREFIX : <http://example.com/> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
                    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>";
    let request = Request::post("/dataset/update")
        .header("content-type", "application/sparql-update")
        .body(Body::from(format!("{prefixes} {operation}")))?;
    let (status, _, text) = send(app, request).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    Ok(())
}

async fn dl_app(dl: DlConfig) -> TestResult<Router> {
    let config = StoreConfig {
        dl,
        ..StoreConfig::in_memory()
    };
    let rules = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl);
    let app = test_app_with_store_config(config, PolicyConfig::default(), rules)?;
    update(&app, &format!("INSERT DATA {{ {DATA} }}")).await?;
    Ok(app)
}

/// Why `subject` is a `class`, asked with `justifications=mode` (`None`: without): the status,
/// NRESE-Completeness and the body, which has the described form where it is an answer.
async fn explain(
    app: &Router,
    (subject, class): (&str, &str),
    mode: Option<&str>,
) -> TestResult<(StatusCode, String, Value)> {
    let terms = serde_urlencoded::to_string([
        ("subj", format!("<http://example.com/{subject}>")),
        (
            "pred",
            "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_owned(),
        ),
        ("obj", format!("<http://example.com/{class}>")),
    ])?;
    let mode = mode.map_or(String::new(), |mode| format!("&justifications={mode}"));
    let uri = format!("/api/v1/repositories/nrese/explain?{terms}{mode}");
    let (status, header, text) = send(app, Request::get(uri).body(Body::empty())?).await?;
    let body: Value = serde_json::from_str(&text)?;
    if status == StatusCode::OK {
        let route = "/api/v1/repositories/{id}/explain";
        assert!(body_is_as_described("get", route, &body), "{text}");
    }
    Ok((status, header, body))
}

/// How NRESE-Completeness starts for `mode` under `owl2-dl`, by whom `one` is answered: a list
/// may lack a justification, and a core or a union may name a statement too many.
fn claimed(mode: &str, one: &'static str) -> &'static str {
    match mode {
        "one" => one,
        "core" | "union" => "unsound; regime=owl2-dl;",
        _ => "sound-only; regime=owl2-dl;",
    }
}

/// Spec (docs/ops/http-api.md, `GET …/repositories/{id}/explain`: 404 only where the statement
/// doesn't hold): a statement only OWL 2 DL derives is answered in every mode with the engines'
/// justification. `one` is then the whole answer. The other modes ask about every justification,
/// and one is known: they aren't `complete`, and list nothing under their own names.
#[tokio::test]
async fn a_statement_only_owl2_dl_derives_is_justified_in_every_mode() -> TestResult {
    let app = dl_app(DlConfig::default()).await?;
    let mut wrong = Vec::new();
    for mode in MODES {
        let (status, header, body) = explain(&app, ("w", "D"), Some(mode)).await?;
        let axioms = body["owl2_dl"]["axioms"].as_array().map(Vec::len);
        let listed = body.get("statements").or(body.get("justifications"));
        if status != StatusCode::OK
            || axioms != Some(3)
            || body["complete"] != (mode == "one")
            || !header.starts_with(claimed(mode, "complete; regime=owl2-dl"))
            || listed.is_some()
        {
            wrong.push(format!("{mode}: {status}, {header:?}, {body}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/design/owl2-dl.md §10: `core` is the intersection of all justifications): where
/// the rules derive a statement, OWL 2 DL may have justifications they don't know, so no mode
/// but `one` is `complete`, and `core` isn't sound. Here it has one: without the two statements
/// of the rules' only justification, `:x a :D` still holds, so neither is in the core.
#[tokio::test]
async fn the_rules_justifications_are_not_told_to_be_all_under_owl2_dl() -> TestResult {
    let app = dl_app(DlConfig::default()).await?;
    let mut wrong = Vec::new();
    for mode in MODES {
        let (status, header, body) = explain(&app, ("x", "D"), Some(mode)).await?;
        let set = match body.get("statements") {
            Some(statements) => statements,
            None => &body["justifications"][0],
        };
        if status != StatusCode::OK
            || set.as_array().map(Vec::len) != Some(2)
            || body["complete"] != (mode == "one")
            || !header.starts_with(claimed(mode, "complete; regime=owl2-rl"))
            || body.get("owl2_dl").is_some()
        {
            wrong.push(format!("{mode}: {status}, {header:?}, {body}"));
        }
    }
    update(&app, "DELETE DATA { :x a :A . :A rdfs:subClassOf :D }").await?;
    let (status, _, body) = explain(&app, ("x", "D"), None).await?;
    assert_eq!(status, StatusCode::OK, "it holds without them: {body}");
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (docs/ops/http-api.md, the same route: `union` is `unsound` under `owl2-dl`): the rules
/// need both statements for `:x a :T`; every individual is an owl:Thing, so OWL 2 DL needs the
/// second alone, and the first is in none of its justifications.
#[tokio::test]
async fn a_union_with_a_statement_owl2_dl_does_without_is_not_told_to_be_sound() -> TestResult {
    let app = dl_app(DlConfig::default()).await?;
    update(
        &app,
        "INSERT DATA { :x a owl:Thing . owl:Thing rdfs:subClassOf :T }",
    )
    .await?;
    let (status, header, body) = explain(&app, ("x", "T"), Some("union")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let named = body["statements"].as_array().map(Vec::len);
    assert_eq!(named, Some(2), "the rules' union: {body}");
    assert!(header.starts_with("unsound; regime=owl2-dl;"), "{header}");
    update(&app, "DELETE DATA { :x a owl:Thing }").await?;
    let (status, _, body) = explain(&app, ("x", "T"), None).await?;
    assert_eq!(status, StatusCode::OK, "it holds without the first: {body}");
    Ok(())
}

/// Spec (docs/design/owl2-dl.md §10, as above; docs/ops/http-api.md: `core` is `unsound` where a
/// limit cut the search): `:x` is a `:D` in 300 ways that share `:x a :K`, and in 300 that share
/// `:x :q :y`, so no statement is in every justification. The search keeps 256 ways, all of the
/// one kind or the other, and names what they share: the header must not call that sound.
#[tokio::test]
async fn a_core_of_a_cut_search_is_not_told_to_be_sound() -> TestResult {
    let rules = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl);
    let app = test_app_with_store_config(StoreConfig::in_memory(), PolicyConfig::default(), rules)?;
    let mut data = String::from(":x a :K ; :q :y .\n");
    for i in 0..300 {
        data.push_str(&format!(
            ":K rdfs:subClassOf :C{i} . :C{i} rdfs:subClassOf :D .
             :q rdfs:subPropertyOf :p{i} . :p{i} rdfs:domain :D .\n"
        ));
    }
    update(&app, &format!("INSERT DATA {{ {data} }}")).await?;
    let (status, header, body) = explain(&app, ("x", "D"), Some("core")).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let named = body["statements"].as_array().map(Vec::len);
    assert_eq!(named, Some(1), "the fixture shows a cut core: {body}");
    assert_eq!(body["complete"], false, "{body}");
    assert!(header.starts_with("unsound; regime=owl2-rl;"), "{header}");
    Ok(())
}

/// Spec (docs/ops/http-api.md, the same route; docs/limits.md): "doesn't hold" (404) and
/// "undecided" (422, with the reason) are two answers, in every mode as without one: a statement
/// that doesn't follow, one whose first entailment test a budget stops, and one that names a
/// term the store doesn't hold.
#[tokio::test]
async fn doesnt_hold_and_undecided_are_told_apart_in_every_mode() -> TestResult {
    let app = dl_app(DlConfig::default()).await?;
    let no_test = dl_app(DlConfig {
        explanation_tests: Some(0),
        ..DlConfig::default()
    })
    .await?;
    let cases = [
        (&app, ("x", "E"), StatusCode::NOT_FOUND, ""),
        (
            &no_test,
            ("w", "D"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "dl.explanation_tests",
        ),
        (
            &app,
            ("x", "Nowhere"),
            StatusCode::UNPROCESSABLE_ENTITY,
            "a term the store doesn't hold",
        ),
    ];
    let mut wrong = Vec::new();
    for (app, statement, wanted, reason) in cases {
        for mode in MODES.map(Some).into_iter().chain([None]) {
            let (status, _, body) = explain(app, statement, mode).await?;
            if status != wanted || !body["reasons"].to_string().contains(reason) {
                wrong.push(format!("{statement:?}, {mode:?}: {status}, {body}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
