use axum::body::Body;
use axum::http::{Method, Request};
use nrese_reasoner::{ReasonerConfig, ReasonerService};
use nrese_server::ai::AiSuggestionService;
use nrese_store::{StoreConfig, StoreService};
use tower::util::ServiceExt;

use nrese_server::policy::PolicyConfig;
use nrese_server::{AppState, DeploymentPosture, build_app};

pub mod held_service;

pub fn test_app() -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_settings(PolicyConfig::default(), ReasonerConfig::default())
}

pub fn test_app_with_policy(
    policy: PolicyConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_settings(policy, ReasonerConfig::default())
}

pub fn test_app_with_settings(
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_posture(policy, reasoner_config, DeploymentPosture::OpenWorkbench)
}

pub fn test_app_with_posture(
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
    deployment_posture: DeploymentPosture,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let store = started(StoreService::new(StoreConfig::default())?, &reasoner_config)?;
    let reasoner = ReasonerService::new(reasoner_config);
    let state = AppState::new(
        store,
        reasoner,
        policy,
        AiSuggestionService::disabled(),
        deployment_posture,
    );
    state.mark_ready();
    Ok(build_app(state))
}

pub fn test_app_with_store_config(
    store_config: StoreConfig,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    Ok(build_app(test_state_with_store_config(
        store_config,
        policy,
        reasoner_config,
    )?))
}

/// The state [`test_app_with_store_config`] serves, for a test that reaches the
/// repositories behind the app (`build_app(state.clone())`).
pub fn test_state_with_store_config(
    store_config: StoreConfig,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<AppState, Box<dyn std::error::Error>> {
    let store = started(StoreService::new(store_config)?, &reasoner_config)?;
    Ok(test_state_with_store(store, policy, reasoner_config))
}

/// `store` as the server starts it: the inferred stack materialised for the configured
/// ruleset (its axioms, for an empty store) unless it is current (nrese-server's main).
fn started(
    store: StoreService,
    reasoner_config: &ReasonerConfig,
) -> Result<StoreService, Box<dyn std::error::Error>> {
    if let Some(program) = reasoner_config.materialised_program()
        && !store.reasoning_is_current(&program)
    {
        store.rematerialise(&program)?;
    }
    Ok(store)
}

/// An app serving `store` as it is (already loaded or materialised).
pub fn test_app_with_store(
    store: StoreService,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    Ok(build_app(test_state_with_store(
        store,
        policy,
        reasoner_config,
    )))
}

fn test_state_with_store(
    store: StoreService,
    policy: PolicyConfig,
    reasoner_config: ReasonerConfig,
) -> AppState {
    let reasoner = ReasonerService::new(reasoner_config);
    let state = AppState::new(
        store,
        reasoner,
        policy,
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    );
    state.mark_ready();
    state
}

/// A temporary directory for a store whose test checks what the store reads and answers, not
/// what its device keeps: in memory (`/dev/shm`) where the machine has one, else the system's
/// temporary directory. The store runs the same code either way, its syncs included; in
/// memory they don't wait for a disk, which was most of such a test's time where it opens and
/// commits to many stores, and more of it while other tests load the same disk.
pub fn store_dir() -> std::io::Result<tempfile::TempDir> {
    let memory = std::path::Path::new("/dev/shm");
    if cfg!(target_os = "linux")
        && memory.is_dir()
        && let Ok(dir) = tempfile::Builder::new()
            .prefix("nrese-test-")
            .tempdir_in(memory)
    {
        return Ok(dir);
    }
    tempfile::tempdir()
}

pub fn minimal_fixture_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/ontologies/minimal_services.ttl")
}

pub async fn body_text(
    response: axum::response::Response,
) -> Result<String, Box<dyn std::error::Error>> {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok(String::from_utf8(body.to_vec())?)
}

pub async fn dataset_info_text(app: axum::Router) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/info")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;
    body_text(response).await
}

pub async fn query_text(
    app: axum::Router,
    query: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query")
                .method(Method::POST)
                .header("content-type", "application/sparql-query")
                .body(Body::from(query.to_owned()))?,
        )
        .await?;
    body_text(response).await
}
