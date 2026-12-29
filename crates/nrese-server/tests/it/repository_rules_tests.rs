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
use serde_json::json;

use crate::engine_api_tests::send;
use crate::rest_repositories_tests::{config, config_part, multipart, multipart_type};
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
    let rules = json!({"name": "own.pie", "format": "pie", "text": OWN_RULESET});
    let settings = json!({ "rules": rules }).to_string();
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
    // The mode it names stays without the rules; `disabled`, named, takes none.
    let uri = format!("{BASE}/rules");
    let (status, text) = send(&app, Method::DELETE, &uri, None, "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    assert_eq!(derived(&app).await, ["ruleset"]);
    patch(&app, r#"{"reasoning": "disabled"}"#).await;
    let (status, text) = send(&app, Method::PUT, &uri, Some("text/plain"), OWN_RULES).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
}

/// `PUT …/rules` with a GraphDB ruleset stores `custom`, so Notation3 rules sent after it run
/// alone too. A ruleset sent with the settings stores no mode: Notation3 rules sent after it
/// join the server's.
#[tokio::test]
async fn a_ruleset_put_stores_custom_and_one_among_the_settings_does_not() {
    let rules = json!({"name": "own.pie", "format": "pie", "text": OWN_RULESET});
    let settings = json!({ "rules": rules }).to_string();
    let named = |view: &serde_json::Value| view["settings"]["reasoning"].clone();

    let by_put = app(
        StoreConfig::in_memory(),
        server(ReasoningMode::Owl2Rl, true),
    );
    insert(&by_put).await;
    let view = put_rules(&by_put, "own.pie", OWN_RULESET).await;
    assert_eq!(named(&view), "custom", "{view}");
    let view = put_rules(&by_put, "own.n3", OWN_RULES).await;
    assert_eq!(named(&view), "custom", "{view}");
    assert_eq!(derived(&by_put).await, ["own rules"], "{view}");

    let by_settings = app(
        StoreConfig::in_memory(),
        server(ReasoningMode::Owl2Rl, true),
    );
    insert(&by_settings).await;
    let view = patch(&by_settings, &settings).await;
    assert!(named(&view).is_null(), "{view}");
    let view = put_rules(&by_settings, "own.n3", OWN_RULES).await;
    assert!(named(&view).is_null(), "{view}");
    assert_eq!(
        derived(&by_settings).await,
        ["ruleset", "own rules"],
        "{view}"
    );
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

/// A mode that an earlier version's `PUT …/rules` wrote into the repository (`custom`, on a
/// server without reasoning) goes back to the server with `PATCH` and `"reasoning": null`.
/// The rules stay, and join the mode the server is given next.
#[tokio::test]
async fn a_mode_an_earlier_put_wrote_is_given_back_and_the_rules_stay() {
    let dir = store_dir().unwrap();
    let start = |mode| app(StoreConfig::on_disk(dir.path()), server(mode, false));
    let rules = json!({"name": "own.n3", "format": "n3", "text": OWN_RULES});
    {
        let app = start(ReasoningMode::Disabled);
        insert(&app).await;
        // As that `PUT` left it.
        let stored = json!({"reasoning": "custom", "rules": rules});
        patch(&app, &stored.to_string()).await;
    }
    {
        let app = start(ReasoningMode::Disabled);
        assert_eq!(derived(&app).await, ["own rules"]);
        let view = patch(&app, r#"{"reasoning": null}"#).await;
        assert_eq!(view["settings"], json!({ "rules": rules }), "{view}");
    }
    let app = start(ReasoningMode::Rdfs);
    assert_eq!(derived(&app).await, ["ruleset", "own rules"]);
    let (status, text) = send(&app, Method::GET, &format!("{BASE}/rules"), None, "").await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let kept: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(kept, rules);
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

/// A configuration with a ruleset file and rules of its own is refused with 400, naming both,
/// and makes no repository: by RDF4J's `PUT` and GraphDB's `POST`, whichever of its `ruleset`
/// statements comes last.
#[tokio::test]
async fn a_configuration_with_two_sets_of_rules_makes_no_repository() {
    let app = app(
        StoreConfig::in_memory(),
        server(ReasoningMode::Disabled, false),
    );
    let form = multipart_type();
    let mut wrong = Vec::new();
    for (i, rulesets) in [
        r#"graphdb:ruleset "/no/such/file.pie" ;"#,
        r#"graphdb:ruleset "/no/such/file.pie" ; owlim:ruleset "rdfs" ;"#,
        r#"owlim:ruleset "rdfs" ; graphdb:ruleset "/no/such/file.pie" ;"#,
    ]
    .into_iter()
    .enumerate()
    {
        let sail = format!("{rulesets} <https://nrese.dev/ns/config#rules> \"{OWN_RULES}\" ;");
        let (by_put, by_post) = (format!("put-{i}"), format!("post-{i}"));
        let turtle = config(&by_put, &sail, "two sets");
        let parts = multipart(b"", &[config_part(&config(&by_post, &sail, "two sets"))]);
        let parts = String::from_utf8(parts).unwrap();
        for (method, uri, media, body) in [
            (
                Method::PUT,
                format!("/repositories/{by_put}"),
                "text/turtle",
                &turtle,
            ),
            (
                Method::POST,
                "/rest/repositories".to_owned(),
                &*form,
                &parts,
            ),
        ] {
            let (status, text) = send(&app, method.clone(), &uri, Some(media), body).await;
            let named = text.contains("file.pie") && text.contains("nrc:rules");
            if status != StatusCode::BAD_REQUEST || !named {
                wrong.push(format!("{method} {rulesets}: {status} {text}"));
            }
        }
    }
    let (_, text) = send(&app, Method::GET, "/api/v1/repositories", None, "").await;
    let listed: serde_json::Value = serde_json::from_str(&text).unwrap();
    if listed.as_array().unwrap().len() != 1 {
        wrong.push(format!("made: {text}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
