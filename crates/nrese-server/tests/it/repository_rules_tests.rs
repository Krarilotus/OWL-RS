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
use crate::support::{store_dir, test_app_with_store_config};

const BASE: &str = "/api/v1/repositories/nrese";
const SERVER_RULES: &str = "@prefix : <urn:t:> . { ?x :p ?y } => { ?x :byServer ?y } .";
const OWN_RULES: &str = "@prefix : <urn:t:> . { ?x :p ?y } => { ?x :byOwn ?y } .";
/// [`OWN_RULES`] as a GraphDB ruleset.
const OWN_RULESET: &str = "Prefices\n{\n  t : urn:t:\n}\nAxioms\n{\n}\nRules\n{\nId: own\n  \
    x <t:p> y\n  ------------------------------------\n  x <t:byOwn> y\n}\n";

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
        for (name, text) in [("own.n3", OWN_RULES), ("own.pie", OWN_RULESET)] {
            let app = app(StoreConfig::in_memory(), server(mode, rules));
            insert(&app).await;
            assert_eq!(derived(&app).await, expected, "{mode:?}: before");
            put_rules(&app, name, text).await;
            let uri = format!("{BASE}/rules");
            let (status, text) = send(&app, Method::DELETE, &uri, None, "").await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
            let after = derived(&app).await;
            if after != expected {
                wrong.push(format!(
                    "{mode:?}, {name}: {after:?}, before the PUT {expected:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn patch(app: &Router, settings: &str) -> serde_json::Value {
    let media = Some("application/json");
    let (status, text) = send(app, Method::PATCH, BASE, media, settings).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// Notation3 rules on a repository that names no reasoning write none into it: they join the
/// server's mode and take the place of the server's rules; on a `custom` or `disabled` server
/// they run alone.
#[tokio::test]
async fn a_repositorys_rules_join_the_servers_mode() {
    let mut wrong = Vec::new();
    for (mode, rules, in_effect, expected) in [
        (
            ReasoningMode::Owl2Rl,
            true,
            "owl2-rl",
            vec!["ruleset", "own rules"],
        ),
        (ReasoningMode::Custom, true, "custom", vec!["own rules"]),
        (ReasoningMode::Disabled, false, "custom", vec!["own rules"]),
    ] {
        let app = app(StoreConfig::in_memory(), server(mode, rules));
        insert(&app).await;
        let view = put_rules(&app, "own.n3", OWN_RULES).await;
        let got = (derived(&app).await, &view["reasoning"]);
        if got != (expected, &in_effect.into()) || !view["settings"]["reasoning"].is_null() {
            wrong.push(format!("{mode:?}: {got:?}, {view}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A GraphDB ruleset is a whole program: on a repository that names no reasoning it runs
/// alone, as `custom`, whatever the server's mode and by whichever route it is set. On one
/// that names a mode it is added to that mode, as Notation3 rules are.
#[tokio::test]
async fn a_ruleset_runs_alone_unless_the_repository_names_a_mode() {
    let rules = serde_json::json!({"name": "own.pie", "format": "pie", "text": OWN_RULESET});
    let settings = serde_json::json!({ "rules": rules }).to_string();
    for mode in [ReasoningMode::Owl2Rl, ReasoningMode::Custom] {
        for by_settings in [false, true] {
            let app = app(StoreConfig::in_memory(), server(mode, true));
            insert(&app).await;
            let view = match by_settings {
                true => patch(&app, &settings).await,
                false => put_rules(&app, "own.pie", OWN_RULESET).await,
            };
            assert_eq!(derived(&app).await, ["own rules"], "{mode:?}: {view}");
            assert_eq!(view["reasoning"], "custom", "{mode:?}: {view}");
        }
    }
    let app = app(
        StoreConfig::in_memory(),
        server(ReasoningMode::Owl2Rl, true),
    );
    insert(&app).await;
    patch(&app, r#"{"reasoning": "rdfs"}"#).await;
    let view = put_rules(&app, "own.pie", OWN_RULESET).await;
    assert_eq!(derived(&app).await, ["ruleset", "own rules"], "{view}");
    assert_eq!(view["reasoning"], "rdfs", "{view}");
}

/// A repository with rules and no mode follows the server: started again, the server's new
/// mode is the one its rules join.
#[tokio::test]
async fn a_repository_with_rules_follows_the_servers_mode() {
    let dir = store_dir().unwrap();
    let start = |mode| app(StoreConfig::on_disk(dir.path()), server(mode, false));
    {
        let app = start(ReasoningMode::Disabled);
        insert(&app).await;
        put_rules(&app, "own.n3", OWN_RULES).await;
        assert_eq!(derived(&app).await, ["own rules"]);
    }
    let app = start(ReasoningMode::Rdfs);
    assert_eq!(derived(&app).await, ["ruleset", "own rules"]);
}

/// A repository that names its mode (a client's, or one an earlier `PUT …/rules` wrote) keeps
/// it when its rules are deleted; `PATCH` with `"reasoning": null` gives it back to the
/// server, whose rules then count again.
#[tokio::test]
async fn a_named_mode_stays_until_it_is_removed() {
    let app = app(
        StoreConfig::in_memory(),
        server(ReasoningMode::Owl2Rl, true),
    );
    insert(&app).await;
    patch(&app, r#"{"reasoning": "owl2-rl"}"#).await;
    put_rules(&app, "own.n3", OWN_RULES).await;
    assert_eq!(derived(&app).await, ["ruleset", "own rules"]);
    let (status, text) = send(&app, Method::DELETE, &format!("{BASE}/rules"), None, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    assert_eq!(derived(&app).await, ["ruleset"]);
    patch(&app, r#"{"reasoning": null}"#).await;
    assert_eq!(derived(&app).await, ["ruleset", "server's rules"]);
}

/// The `PUT`'s answer says in words what the repository reasons with: whose mode it is, that
/// its rules run alone where they do, and which rules of the server's no longer apply.
#[tokio::test]
async fn the_answer_says_what_the_repository_reasons_with() {
    let own = "this repository's rules 'own.n3'";
    let unused = "the server's rules 'server.n3' don't apply";
    let mut wrong = Vec::new();
    for (server, named, words) in [
        (
            server(ReasoningMode::Owl2Rl, true),
            None,
            format!("the server's mode owl2-rl with {own}; {unused}"),
        ),
        (
            server(ReasoningMode::Owl2Rl, false),
            None,
            format!("the server's mode owl2-rl with {own}"),
        ),
        (
            server(ReasoningMode::Custom, true),
            None,
            format!("{own} alone; {unused}"),
        ),
        (
            server(ReasoningMode::Disabled, false),
            None,
            format!("{own} alone"),
        ),
        (
            server(ReasoningMode::Owl2Rl, true),
            Some(r#"{"reasoning": "rdfs"}"#),
            format!("this repository's mode rdfs with {own}; {unused}"),
        ),
    ] {
        let app = app(StoreConfig::in_memory(), server);
        if let Some(settings) = named {
            patch(&app, settings).await;
        }
        let view = put_rules(&app, "own.n3", OWN_RULES).await;
        if view["reasons_with"] != words {
            wrong.push(format!("want {words:?}: {view}"));
        }
    }
    let app = app(
        StoreConfig::in_memory(),
        server(ReasoningMode::Owl2Rl, true),
    );
    let view = put_rules(&app, "own.pie", OWN_RULESET).await;
    if view["reasons_with"] != format!("this repository's rules 'own.pie' alone; {unused}") {
        wrong.push(format!("a ruleset: {view}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
