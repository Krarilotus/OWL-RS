use axum::body::to_bytes;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{StoreConfig, StoreService};

use crate::ai::AiSuggestionService;
use crate::http::operator_diagnostics;
use crate::policy::PolicyConfig;
use crate::state::AppState;

/// The reasoning diagnostics of a new, empty store under `mode`.
async fn diagnostics(mode: ReasoningMode) -> String {
    let store = StoreService::new(StoreConfig::default()).expect("store should initialize");
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
    let state = AppState::new(
        store,
        reasoner,
        PolicyConfig::default(),
        AiSuggestionService::disabled(),
        crate::runtime_posture::DeploymentPosture::OpenWorkbench,
    );
    let response = operator_diagnostics::reasoning(state);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body should read");
    String::from_utf8(body.to_vec()).expect("body should be utf-8")
}

#[tokio::test]
async fn reasoning_diagnostics_includes_reject_diagnostics_baseline() {
    let text = diagnostics(ReasoningMode::Owl2Rl).await;
    assert!(text.contains("reject_diagnostics"));
    assert!(text.contains("rule-premises-plus-commit-delta-attribution"));
    assert!(text.contains("owl-equality-reasoning"));
    // The open made the inferences; without reasoning there are none to make.
    assert!(text.contains("\"last_materialisation\":{"), "{text}");
    let text = diagnostics(ReasoningMode::Disabled).await;
    assert!(text.contains("\"last_materialisation\":null"), "{text}");
}
