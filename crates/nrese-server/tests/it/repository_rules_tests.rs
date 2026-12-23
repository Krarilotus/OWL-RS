//! A repository's own rules (`PUT`, `DELETE /api/v1/repositories/{id}/rules`) on a server
//! with a reasoning mode and rules of its own. Spec: `docs/ops/http-api.md`, the table of the
//! three cases: a repository with rules that names no reasoning reasons with the server's
//! mode and its own rules, and without its rules it reasons as the server does again.

use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode, UserRules};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;

use crate::engine_api_tests::send;
use crate::support::test_app_with_store_config;

const BASE: &str = "/api/v1/repositories/nrese";
const SERVER_RULES: &str = "@prefix : <urn:t:> . { ?x :p ?y } => { ?x :byServer ?y } .";
const OWN_RULES: &str = "@prefix : <urn:t:> . { ?x :p ?y } => { ?x :byOwn ?y } .";

/// A server's reasoning: `mode`, with its own rules (`server.n3`) if `rules`.
fn server(mode: ReasoningMode, rules: bool) -> ReasonerConfig {
    let rules = rules.then(|| Arc::new(UserRules::n3("server.n3", SERVER_RULES).unwrap()));
    ReasonerConfig::for_mode(mode).with_rules(rules).unwrap()
}

fn app(store: StoreConfig, reasoner: ReasonerConfig) -> Router {
    test_app_with_store_config(store, PolicyConfig::default(), reasoner).unwrap()
}

/// One statement and its property's domain: what each part of the reasoning derives from
/// them is in [`derived`].
async fn insert(app: &Router) {
    let data = "PREFIX : <urn:t:> INSERT DATA { :a :p :b . \
                :p <http://www.w3.org/2000/01/rdf-schema#domain> :C }";
    let media = Some("application/sparql-update");
    let (status, text) = send(app, Method::POST, &format!("{BASE}/update"), media, data).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
}

/// Which parts the repository reasons with, by what each alone derives: a ruleset (the
/// domain's type), the server's rules, the repository's own.
async fn derived(app: &Router) -> Vec<&'static str> {
    let mut parts = Vec::new();
    for (part, statement) in [
        ("ruleset", ":a a :C"),
        ("server's rules", ":a :byServer :b"),
        ("own rules", ":a :byOwn :b"),
    ] {
        let ask = format!("PREFIX : <urn:t:> ASK {{ {statement} }}");
        let media = Some("application/sparql-query");
        let (status, text) = send(app, Method::POST, &format!("{BASE}/query"), media, &ask).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
        if answer["boolean"] == true {
            parts.push(part);
        }
    }
    parts
}

async fn put_rules(app: &Router, name: &str, rules: &str) -> serde_json::Value {
    let uri = format!("{BASE}/rules?name={name}");
    let (status, text) = send(app, Method::PUT, &uri, Some("text/plain"), rules).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// After `DELETE …/rules` a repository that names no reasoning reasons exactly as before the
/// `PUT`: with the server's mode and the server's rules, whatever the mode.
#[tokio::test]
async fn deleting_a_repositorys_rules_brings_back_the_servers_reasoning() {
    let mut wrong = Vec::new();
    for (mode, rules, expected) in [
        (
            ReasoningMode::Owl2Rl,
            true,
            vec!["ruleset", "server's rules"],
        ),
        (ReasoningMode::Custom, true, vec!["server's rules"]),
        (ReasoningMode::Owl2Rl, false, vec!["ruleset"]),
        (ReasoningMode::Disabled, false, vec![]),
    ] {
        let app = app(StoreConfig::in_memory(), server(mode, rules));
        insert(&app).await;
        assert_eq!(derived(&app).await, expected, "{mode:?}: before");
        put_rules(&app, "own.n3", OWN_RULES).await;
        let uri = format!("{BASE}/rules");
        let (status, text) = send(&app, Method::DELETE, &uri, None, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
        let after = derived(&app).await;
        if after != expected {
            wrong.push(format!("{mode:?}: {after:?}, before the PUT {expected:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
