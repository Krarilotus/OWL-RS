//! The DL consistency `/dataset/info` tells under `owl2-dl`. A write that changes nothing
//! publishes no version, and its check of the data is that version's verdict, as v1.5.0
//! told it; a version nothing has checked is told `unknown`, and a refused write tells
//! nothing.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_server::policy::PolicyConfig;
use nrese_store::{
    MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig,
    StoreService,
};
use tower::util::ServiceExt;

use crate::support::{body_text, dataset_info_text, store_dir, test_app_with_store_config};

const EX_A_C: &str = "INSERT DATA { <http://example.com/a> a <http://example.com/C> }";

fn dl() -> ReasonerConfig {
    ReasonerConfig::for_mode(ReasoningMode::Owl2Dl)
}

fn app(config: StoreConfig) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_store_config(config, PolicyConfig::default(), dl())
}

/// The DL consistency `/dataset/info` tells.
async fn told(app: &axum::Router) -> Result<String, Box<dyn std::error::Error>> {
    let json: serde_json::Value = serde_json::from_str(&dataset_info_text(app.clone()).await?)?;
    Ok(json["dl"]["consistency"]
        .as_str()
        .unwrap_or("absent")
        .to_owned())
}

async fn post(
    app: &axum::Router,
    uri: &str,
    media: &str,
    body: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let request = Request::builder()
        .uri(uri)
        .method(Method::POST)
        .header("content-type", media)
        .body(Body::from(body.to_owned()))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    body_text(response).await?;
    Ok(status)
}

async fn update(app: &axum::Router, text: &str) -> Result<StatusCode, Box<dyn std::error::Error>> {
    post(app, "/dataset/update", "application/sparql-update", text).await
}

/// A store at `dir` with `update` committed under `owl2-dl`, closed again.
fn written(dir: &std::path::Path, update: &str) -> Result<(), Box<dyn std::error::Error>> {
    let store = std::sync::Arc::new(StoreService::new(StoreConfig::on_disk(dir))?);
    let pipeline = MutationPipeline::new(store, std::sync::Arc::new(ReasonerService::new(dl())));
    let command = MutationCommand::Update(SparqlUpdateRequest::new(update));
    pipeline.apply(command, &Requester::all(), &MutationTicket::new())?;
    Ok(())
}

/// An empty update is checked: the empty data is consistent, and a fresh store tells it, as
/// v1.5.0 did.
#[tokio::test]
async fn an_empty_update_on_a_fresh_store_tells_its_check() -> Result<(), Box<dyn std::error::Error>>
{
    let app = app(StoreConfig::in_memory())?;
    assert_eq!(told(&app).await?, "unknown", "nothing checked yet");
    let status = update(&app, "INSERT DATA { }").await?;
    assert!(status.is_success(), "{status}");
    assert_eq!(told(&app).await?, "consistent");
    Ok(())
}

/// A load that brings no statement is checked like an empty update: a fresh store tells
/// `consistent` after it, as v1.5.0 did.
#[tokio::test]
async fn a_load_with_no_statement_on_a_fresh_store_tells_its_check()
-> Result<(), Box<dyn std::error::Error>> {
    let app = app(StoreConfig::in_memory())?;
    assert_eq!(told(&app).await?, "unknown", "nothing checked yet");
    let turtle = "@prefix ex: <http://example.com/> .";
    let status = post(&app, "/dataset/data?default", "text/turtle", turtle).await?;
    assert!(status.is_success(), "{status}");
    assert_eq!(told(&app).await?, "consistent");
    Ok(())
}

/// A store with data after a restart is told `unknown` until something checks it; a write
/// that changes nothing then tells its check.
#[tokio::test]
async fn a_write_that_changes_nothing_on_a_reopened_store_tells_its_check()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = store_dir()?;
    written(dir.path(), EX_A_C)?;
    let app = app(StoreConfig::on_disk(dir.path()))?;
    assert_eq!(
        told(&app).await?,
        "unknown",
        "after a restart, before any read or write"
    );
    assert!(update(&app, EX_A_C).await?.is_success());
    assert_eq!(told(&app).await?, "consistent");
    Ok(())
}

/// A refused write publishes nothing and tells nothing about the version it was refused on.
#[tokio::test]
async fn a_refused_write_tells_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let app = app(StoreConfig::in_memory())?;
    let clash = "PREFIX owl: <http://www.w3.org/2002/07/owl#> INSERT DATA { \
                 <http://example.com/C> owl:disjointWith <http://example.com/D> . \
                 <http://example.com/a> a <http://example.com/C>, <http://example.com/D> }";
    let status = update(&app, clash).await?;
    assert!(status.is_client_error(), "{status}");
    assert_eq!(told(&app).await?, "unknown");
    Ok(())
}
