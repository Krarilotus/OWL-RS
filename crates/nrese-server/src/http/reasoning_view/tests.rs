use axum::body::to_bytes;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{StoreConfig, StoreService};

use crate::ai::AiSuggestionService;
use crate::http::operator_diagnostics;
use crate::policy::PolicyConfig;
use crate::state::AppState;

/// The reasoning diagnostics of a new, empty store under `mode`.
async fn diagnostics(mode: ReasoningMode) -> serde_json::Value {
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
    serde_json::from_slice(&body).expect("body should be JSON")
}

/// Spec: openapi.json, `reasoning`: the ruleset, the last run, consistency, diagnostics; the
/// fields are those the console reads (`ReasoningDiagnostics` in its types.ts), and
/// `last_materialisation` (reasoning-semantics.md). The store is empty and no write has run:
/// its open made the inferences there are without data, and without reasoning made none.
#[tokio::test]
async fn reasoning_diagnostics_includes_reject_diagnostics_baseline() {
    let json = diagnostics(ReasoningMode::Owl2Rl).await;

    assert_eq!(json["mode"], "owl2-rl", "{json}");
    let capabilities = json["capabilities"].as_array().expect("capabilities");
    let equality = capabilities
        .iter()
        .find(|capability| capability["feature"] == "owl-equality-reasoning");
    assert_eq!(
        equality.expect("OWL 2 RL reasons with equality")["enabled_by_default"],
        true
    );
    assert!(json["last_run"].is_null(), "{json}");
    let made = &json["last_materialisation"];
    assert!(made.is_object(), "{json}");
    assert_eq!(made["asserted"], 0, "{json}");
    assert_eq!(json["revision"], made["revision"], "{json}");
    assert_eq!(
        json["reject_diagnostics"]["strategy"],
        "rule-premises-plus-commit-delta-attribution"
    );

    let json = diagnostics(ReasoningMode::Disabled).await;
    assert_eq!(json["revision"], 0, "{json}");
    // Present and null, not left out.
    assert_eq!(
        json.get("last_materialisation"),
        Some(&serde_json::Value::Null),
        "{json}"
    );
}
