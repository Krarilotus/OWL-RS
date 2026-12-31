//! Graph-level access control end to end (`auth.access_policy`): what users of different
//! roles see and may change through SPARQL, the Graph Store Protocol and RDF4J's REST API.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use jsonwebtoken::{EncodingKey, Header, encode};
use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_server::auth::{AuthConfig, JwtBearerConfig};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use serde::Serialize;
use tower::util::ServiceExt;

use crate::support::{
    body_text, test_app_with_settings, test_app_with_store_config, test_state_with_store_config,
};

const EX: &str = "http://example.com/";

const POLICY: &str = r#"
default = "deny"
inferred = "hidden"

[[role]]
name = "analyst"
read = ["http://example.com/g/pub/*"]
write = ["http://example.com/g/analyst/*"]
default_graph = "read"

[[role]]
name = "public"
read = ["http://example.com/g/pub/*"]
"#;

#[derive(Serialize)]
struct Claims {
    exp: usize,
    roles: Vec<String>,
}

pub(super) fn token(roles: &[&str]) -> String {
    encode(
        &Header::default(),
        &Claims {
            exp: 4_102_444_800,
            roles: roles.iter().map(|role| (*role).to_owned()).collect(),
        },
        &EncodingKey::from_secret(b"test-secret"),
    )
    .expect("jwt")
}

fn app() -> Result<axum::Router, Box<dyn std::error::Error>> {
    app_with(POLICY)
}

fn app_with(policy: &str) -> Result<axum::Router, Box<dyn std::error::Error>> {
    app_in(policy, ReasoningMode::Rdfs)
}

fn app_in(policy: &str, mode: ReasoningMode) -> Result<axum::Router, Box<dyn std::error::Error>> {
    test_app_with_settings(policy_of(policy)?, ReasonerConfig::for_mode(mode))
}

/// [`app_with`] over a store configured as `store`.
fn app_with_store(
    policy: &str,
    store: StoreConfig,
) -> Result<axum::Router, Box<dyn std::error::Error>> {
    let reasoner = ReasonerConfig::for_mode(ReasoningMode::Rdfs);
    test_app_with_store_config(store, policy_of(policy)?, reasoner)
}

/// The server's policy: test-secret bearer tokens and the access policy `policy`.
pub(super) fn policy_of(policy: &str) -> Result<PolicyConfig, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("access.toml");
    std::fs::write(&path, policy)?;
    Ok(PolicyConfig {
        auth: AuthConfig::BearerJwt(JwtBearerConfig {
            shared_secret: "test-secret".to_owned(),
            issuer: None,
            audience: None,
            read_role: "nrese.read".to_owned(),
            admin_role: "nrese.admin".to_owned(),
            leeway_seconds: 0,
        }),
        access: Some(Arc::new(nrese_server::access::load(&path)?)),
        ..PolicyConfig::default()
    })
}

async fn send(
    app: &axum::Router,
    roles: &[&str],
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let mut request = Request::builder()
        .uri(uri)
        .method(method)
        .header("authorization", format!("Bearer {}", token(roles)))
        .header(
            "accept",
            "application/sparql-results+json, application/n-quads;q=0.9, */*;q=0.1",
        );
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from(body.to_owned()))?)
        .await?;
    let status = response.status();
    Ok((status, body_text(response).await?))
}

async fn update(
    app: &axum::Router,
    roles: &[&str],
    update: &str,
) -> Result<StatusCode, Box<dyn std::error::Error>> {
    let (status, _) = send(
        app,
        roles,
        Method::POST,
        "/dataset/update",
        Some("application/sparql-update"),
        update,
    )
    .await?;
    Ok(status)
}

/// The status and body of `query` sent by a requester with `roles` (`POST /dataset/query`).
async fn sparql_query(
    app: &axum::Router,
    roles: &[&str],
    query: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    send(
        app,
        roles,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-query"),
        query,
    )
    .await
}

/// The value of the line of `/metrics` that starts with `name`, read as the admin.
async fn metric(app: &axum::Router, name: &str) -> Result<u64, Box<dyn std::error::Error>> {
    let (status, text) = send(app, &["nrese.admin"], Method::GET, "/metrics", None, "").await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    let line = text
        .lines()
        .find(|line| line.starts_with(name))
        .ok_or_else(|| format!("no {name} in /metrics"))?;
    Ok(line.rsplit(' ').next().unwrap_or_default().parse()?)
}

/// The values of `?x` in the query's solutions, sorted.
async fn select(
    app: &axum::Router,
    roles: &[&str],
    query: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let (status, body) = send(
        app,
        roles,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-query"),
        query,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body)?;
    let mut values: Vec<String> = json["results"]["bindings"]
        .as_array()
        .ok_or("no bindings")?
        .iter()
        .map(|row| row["x"]["value"].as_str().unwrap_or_default().to_owned())
        .collect();
    values.sort();
    Ok(values)
}

async fn seeded() -> Result<axum::Router, Box<dyn std::error::Error>> {
    let app = app()?;
    let status = update(
        &app,
        &["nrese.admin"],
        &format!(
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {{
               <{EX}a> a <{EX}C> . <{EX}C> rdfs:subClassOf <{EX}D> .
               GRAPH <{EX}g/pub/1> {{ <{EX}p1> <{EX}p> 1 }}
               GRAPH <{EX}g/secret> {{ <{EX}s1> <{EX}p> 2 }}
               GRAPH <{EX}g/analyst/notes> {{ <{EX}n1> <{EX}p> 3 }}
             }}"
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    Ok(app)
}

const GRAPHS: &str = "SELECT DISTINCT ?x WHERE { GRAPH ?x { ?s ?p ?o } }";

// Spec: D16-310's task makes public readiness status-only, including for a reader.
#[tokio::test]
async fn readiness_disclosure_public_status_only() -> Result<(), Box<dyn std::error::Error>> {
    let app = seeded().await?;
    for roles in [None, Some(&["analyst"][..]), Some(&["nrese.admin"][..])] {
        let mut request = Request::builder().uri("/readyz");
        if let Some(roles) = roles {
            request = request.header("authorization", format!("Bearer {}", token(roles)));
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        assert_eq!(json, serde_json::json!({"status": "ready"}));
    }
    Ok(())
}

// Spec: D16-310 denies global figures to restricted readers on either info alias.
#[tokio::test]
async fn readiness_disclosure_restricted_info() -> Result<(), Box<dyn std::error::Error>> {
    let app = seeded().await?;
    for uri in ["/dataset/info", "/api/v1/repositories/nrese/info"] {
        let (status, body) = send(&app, &["analyst"], Method::GET, uri, None, "").await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
        for field in [
            "quad_count",
            "named_graph_count",
            "violations",
            "engine",
            "revision",
        ] {
            assert!(!body.contains(field), "{body}");
        }
    }
    Ok(())
}

// Spec: D16-310 preserves detailed monitoring for full readers/admins, and defaults.
#[tokio::test]
async fn readiness_disclosure_authorized_details() -> Result<(), Box<dyn std::error::Error>> {
    // With fallback allow, the normal read grant has an unrestricted view; the analyst
    // still has its explicit restricted rule. DL is active so its fields are exercised.
    let policy = POLICY.replacen("default = \"deny\"", "default = \"allow\"", 1);
    let app = app_in(&policy, ReasoningMode::Owl2Dl)?;
    for roles in [&["nrese.read"][..], &["nrese.admin"][..]] {
        for uri in ["/dataset/info", "/api/v1/repositories/nrese/info"] {
            let (status, body) = send(&app, roles, Method::GET, uri, None, "").await?;
            assert_eq!(status, StatusCode::OK, "{body}");
            let json: serde_json::Value = serde_json::from_str(&body)?;
            assert!(json["quad_count"].is_number(), "{json}");
            assert!(json["named_graph_count"].is_number(), "{json}");
            assert!(json.get("violations").is_some(), "{json}");
            assert!(json["dl"]["engine"].is_string(), "{json}");
            assert!(json["dl"].get("reason").is_some(), "{json}");
        }
    }
    let app = crate::support::test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/info")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    assert_eq!(json["quad_count"], 0);
    Ok(())
}

#[tokio::test]
async fn each_role_queries_its_own_dataset() -> Result<(), Box<dyn std::error::Error>> {
    let app = seeded().await?;
    let g = |name: &str| format!("{EX}g/{name}");
    assert_eq!(
        select(&app, &["nrese.admin"], GRAPHS).await?,
        vec![g("analyst/notes"), g("pub/1"), g("secret")]
    );
    // Roles get read access from the policy alone (no `nrese.read`).
    assert_eq!(
        select(&app, &["analyst"], GRAPHS).await?,
        vec![g("analyst/notes"), g("pub/1")]
    );
    assert_eq!(select(&app, &["public"], GRAPHS).await?, vec![g("pub/1")]);
    // A forbidden graph is absent, even by name.
    let secret = format!("SELECT ?x WHERE {{ GRAPH <{EX}g/secret> {{ ?x ?p ?o }} }}");
    assert!(select(&app, &["analyst"], &secret).await?.is_empty());
    // The default graph: asserted statements for the analyst (inferred ones are hidden),
    // nothing for the public role.
    let types = format!("SELECT ?x WHERE {{ <{EX}a> a ?x FILTER(STRSTARTS(STR(?x), \"{EX}\")) }}");
    assert_eq!(
        select(&app, &["nrese.admin"], &types).await?,
        vec![format!("{EX}C"), format!("{EX}D")]
    );
    assert_eq!(
        select(&app, &["analyst"], &types).await?,
        vec![format!("{EX}C")]
    );
    assert!(select(&app, &["public"], &types).await?.is_empty());
    // A role the policy doesn't name reads nothing under `default = "deny"`.
    assert!(select(&app, &["nrese.read"], GRAPHS).await?.is_empty());
    // Without a rule nor a grant: no access at all.
    let (status, _) = send(
        &app,
        &["nobody"],
        Method::POST,
        "/dataset/query",
        Some("application/sparql-query"),
        GRAPHS,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn updates_change_only_writable_graphs() -> Result<(), Box<dyn std::error::Error>> {
    let app = seeded().await?;
    let analyst = &["analyst"];
    // Its own graphs: allowed, from the policy alone.
    let insert =
        |graph: &str| format!("INSERT DATA {{ GRAPH <{EX}g/{graph}> {{ <{EX}x> <{EX}p> 9 }} }}");
    assert_eq!(
        update(&app, analyst, &insert("analyst/new")).await?,
        StatusCode::NO_CONTENT
    );
    // Readable but not writable, unreadable, the default graph: refused, whether the
    // statement is there or not.
    assert_eq!(
        update(&app, analyst, &insert("pub/1")).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        update(&app, analyst, &insert("secret")).await?,
        StatusCode::FORBIDDEN
    );
    // Re-inserting a statement that is there changes nothing, and is still refused: the
    // answer doesn't tell whether a graph the role can't read holds it.
    assert_eq!(
        update(
            &app,
            analyst,
            &format!("INSERT DATA {{ GRAPH <{EX}g/secret> {{ <{EX}s1> <{EX}p> 2 }} }}")
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        update(
            &app,
            analyst,
            &format!("INSERT DATA {{ <{EX}x> <{EX}p> 9 }}")
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    // A WHERE clause sees the readable graphs: copying them into a writable graph copies
    // nothing secret.
    assert_eq!(
        update(
            &app,
            analyst,
            &format!(
                "INSERT {{ GRAPH <{EX}g/analyst/copy> {{ ?s ?p ?o }} }} WHERE {{ GRAPH ?g {{ ?s ?p ?o }} }}"
            )
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    let copied = format!("SELECT ?x WHERE {{ GRAPH <{EX}g/analyst/copy> {{ ?x ?p ?o }} }}");
    assert_eq!(
        select(&app, &["nrese.admin"], &copied).await?,
        vec![format!("{EX}n1"), format!("{EX}p1"), format!("{EX}x")]
    );
    // Deleting everything it sees would change a public graph: refused as a whole.
    assert_eq!(
        update(&app, analyst, "DELETE WHERE { GRAPH ?g { ?s ?p ?o } }").await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        update(&app, analyst, "CLEAR ALL").await?,
        StatusCode::FORBIDDEN
    );
    // An unreadable graph is absent: dropping it does nothing.
    assert_eq!(
        update(&app, analyst, &format!("DROP SILENT GRAPH <{EX}g/secret>")).await?,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        select(&app, &["nrese.admin"], GRAPHS).await?.len(),
        5,
        "nothing refused was changed"
    );
    // CLEAR GRAPH of its own graph.
    assert_eq!(
        update(&app, analyst, &format!("CLEAR GRAPH <{EX}g/analyst/copy>")).await?,
        StatusCode::NO_CONTENT
    );
    // The public role may not write at all.
    assert_eq!(
        update(&app, &["public"], &insert("pub/1")).await?,
        StatusCode::FORBIDDEN
    );
    Ok(())
}

/// Spec (docs/limits.md, access control): an explanation under OWL 2 DL reads every graph, so
/// a reader of some graphs is refused it (403), though it sees inferred statements; a
/// reader of every graph gets it.
#[tokio::test]
async fn an_owl2_dl_explanation_is_refused_to_a_reader_of_some_graphs()
-> Result<(), Box<dyn std::error::Error>> {
    const READER: &str = r#"
default = "deny"
inferred = "visible"

[[role]]
name = "reader"
read = ["http://example.com/g/pub/*"]
default_graph = "read"
"#;
    let app = app_in(READER, ReasoningMode::Owl2Dl)?;
    let status = update(
        &app,
        &["nrese.admin"],
        &format!(
            "PREFIX owl: <http://www.w3.org/2002/07/owl#>
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {{
               <{EX}B> rdfs:subClassOf <{EX}D> . <{EX}C> rdfs:subClassOf <{EX}D> .
               <{EX}w> a [ owl:unionOf ( <{EX}B> <{EX}C> ) ]
             }}"
        ),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let explain = format!(
        "/api/v1/repositories/nrese/explain?{}",
        serde_urlencoded::to_string([
            ("subj", format!("<{EX}w>")),
            (
                "pred",
                "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>".to_owned(),
            ),
            ("obj", format!("<{EX}D>")),
        ])?
    );
    let (status, body) = send(&app, &["reader"], Method::GET, &explain, None, "").await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let problem: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(
        problem["type"],
        "https://nrese.dev/problems/explanation-needs-every-graph"
    );
    let (status, body) = send(&app, &["nrese.admin"], Method::GET, &explain, None, "").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

#[tokio::test]
async fn graph_store_and_rdf4j_follow_the_policy() -> Result<(), Box<dyn std::error::Error>> {
    let app = seeded().await?;
    let analyst = &["analyst"];
    let graph = |name: &str| format!("/dataset/data?graph={EX}g/{name}");
    let (status, _) = send(&app, analyst, Method::GET, &graph("pub/1"), None, "").await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&app, analyst, Method::GET, &graph("secret"), None, "").await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an unreadable graph is absent"
    );
    let turtle = Some("text/turtle");
    let triple = format!("<{EX}y> <{EX}p> 1 .");
    let (status, _) = send(
        &app,
        analyst,
        Method::PUT,
        &graph("analyst/gsp"),
        turtle,
        &triple,
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = send(&app, analyst, Method::PUT, &graph("pub/1"), turtle, &triple).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&app, analyst, Method::DELETE, &graph("secret"), None, "").await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // RDF4J: contexts, size and statements count what the role may read.
    let (status, body) = send(
        &app,
        analyst,
        Method::GET,
        "/repositories/nrese/contexts",
        None,
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("g/pub/1") && !body.contains("g/secret"),
        "{body}"
    );
    let (_, size) = send(
        &app,
        analyst,
        Method::GET,
        "/repositories/nrese/size",
        None,
        "",
    )
    .await?;
    // Two asserted statements in the default graph, one each in pub/1, analyst/notes and
    // analyst/gsp; the secret one and the inferred ones don't count.
    assert_eq!(size.trim(), "5");
    let (_, statements) = send(
        &app,
        analyst,
        Method::GET,
        "/repositories/nrese/statements",
        None,
        "",
    )
    .await?;
    assert!(!statements.contains("s1"), "{statements}");
    // A statement deletion without context removes only what the role sees, and is
    // refused if that includes a graph it may not write.
    let (status, _) = send(
        &app,
        analyst,
        Method::DELETE,
        &format!("/repositories/nrese/statements?pred=%3C{EX}p%3E"),
        None,
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        analyst,
        Method::DELETE,
        &format!("/repositories/nrese/statements?subj=%3C{EX}y%3E"),
        None,
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Deletions remove asserted statements only: one whose pattern matches nothing
    // but an inferred statement (`a a D`) changes nothing and is allowed, even in a graph
    // the role may not write.
    let (status, _) = send(
        &app,
        analyst,
        Method::DELETE,
        &format!("/repositories/nrese/statements?subj=%3C{EX}a%3E&obj=%3C{EX}D%3E"),
        None,
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Endpoints over the whole dataset are for users who may read every graph.
    let (status, _) = send(
        &app,
        analyst,
        Method::GET,
        "/dataset/autocomplete?q=a",
        None,
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        &["nrese.admin"],
        Method::GET,
        "/dataset/autocomplete?q=a",
        None,
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// A reader of some graphs who sees every inference is told the same over HTTP whether or
/// not a graph it can't read holds schema the OWL 2 QL rewriting would use: the same
/// answer, and the completeness `not-certified`, which other origins may read; and from
/// an EXPLAIN, run or plan only, the same completeness and no QL report.
#[tokio::test]
async fn query_certification_tells_nothing_of_a_hidden_schema()
-> Result<(), Box<dyn std::error::Error>> {
    let policy = POLICY.replace("inferred = \"hidden\"", "inferred = \"visible\"");
    let query = |uri: &str| {
        Request::builder()
            .uri(uri)
            .method(Method::POST)
            .header(
                "authorization",
                format!("Bearer {}", token(&["nrese.read", "analyst"])),
            )
            .header(
                "accept",
                "application/sparql-results+json, application/n-quads;q=0.9, */*;q=0.1",
            )
            .header("content-type", "application/sparql-query")
            .body(Body::from(format!("ASK {{ ?x <{EX}p> ?y }}")))
    };
    let mut told = Vec::new();
    let mut explained = Vec::new();
    for hidden in [false, true] {
        let app = app_in(&policy, ReasoningMode::Owl2Ql)?;
        let schema = if hidden {
            format!(
                "GRAPH <{EX}g/secret> {{
                   <{EX}A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> _:r .
                   _:r a <http://www.w3.org/2002/07/owl#Restriction> ;
                     <http://www.w3.org/2002/07/owl#onProperty> <{EX}p> ;
                     <http://www.w3.org/2002/07/owl#someValuesFrom> <{EX}B> .
                   <{EX}p> a <http://www.w3.org/2002/07/owl#TransitiveProperty> . }}"
            )
        } else {
            String::new()
        };
        assert_eq!(
            update(
                &app,
                &["nrese.admin"],
                &format!(
                    "INSERT DATA {{ GRAPH <{EX}g/pub/a> {{ <{EX}s> <{EX}q> <{EX}o> }} {schema} }}"
                ),
            )
            .await?,
            StatusCode::NO_CONTENT
        );
        for mode in ["true", "plan"] {
            let response = app
                .clone()
                .oneshot(query(&format!("/dataset/query?explain={mode}"))?)
                .await?;
            assert_eq!(response.status(), StatusCode::OK, "explain={mode}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let explanation: serde_json::Value = serde_json::from_slice(&body)?;
            explained.push((
                mode,
                explanation["completeness"].clone(),
                explanation["ql"].clone(),
            ));
        }
        // Not `send`: it drops the headers.
        let response = app.oneshot(query("/dataset/query")?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let header = |name: &str| -> Vec<Vec<u8>> {
            response
                .headers()
                .get_all(name)
                .iter()
                .map(|value| value.as_bytes().to_vec())
                .collect()
        };
        let completeness = header("nrese-completeness");
        assert_eq!(
            header("access-control-expose-headers"),
            [b"nrese-completeness".to_vec()],
            "hidden {hidden}"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        told.push((body, completeness));
    }
    assert_eq!(
        told[0], told[1],
        "a hidden schema changed what the reader is told"
    );
    assert_eq!(told[0].1, [b"not-certified".to_vec()]);
    let (without, with) = explained.split_at(2);
    assert_eq!(
        without, with,
        "a hidden schema changed what an EXPLAIN tells the reader"
    );
    for (mode, completeness, ql) in without {
        assert_eq!(completeness["status"], "not-certified", "explain={mode}");
        assert!(ql.is_null(), "explain={mode}: {ql}");
    }
    Ok(())
}

/// An ASK's answer in a SPARQL JSON result.
fn boolean(body: &str) -> Result<bool, Box<dyn std::error::Error>> {
    let json: serde_json::Value = serde_json::from_str(body)?;
    Ok(json["boolean"]
        .as_bool()
        .ok_or_else(|| format!("no boolean: {body}"))?)
}

/// The answer of the ASK `query` as `roles` read.
async fn ask(
    app: &axum::Router,
    roles: &[&str],
    query: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let (status, body) = send(
        app,
        roles,
        Method::POST,
        "/dataset/query",
        Some("application/sparql-query"),
        query,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    boolean(&body)
}

/// An RDF4J transaction `roles` began, with one operation sent to it: `body`, of
/// `content_type`, with `parameters` (its action among them). Its URL.
async fn transaction_with(
    app: &axum::Router,
    roles: &[&str],
    parameters: &str,
    content_type: &str,
    body: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let begin = Request::builder()
        .method(Method::POST)
        .uri("/repositories/nrese/transactions")
        .header("authorization", format!("Bearer {}", token(roles)))
        .body(Body::empty())?;
    let response = app.clone().oneshot(begin).await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let tx = response.headers()[axum::http::header::LOCATION]
        .to_str()?
        .to_owned();
    let uri = format!("{tx}?{parameters}");
    let (status, answer) = send(app, roles, Method::PUT, &uri, Some(content_type), body).await?;
    assert_eq!(status, StatusCode::OK, "{answer}");
    Ok(tx)
}

/// Spec (docs/ops/http-api.md, RDF4J protocol): a transaction's reads apply its operations
/// with the reader's rights. An operation that adds to or deletes from a graph its requester
/// may not read is refused with 403 at each read (`QUERY`, `GET`, `SIZE`) as at `COMMIT`; a
/// `CLEAR` of such a graph does nothing. An operation on a graph its requester may read shows
/// in the reads, also where the right to write it is missing, which `COMMIT` checks.
#[tokio::test]
async fn a_transactions_reads_apply_its_operations_with_the_readers_rights()
-> Result<(), Box<dyn std::error::Error>> {
    let analyst = &["analyst"][..];
    let secret = format!("{EX}g/secret");
    let context = serde_urlencoded::to_string([("context", format!("<{secret}>"))])?;
    let update = |text: String| -> Result<_, Box<dyn std::error::Error>> {
        let form = serde_urlencoded::to_string([("update", text)])?;
        Ok((
            "action=UPDATE".to_owned(),
            "application/x-www-form-urlencoded",
            form,
        ))
    };
    let new = format!("<{EX}new> <{EX}p> 9");
    let in_graph = |graph: &str| format!("GRAPH <{EX}g/{graph}> {{ {new} }}");
    let held = format!("GRAPH <{secret}> {{ <{EX}s1> <{EX}p> 2 }}");
    let refused = (StatusCode::FORBIDDEN, None, StatusCode::FORBIDDEN);
    // What is sent; an ASK in the transaction; the reads' status, its answer, `COMMIT`'s status.
    let rows = [
        (
            "a payload added to an unreadable graph",
            (
                format!("action=ADD&{context}"),
                "application/n-triples",
                format!("<{EX}new> <{EX}p> \"9\" ."),
            ),
            "ASK { ?s ?p ?o }".to_owned(),
            refused,
        ),
        (
            "an INSERT DATA into an unreadable graph",
            update(format!("INSERT DATA {{ {} }}", in_graph("secret")))?,
            "ASK { ?s ?p ?o }".to_owned(),
            refused,
        ),
        (
            "a DELETE DATA from an unreadable graph",
            update(format!("DELETE DATA {{ {held} }}"))?,
            "ASK { ?s ?p ?o }".to_owned(),
            refused,
        ),
        (
            "a COPY to an unreadable graph",
            update(format!("COPY <{EX}g/pub/1> TO <{secret}>"))?,
            "ASK { ?s ?p ?o }".to_owned(),
            refused,
        ),
        (
            "a CLEAR of an unreadable graph",
            update(format!("CLEAR GRAPH <{secret}>"))?,
            format!("ASK {{ GRAPH <{EX}g/pub/1> {{ ?s ?p ?o }} }}"),
            (StatusCode::OK, Some(true), StatusCode::OK),
        ),
        (
            "an INSERT DATA into a graph read but not written",
            update(format!("INSERT DATA {{ {} }}", in_graph("pub/1")))?,
            format!("ASK {{ {} }}", in_graph("pub/1")),
            (StatusCode::OK, Some(true), StatusCode::FORBIDDEN),
        ),
        (
            "an INSERT DATA into a graph read and written",
            update(format!("INSERT DATA {{ {} }}", in_graph("analyst/notes")))?,
            format!("ASK {{ {} }}", in_graph("analyst/notes")),
            (StatusCode::OK, Some(true), StatusCode::OK),
        ),
    ];
    let mut wrong = Vec::new();
    for (name, (parameters, content_type, body), asked, (read, answer, committed)) in rows {
        let app = seeded().await?;
        let tx = transaction_with(&app, analyst, &parameters, content_type, &body).await?;
        let query = serde_urlencoded::to_string([("query", asked)])?;
        for action in [format!("QUERY&{query}"), "GET".into(), "SIZE".into()] {
            let uri = format!("{tx}?action={action}");
            let (status, body) = send(&app, analyst, Method::PUT, &uri, None, "").await?;
            let told = match action.starts_with("QUERY") && status == StatusCode::OK {
                true => Some(boolean(&body)?),
                false => None,
            };
            let expected = answer.filter(|_| action.starts_with("QUERY"));
            if (status, told) != (read, expected) {
                wrong.push(format!("{name}, {action}: {status} {body}"));
            }
        }
        let uri = format!("{tx}?action=COMMIT");
        let (status, body) = send(&app, analyst, Method::PUT, &uri, None, "").await?;
        if status != committed {
            wrong.push(format!("{name}, COMMIT: {status} {body}"));
        }
        // The unreadable graph as it was.
        if !ask(&app, &["nrese.admin"], &format!("ASK {{ {held} }}")).await? {
            wrong.push(format!("{name}: the unreadable graph changed"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// Spec: a role that reads every graph (`*`) and writes some, in a transaction: its read
/// shows an INSERT DATA into a graph it reads but may not write; its `COMMIT` is refused, and
/// nothing is applied.
#[tokio::test]
async fn a_reader_of_every_graph_commits_only_what_it_may_write()
-> Result<(), Box<dyn std::error::Error>> {
    let overseer = format!(
        "{POLICY}\n[[role]]\nname = \"overseer\"\nread = [\"*\"]\nwrite = [\"{EX}g/analyst/*\"]\n"
    );
    let (app, overseer) = (app_with(&overseer)?, &["overseer"][..]);
    let new = format!("GRAPH <{EX}g/secret> {{ <{EX}new> <{EX}p> 9 }}");
    let form = serde_urlencoded::to_string([("update", format!("INSERT DATA {{ {new} }}"))])?;
    let form_type = "application/x-www-form-urlencoded";
    let tx = transaction_with(&app, overseer, "action=UPDATE", form_type, &form).await?;
    let query = serde_urlencoded::to_string([("query", format!("ASK {{ {new} }}"))])?;
    let uri = format!("{tx}?action=QUERY&{query}");
    let (status, body) = send(&app, overseer, Method::PUT, &uri, None, "").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(boolean(&body)?, "the transaction's read: {body}");
    let uri = format!("{tx}?action=COMMIT");
    let (status, body) = send(&app, overseer, Method::PUT, &uri, None, "").await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let asked = format!("ASK {{ {new} }}");
    assert!(!ask(&app, &["nrese.admin"], &asked).await?, "applied");
    Ok(())
}

/// Spec (docs/ops/http-api.md, RDF4J protocol): a transaction's reads apply its operations
/// with the reader's rights, before anything is read or charged for them. 20,000 statements
/// added to a graph the requester may not read are refused with 403 at the read, under a
/// query memory of 512 KiB too, whichever unreadable graph holds the same statements.
#[tokio::test]
async fn a_transactions_read_checks_the_readers_rights_before_the_data()
-> Result<(), Box<dyn std::error::Error>> {
    let statements: String = (0..20_000)
        .map(|i| format!("<urn:s{i}> <urn:p> \"{i}\" .\n"))
        .collect();
    let context = serde_urlencoded::to_string([("context", format!("<{EX}g/secret>"))])?;
    let query = serde_urlencoded::to_string([("query", "ASK { ?s ?p ?o }")])?;
    let mut read = Vec::new();
    for holder in ["g/secret", "g/other"] {
        // Loaded past the pipeline: a write draws on the query memory too.
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data.trig");
        std::fs::write(&data, format!("<{EX}{holder}> {{ {statements} }}"))?;
        let store = nrese_store::StoreService::new(StoreConfig::default())?;
        store.bulk_load(&nrese_store::BulkLoadRequest {
            files: vec![data],
            replace: false,
            graph: nrese_store::GraphTarget::DefaultGraph,
            invalid: None,
        })?;
        let mut policy = policy_of(POLICY)?;
        policy.limits.max_query_memory_bytes = 512 << 10;
        let reasoner = ReasonerConfig::for_mode(ReasoningMode::Disabled);
        let app = crate::support::test_app_with_store(store, policy, reasoner)?;
        let analyst = &["analyst"][..];
        let add = format!("action=ADD&{context}");
        let tx =
            transaction_with(&app, analyst, &add, "application/n-triples", &statements).await?;
        let uri = format!("{tx}?action=QUERY&{query}");
        let (status, body) = send(&app, analyst, Method::PUT, &uri, None, "").await?;
        let answer: serde_json::Value = serde_json::from_str(&body)?;
        let detail = answer["detail"].as_str().unwrap_or(&body).to_owned();
        read.push((status, detail));
    }
    let refusal =
        format!("the request would change <{EX}g/secret>, which the requester may not write");
    let refused = (StatusCode::FORBIDDEN, refusal);
    assert_eq!(read, [refused.clone(), refused]);
    Ok(())
}

/// An update's WHERE reads what its requester reads, as its queries do (PR #50).
/// For a reader of what its graphs support (`inferred = "supported"`), `open` derives
/// `alice a Patient` whether or not `secret`, which it can't read, asserts it; so a marker its
/// update inserts where that holds lands either way: through SPARQL UPDATE, and through an
/// RDF4J transaction's UPDATE, read inside the transaction before any commit.
#[tokio::test]
async fn an_updates_where_reads_what_its_requester_reads() -> Result<(), Box<dyn std::error::Error>>
{
    const SUPPORTED: &str = r#"
default = "deny"
inferred = "supported"

[[role]]
name = "editor"
read = ["http://example.com/g/open"]
write = ["http://example.com/g/open"]
default_graph = "read"
"#;
    let editor = &["editor"];
    let marker = |name: &str| format!("<{EX}{name}> <{EX}observed> true");
    let insert = |name: &str| {
        format!(
            "INSERT {{ GRAPH <{EX}g/open> {{ {} }} }} WHERE {{ <{EX}alice> a <{EX}Patient> }}",
            marker(name)
        )
    };
    let holds = |name: &str| format!("ASK {{ GRAPH <{EX}g/open> {{ {} }} }}", marker(name));
    let mut seen = Vec::new();
    for hidden in [false, true] {
        let app = app_in(SUPPORTED, ReasoningMode::Owl2Rl)?;
        let secret = match hidden {
            true => format!("GRAPH <{EX}g/secret> {{ <{EX}alice> a <{EX}Patient> }}"),
            false => String::new(),
        };
        let data = format!(
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {{ GRAPH <{EX}g/open> {{ <{EX}alice> a <{EX}Human> .
                            <{EX}Human> rdfs:subClassOf <{EX}Patient> }} {secret} }}"
        );
        assert_eq!(
            update(&app, &["nrese.admin"], &data).await?,
            StatusCode::NO_CONTENT
        );
        let derived = ask(
            &app,
            editor,
            &format!("ASK {{ <{EX}alice> a <{EX}Patient> }}"),
        )
        .await?;
        assert_eq!(
            update(&app, editor, &insert("committed")).await?,
            StatusCode::NO_CONTENT
        );
        let committed = ask(&app, editor, &holds("committed")).await?;
        // An RDF4J transaction: its UPDATE pending, read inside it.
        let begin = Request::builder()
            .method(Method::POST)
            .uri("/repositories/nrese/transactions")
            .header("authorization", format!("Bearer {}", token(editor)))
            .body(Body::empty())?;
        let response = app.clone().oneshot(begin).await?;
        assert_eq!(response.status(), StatusCode::CREATED);
        let tx = response.headers()[axum::http::header::LOCATION]
            .to_str()?
            .to_owned();
        let (status, body) = send(
            &app,
            editor,
            Method::PUT,
            &format!("{tx}?action=UPDATE"),
            Some("application/x-www-form-urlencoded"),
            &serde_urlencoded::to_string([("update", insert("pending"))])?,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = send(
            &app,
            editor,
            Method::PUT,
            &format!(
                "{tx}?action=QUERY&{}",
                serde_urlencoded::to_string([("query", holds("pending"))])?
            ),
            None,
            "",
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{body}");
        seen.push((derived, committed, boolean(&body)?));
    }
    assert_eq!(seen[0], (true, true, true), "derived from open");
    assert_eq!(seen[1], seen[0], "alice a Patient asserted in secret");
    Ok(())
}

/// An update's WHERE reads no inferred statement its requester's queries don't show (PR #50):
/// with `inferred = "hidden"`, `open` derives `alice a Patient`, which the
/// editor's ASK doesn't see, and its update inserts no marker where it holds.
#[tokio::test]
async fn an_updates_where_reads_no_inferred_statement_its_requester_doesnt_see()
-> Result<(), Box<dyn std::error::Error>> {
    const HIDDEN: &str = r#"
default = "deny"
inferred = "hidden"

[[role]]
name = "editor"
read = ["http://example.com/g/open"]
write = ["http://example.com/g/open"]
default_graph = "read"
"#;
    let editor = &["editor"];
    let app = app_in(HIDDEN, ReasoningMode::Owl2Rl)?;
    let data = format!(
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA {{ GRAPH <{EX}g/open> {{ <{EX}alice> a <{EX}Human> .
                        <{EX}Human> rdfs:subClassOf <{EX}Patient> }} }}"
    );
    assert_eq!(
        update(&app, &["nrese.admin"], &data).await?,
        StatusCode::NO_CONTENT
    );
    let derived = format!("ASK {{ <{EX}alice> a <{EX}Patient> }}");
    assert!(
        ask(&app, &["nrese.admin"], &derived).await?,
        "the store derives it"
    );
    assert!(
        !ask(&app, editor, &derived).await?,
        "the editor doesn't see it"
    );
    assert_eq!(
        update(
            &app,
            editor,
            &format!(
                "INSERT {{ GRAPH <{EX}g/open> {{ <{EX}marker> <{EX}observed> true }} }}
                 WHERE {{ <{EX}alice> a <{EX}Patient> }}"
            )
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    let marked = format!("ASK {{ GRAPH <{EX}g/open> {{ <{EX}marker> <{EX}observed> true }} }}");
    assert!(
        !ask(&app, &["nrese.admin"], &marked).await?,
        "the update's WHERE read an inferred statement the editor doesn't see"
    );
    Ok(())
}

/// A reader of some graphs who sees inferences, refused its read while the inferred statements
/// aren't the closure of the rules in place, is answered 503 with the refusal's sentence and,
/// on a primary, the administrator's route: the read may succeed once the store is
/// rematerialised (`POST /api/v1/repositories/{id}/reasoning/rematerialise`), and the refusal
/// is no fault of the server's (no 500). A primary's answer names no replica. The stack is
/// certified under rdfs and the rules in place are owl2-rl, as a change of a repository's
/// reasoning leaves it for a moment.
#[tokio::test]
async fn a_read_refused_until_the_store_is_rematerialised_is_answered_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
    const READER: &str = r#"
default = "deny"
inferred = "visible"

[[role]]
name = "reader"
read = ["http://example.com/g/pub/*"]
default_graph = "read"
"#;
    let rdfs = ReasonerConfig::for_mode(ReasoningMode::Rdfs);
    let state = test_state_with_store_config(Default::default(), policy_of(READER)?, rdfs)?;
    let app = crate::support::build_app(state.clone());
    let owl2_rl = nrese_reasoner::rulesets::Ruleset::Owl2Rl;
    state.store().use_reasoning_rules(Some(owl2_rl.into()));
    let query = Some("application/sparql-query");
    let (status, body) = send(
        &app,
        &["reader"],
        Method::POST,
        "/dataset/query",
        query,
        "ASK { ?s ?p ?o }",
    )
    .await?;
    let sentence =
        body.contains("the inferred statements aren't the rules' closure: rematerialise first");
    let route =
        body.contains("(an administrator: POST /api/v1/repositories/{id}/reasoning/rematerialise)");
    let got = format!(
        "{} {}, {}, {}",
        status.as_u16(),
        if sentence {
            "with the sentence"
        } else {
            "without the sentence"
        },
        if route {
            "with the route"
        } else {
            "without the route"
        },
        if body.contains("replica") {
            "naming a replica"
        } else {
            "naming no replica"
        }
    );
    let want = "503 with the sentence, with the route, naming no replica";
    match got == want {
        true => println!("CASE the refused read's status: right {got}"),
        false => println!("CASE the refused read's status: WRONG {got}, want {want}"),
    }
    assert_eq!(got, want, "{body}");
    Ok(())
}

/// A read inside an RDF4J transaction (`QUERY`, `GET`, `SIZE`) whose queued update has a
/// `WHERE` is refused as the read outside it while the inferred statements aren't the
/// closure of the rules in place: the update's `WHERE` reads as its requester may and meets
/// the refusal there, and the read is answered 503 with the refusal's sentence and, on a
/// primary, the administrator's route. The stack is certified under rdfs and the rules in
/// place are owl2-rl, as a change of a repository's reasoning leaves it for a moment.
#[tokio::test]
async fn a_session_read_refused_until_the_store_is_rematerialised_is_answered_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
    const EDITOR: &str = r#"
default = "deny"
inferred = "visible"

[[role]]
name = "editor"
read = ["http://example.com/g/open"]
write = ["http://example.com/g/open"]
default_graph = "read"
"#;
    let editor = &["editor"];
    let rdfs = ReasonerConfig::for_mode(ReasoningMode::Rdfs);
    let state = test_state_with_store_config(Default::default(), policy_of(EDITOR)?, rdfs)?;
    let app = crate::support::build_app(state.clone());
    let owl2_rl = nrese_reasoner::rulesets::Ruleset::Owl2Rl;
    state.store().use_reasoning_rules(Some(owl2_rl.into()));
    let begin = Request::builder()
        .method(Method::POST)
        .uri("/repositories/nrese/transactions")
        .header("authorization", format!("Bearer {}", token(editor)))
        .body(Body::empty())?;
    let response = app.clone().oneshot(begin).await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let tx = response.headers()[axum::http::header::LOCATION]
        .to_str()?
        .to_owned();
    let queued = format!(
        "INSERT {{ GRAPH <{EX}g/open> {{ ?s <{EX}copy> ?o }} }} \
         WHERE {{ GRAPH <{EX}g/open> {{ ?s ?p ?o }} }}"
    );
    let (status, body) = send(
        &app,
        editor,
        Method::PUT,
        &format!("{tx}?action=UPDATE"),
        Some("application/x-www-form-urlencoded"),
        &serde_urlencoded::to_string([("update", queued)])?,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ask = serde_urlencoded::to_string([("query", "ASK { ?s ?p ?o }")])?;
    let want = "503 with the sentence, with the route, naming no replica";
    let mut wrong = Vec::new();
    for (action, query) in [
        ("QUERY", format!("&{ask}")),
        ("GET", String::new()),
        ("SIZE", String::new()),
    ] {
        let uri = format!("{tx}?action={action}{query}");
        let (status, body) = send(&app, editor, Method::PUT, &uri, None, "").await?;
        let sentence =
            body.contains("the inferred statements aren't the rules' closure: rematerialise first");
        let route = body
            .contains("(an administrator: POST /api/v1/repositories/{id}/reasoning/rematerialise)");
        let got = format!(
            "{} {}, {}, {}",
            status.as_u16(),
            if sentence {
                "with the sentence"
            } else {
                "without the sentence"
            },
            if route {
                "with the route"
            } else {
                "without the route"
            },
            if body.contains("replica") {
                "naming a replica"
            } else {
                "naming no replica"
            }
        );
        match got == want {
            true => println!("CASE the session's {action}: right {got}"),
            false => {
                println!("CASE the session's {action}: WRONG {got}, want {want}");
                wrong.push(format!("{action}: {body}"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong: {wrong:?}");
    Ok(())
}

/// The graphs `GET /api/v1/repositories/nrese/graphs` lists to `roles`, in its order, each with
/// its statements: `default` for the default graph, `_:` for one a blank node names.
async fn graph_sizes(
    app: &axum::Router,
    roles: &[&str],
) -> Result<Vec<(String, u64)>, Box<dyn std::error::Error>> {
    let uri = "/api/v1/repositories/nrese/graphs";
    let (status, body) = send(app, roles, Method::GET, uri, None, "").await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed: Vec<serde_json::Value> = serde_json::from_str(&body)?;
    let size = |entry: &serde_json::Value| -> Result<_, Box<dyn std::error::Error>> {
        let name = match entry["graph"].as_str() {
            None => "default",
            Some(blank) if blank.starts_with("_:") => "_:",
            Some(iri) => iri,
        };
        let statements = entry["statements"].as_u64().ok_or("no count")?;
        Ok((name.to_owned(), statements))
    };
    listed.iter().map(size).collect()
}

/// Spec: docs/ops/http-api.md: `GET …/graphs` lists "the graphs with statements the requester
/// may read, each with its number of asserted statements"; a graph a blank node names is in no
/// policy's set (`GraphPatterns::allows_graph`). So a reader of some graphs is listed neither a
/// named graph it can't read, nor a default graph it can't, nor a blank node's, and an empty
/// list where the store holds nothing else. The reader of every graph is listed them all.
#[tokio::test]
async fn graph_sizes_list_only_the_graphs_the_requester_reads()
-> Result<(), Box<dyn std::error::Error>> {
    let quads = |graph: &str, count: usize| -> String {
        (0..count)
            .map(|i| format!("<{EX}s> <{EX}p> \"{i}\" {graph} .\n"))
            .collect()
    };
    let (public, secret) = (format!("{EX}g/pub/1"), format!("{EX}g/secret"));
    let hidden = quads("", 4) + &quads(&format!("<{secret}>"), 3) + &quads("_:g", 1);
    let own = quads(&format!("<{public}>"), 2);
    let listed = |sizes: &[(&str, u64)]| -> Vec<(String, u64)> {
        (sizes.iter().map(|&(graph, n)| (graph.to_owned(), n))).collect()
    };
    let (default, public) = (("default", 4), (public.as_str(), 2));
    let (secret, blank) = ((secret.as_str(), 3), ("_:", 1));
    // What the store holds, and what each is listed: the reader of every graph, `analyst`
    // (the default graph and `g/pub/*`) and `public` (`g/pub/*` alone).
    let rows = [
        (
            hidden.clone() + &own,
            listed(&[default, public, secret, blank]),
            listed(&[default, public]),
            listed(&[public]),
        ),
        (
            hidden,
            listed(&[default, secret, blank]),
            listed(&[default]),
            Vec::new(),
        ),
    ];
    for (data, every, analyst, public) in rows {
        let app = app()?;
        let (uri, media) = (
            "/repositories/nrese/statements",
            Some("application/n-quads"),
        );
        let (status, body) = send(&app, &["nrese.admin"], Method::POST, uri, media, &data).await?;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let told = (
            graph_sizes(&app, &["nrese.admin"]).await?,
            graph_sizes(&app, &["analyst"]).await?,
            graph_sizes(&app, &["public"]).await?,
        );
        assert_eq!(
            told,
            (every, analyst, public),
            "every graph, analyst, public"
        );
    }
    Ok(())
}

/// Whether a query's results announce RDF 1.2 (the media type's `version`, JSON's
/// `version` member, `VERSION "1.2"` first in a graph result) tells a reader nothing of a
/// graph it can't read: a triple term only there, or derived only from there, is announced
/// as none at all; one the reader sees is, as its results may then hold it. The media type
/// and the body always say the same.
#[tokio::test]
async fn the_rdf12_announcement_tells_nothing_of_a_graph_the_reader_cannot_read()
-> Result<(), Box<dyn std::error::Error>> {
    let term = format!("<<( <{EX}x> <{EX}y> <{EX}z> )>>");
    let says = format!("<{EX}s> <{EX}says> {term}");
    let claims = format!("<{EX}s> <{EX}claims> {term}");
    let schema =
        format!("<{EX}says> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <{EX}claims>");
    let secret = |data: &str| format!("GRAPH <{EX}g/secret> {{ {data} }}");
    let open = |data: &str| format!("GRAPH <{EX}g/pub/1> {{ {data} }}");
    let readers = [
        (
            "a reader who sees no inference",
            "hidden",
            [
                ("no term", String::new()),
                ("one only in a graph it can't read", secret(&says)),
                ("one in a graph it reads", open(&says)),
            ],
            ["none", "none", "1.2"],
        ),
        (
            "a reader of what its graphs support",
            "supported",
            [
                ("no term", String::new()),
                (
                    "one derived only from a graph it can't read",
                    format!("{} {}", secret(&says), open(&schema)),
                ),
                (
                    "one in a graph it reads",
                    open(&format!("{says} . {schema}")),
                ),
            ],
            ["none", "none", "1.2"],
        ),
        (
            "a reader of every inference",
            "visible",
            [
                ("no term", String::new()),
                (
                    "one asserted only in a graph it can't read and derived",
                    format!(
                        "{} {}",
                        secret(&format!("{says} . {claims}")),
                        open(&schema)
                    ),
                ),
                (
                    "one in a graph it reads",
                    open(&format!("{says} . {schema}")),
                ),
            ],
            ["none", "1.2", "1.2"],
        ),
    ];
    let (json, member) = ("application/sparql-results+json", "\"version\":\"1.2\"");
    let forms = [
        ("SELECT", "SELECT * WHERE { ?s ?p ?o }", json, member),
        ("ASK", "ASK { ?s ?p ?o }", json, member),
        (
            "CONSTRUCT",
            "CONSTRUCT WHERE { ?s ?p ?o }",
            "text/turtle",
            "VERSION \"1.2\"\n",
        ),
    ];
    let mut wrong = Vec::new();
    for (reader, inferred, variants, want) in &readers {
        let policy = POLICY.replace(
            "inferred = \"hidden\"",
            &format!("inferred = \"{inferred}\""),
        );
        for (form, query, accept, marker) in forms {
            let mut told = Vec::new();
            for (_, data) in variants {
                let app = app_with(&policy)?;
                let insert = format!(
                    "INSERT DATA {{ GRAPH <{EX}g/pub/1> {{ <{EX}a> <{EX}p> <{EX}b> }} {data} }}"
                );
                assert_eq!(
                    update(&app, &["nrese.admin"], &insert).await?,
                    StatusCode::NO_CONTENT
                );
                // Not `send`: it drops the headers.
                let request = Request::builder()
                    .uri("/dataset/query")
                    .method(Method::POST)
                    .header(
                        "authorization",
                        format!("Bearer {}", token(&["nrese.read", "analyst"])),
                    )
                    .header("accept", accept)
                    .header("content-type", "application/sparql-query")
                    .body(Body::from(query))?;
                let response = app.oneshot(request).await?;
                assert_eq!(response.status(), StatusCode::OK, "{form} to {reader}");
                let header = response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.contains("version=1.2"));
                let body = body_text(response).await?;
                let body = if form == "CONSTRUCT" {
                    body.starts_with(marker)
                } else {
                    body.contains(marker)
                };
                let version = |announced: bool| if announced { "1.2" } else { "none" };
                told.push(format!("header {} body {}", version(header), version(body)));
            }
            let got = told.join(" / ");
            let want = want.map(|v| format!("header {v} body {v}")).join(" / ");
            let names = variants.each_ref().map(|(name, _)| *name).join(" / ");
            let cell = format!("the {form}'s announcement to {reader}, {names}");
            if got == want {
                println!("CASE {cell}: right {got}");
            } else {
                println!("CASE {cell}: WRONG {got}, want {want}");
                wrong.push(format!("{form} to {reader}"));
            }
        }
    }
    assert!(wrong.is_empty(), "the announcement told wrong: {wrong:?}");
    Ok(())
}

/// A view a reader of some graphs reads through, refused for memory, reaches it as the
/// server's 503 for its query memory, while a reader of every graph, who reads no view, is
/// answered under the same budget. The budget is just above what the admin's query took on
/// the same data (one query credit, 64 KiB, more); no view built says the refusal was the
/// view's, not the evaluation's.
#[tokio::test]
async fn a_readers_view_refused_for_memory_is_the_servers_503()
-> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 20_000;
    let policy = POLICY.replace("inferred = \"hidden\"", "inferred = \"supported\"");
    let facts: String = (0..N)
        .map(|i| format!("<{EX}s{i}> <{EX}says> <{EX}o{i}> . "))
        .collect();
    let insert = format!(
        "INSERT DATA {{ GRAPH <{EX}g/secret> {{ {facts} }} GRAPH <{EX}g/pub/1> {{
           <{EX}says> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <{EX}claims> }} }}"
    );
    let (admin, reader) = (&["nrese.admin"][..], &["nrese.read", "analyst"][..]);
    let app_at = |bytes: usize| {
        app_with_store(
            &policy,
            StoreConfig {
                total_query_memory_bytes: bytes,
                ..StoreConfig::default()
            },
        )
    };
    let ask = "ASK { ?s ?p ?o }";
    let mut peaks = Vec::new();
    for roles in [admin, reader] {
        let app = app_at(1 << 30)?;
        assert_eq!(update(&app, admin, &insert).await?, StatusCode::NO_CONTENT);
        let (status, text) = sparql_query(&app, roles, ask).await?;
        assert_eq!(status, StatusCode::OK, "{text}");
        peaks.push(metric(&app, "nrese_query_memory_peak_bytes").await?);
    }
    let budget = peaks[0] + (64 << 10);
    let app = app_at(usize::try_from(budget)?)?;
    assert_eq!(update(&app, admin, &insert).await?, StatusCode::NO_CONTENT);
    let built = "nrese_support_views_total{how=\"built\"}";
    let before = metric(&app, built).await?;
    let (status, text) = sparql_query(&app, reader, ask).await?;
    let views = metric(&app, built).await? - before;
    let sentence = match text.contains("the server's query memory is in use") {
        true => "the server's query memory is in use",
        false => "no sentence",
    };
    let (admin_status, _) = sparql_query(&app, admin, ask).await?;
    let got = format!(
        "{} {sentence}, views built {views} / {}",
        status.as_u16(),
        admin_status.as_u16()
    );
    let want = "503 the server's query memory is in use, views built 0 / 200";
    let calibrated = peaks[1] > budget;
    let cell = "the reader / an admin under a budget its view doesn't fit";
    if got == want && calibrated {
        println!("CASE {cell}: right {got}");
    } else {
        println!(
            "CASE {cell}: WRONG {got}, want {want} (peaks: admin {}, reader {}, budget {budget})",
            peaks[0], peaks[1]
        );
    }
    assert!(got == want && calibrated, "{got}: {text}");
    Ok(())
}

/// A reader of some graphs whose view has no room is told the class only, the server's 503
/// (docs/ops/http-api.md), whether it queried or read a graph (Graph Store `GET`): the
/// server's query memory is in use, with no limit. The memory all queries share is 64 KiB, far
/// below what a view of 20,000 hidden statements needs, so the view is refused on any host.
/// The data is loaded past the pipeline, as a bulk load does: a write draws on that memory
/// too. Before, the query was told the budget's limit, and the graph read was answered 400,
/// as if the request were wrong.
#[tokio::test]
async fn a_readers_view_with_no_room_is_the_class_only_to_a_query_and_a_graph_read()
-> Result<(), Box<dyn std::error::Error>> {
    let policy = POLICY.replace("inferred = \"hidden\"", "inferred = \"supported\"");
    let facts: String = (0..20_000)
        .map(|i| format!("<{EX}s{i}> <{EX}says> <{EX}o{i}> . "))
        .collect();
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data.trig");
    std::fs::write(
        &data,
        format!(
            "<{EX}g/secret> {{ {facts} }} <{EX}g/pub/1> {{
               <{EX}says> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <{EX}claims> }}"
        ),
    )?;
    let store = nrese_store::StoreService::new(StoreConfig {
        total_query_memory_bytes: 64 << 10,
        ..StoreConfig::default()
    })?;
    store.bulk_load(&nrese_store::BulkLoadRequest {
        files: vec![data],
        replace: false,
        graph: nrese_store::GraphTarget::DefaultGraph,
        invalid: None,
    })?;
    let reasoner = ReasonerConfig::for_mode(ReasoningMode::Rdfs);
    store.rematerialise(&reasoner.materialised_program().ok_or("setup: no program")?)?;
    let app = crate::support::test_app_with_store(store, policy_of(&policy)?, reasoner)?;
    let reader = &["nrese.read", "analyst"][..];
    let graph = format!("/dataset/data?graph={EX}g/pub/1");
    let query = sparql_query(&app, reader, "ASK { ?s ?p ?o }").await?;
    let graph_read = send(&app, reader, Method::GET, &graph, None, "").await?;
    let class = "the server's query memory is in use (what the query held and asked for is not \
                 reported to a reader of some graphs) (budgets.total_query_memory, \
                 NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES)";
    for (read, (status, body)) in [("a query", query), ("a graph read", graph_read)] {
        let problem = serde_json::from_str::<serde_json::Value>(&body).ok();
        let detail = problem.as_ref().and_then(|p| p["detail"].as_str());
        assert_eq!(
            (status, detail),
            (StatusCode::SERVICE_UNAVAILABLE, Some(class)),
            "{read}: the class only, as the server's 503: {body}"
        );
    }
    Ok(())
}

/// `request` sent by a requester with `roles` (none: anonymous), its response recorded: the
/// status line, every header in the order the response holds them, a blank line, the body;
/// with the number of frames the body came in.
async fn recorded(
    app: &axum::Router,
    roles: Option<&[&str]>,
    request: axum::http::request::Builder,
    body: String,
) -> Result<(StatusCode, Vec<u8>, usize), Box<dyn std::error::Error>> {
    use http_body_util::BodyExt;
    let request = match roles {
        Some(roles) => request.header("authorization", format!("Bearer {}", token(roles))),
        None => request,
    };
    let response = app.clone().oneshot(request.body(Body::from(body))?).await?;
    let status = response.status();
    let mut out = format!("{:?} {status}\n", response.version()).into_bytes();
    for (name, value) in response.headers() {
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.push(b'\n');
    }
    out.push(b'\n');
    let mut body = response.into_body();
    let mut frames = 0;
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame?.into_data() {
            frames += 1;
            out.extend_from_slice(&data);
        }
    }
    Ok((status, out, frames))
}

/// A reader of every graph, the admin of an access policy and anyone without one, is
/// answered the same whatever the store's announcement decides for readers of some graphs:
/// each response (status line, every header, body), to every query form in several formats,
/// asked twice (the second from the result cache), with and without a triple term in a graph,
/// and inside a transaction, is recorded where `NRESE_RESPONSES_OUT` names a directory, for
/// the same run at another tree to compare byte for byte. Here, what makes that comparison
/// worth it: every request answered, and the large results in several frames (the stream
/// sends a frame per 64 KiB).
#[tokio::test]
async fn a_reader_of_every_graph_is_answered_as_recorded() -> Result<(), Box<dyn std::error::Error>>
{
    let out = std::env::var_os("NRESE_RESPONSES_OUT").map(std::path::PathBuf::from);
    let rows: String = (0..4_000)
        .map(|i| format!("<{EX}s{i}> <{EX}p> \"value {i}\" . "))
        .collect();
    let term =
        format!("GRAPH <{EX}g/secret> {{ <{EX}s> <{EX}says> <<( <{EX}x> <{EX}y> <{EX}z> )>> }}");
    let pending = format!("INSERT DATA {{ <{EX}t> <{EX}says> <<( <{EX}x> <{EX}y> <{EX}z> )>> }}");
    let json = "application/sparql-results+json";
    let all = "SELECT * WHERE { ?s ?p ?o }";
    let construct = "CONSTRUCT WHERE { ?s ?p ?o }";
    // (name, query, accept, large)
    let queries = [
        ("select-json", all, json, true),
        ("select-xml", all, "application/sparql-results+xml", true),
        ("select-tsv", all, "text/tab-separated-values", true),
        ("ask-json", "ASK { ?s ?p ?o }", json, false),
        ("construct-turtle", construct, "text/turtle", true),
        (
            "construct-ntriples",
            construct,
            "application/n-triples",
            true,
        ),
        (
            "graphs-json",
            "SELECT * WHERE { GRAPH ?g { ?s ?p ?o } }",
            json,
            false,
        ),
    ];
    let mut files = Vec::new();
    let mut thin = Vec::new();
    for (reader, roles) in [("admin", Some(&["nrese.admin"][..])), ("open", None)] {
        for (data, extra) in [("no-term", ""), ("term", term.as_str())] {
            let app = match roles {
                Some(_) => app()?,
                None => crate::support::test_app()?,
            };
            let insert = format!(
                "INSERT DATA {{ {rows} GRAPH <{EX}g/pub/1> {{ <{EX}a> <{EX}p> <{EX}b> }} {extra} }}"
            );
            let (status, _, _) = recorded(
                &app,
                roles,
                Request::builder()
                    .uri("/dataset/update")
                    .method(Method::POST)
                    .header("content-type", "application/sparql-update"),
                insert,
            )
            .await?;
            assert_eq!(status, StatusCode::NO_CONTENT, "{reader} {data}");
            for (name, query, accept, large) in queries {
                for round in ["first", "again"] {
                    let request = Request::builder()
                        .uri("/dataset/query")
                        .method(Method::POST)
                        .header("accept", accept)
                        .header("content-type", "application/sparql-query");
                    let (status, bytes, frames) =
                        recorded(&app, roles, request, query.to_owned()).await?;
                    let file = format!("{reader}-{data}-{name}-{round}.txt");
                    assert_eq!(status, StatusCode::OK, "{file}");
                    if large && frames < 2 {
                        thin.push(format!("{file}: {frames} frame"));
                    }
                    files.push((file, bytes, frames));
                }
            }
            // Inside an RDF4J transaction, a triple term pending in it.
            let begin = Request::builder()
                .uri("/repositories/nrese/transactions")
                .method(Method::POST);
            let request = match roles {
                Some(roles) => begin.header("authorization", format!("Bearer {}", token(roles))),
                None => begin,
            };
            let response = app.clone().oneshot(request.body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::CREATED);
            let tx = response.headers()[axum::http::header::LOCATION]
                .to_str()?
                .to_owned();
            let update = Request::builder()
                .uri(format!("{tx}?action=UPDATE"))
                .method(Method::PUT)
                .header("content-type", "application/x-www-form-urlencoded");
            let form = serde_urlencoded::to_string([("update", pending.as_str())])?;
            let (status, _, _) = recorded(&app, roles, update, form).await?;
            assert_eq!(status, StatusCode::OK, "{reader} {data} pending update");
            let query = Request::builder()
                .uri(format!(
                    "{tx}?action=QUERY&{}",
                    serde_urlencoded::to_string([("query", all)])?
                ))
                .method(Method::PUT)
                .header("accept", json);
            let (status, bytes, frames) = recorded(&app, roles, query, String::new()).await?;
            let file = format!("{reader}-{data}-transaction-select-json.txt");
            assert_eq!(status, StatusCode::OK, "{file}");
            files.push((file, bytes, frames));
            let rollback = Request::builder().uri(tx).method(Method::DELETE);
            recorded(&app, roles, rollback, String::new()).await?;
        }
    }
    if let Some(dir) = out {
        std::fs::create_dir_all(&dir)?;
        let mut counts = String::new();
        for (file, bytes, frames) in &files {
            std::fs::write(dir.join(file), bytes)?;
            counts.push_str(&format!("{file} {frames}\n"));
        }
        std::fs::write(dir.join("frames.txt"), counts)?;
    }
    assert!(thin.is_empty(), "large results in one frame: {thin:?}");
    Ok(())
}

const ANNOTATION_PREFIXES: &str = "PREFIX : <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// The declaration a graph the writer can't read may hold.
const HIDDEN_DECLARATION: &str = ":note a owl:AnnotationProperty .";

/// Each negative construct the `owl2-ql` closure's five checks state (`cax-dw`, `cls-nothing2`,
/// `prp-irp`, `prp-asyp`, `prp-pdw`, and the ranged datatype check beside them), and each the
/// OWL 2 QL consistency assessment states beyond them (a complement, n-ary disjointness of
/// classes and of properties, disjoint data properties, a clash through a sub-property), each
/// reached only through `:note`: its name, what `g/open` holds, and the write into `g/open`.
/// (A data case declares `:note` a data property in `g/open`, so its setup is decided.)
/// Read as any property's, as the `owl2-ql` rules read it, `:note` makes each write clash.
const THROUGH_AN_ANNOTATION: [(&str, &str, &str); 12] = [
    (
        "disjoint classes, by its domain",
        ":Doc owl:disjointWith :Person . :note rdfs:domain :Doc . :alice a :Person .",
        ":alice :note :bob .",
    ),
    (
        "disjoint classes, by its range",
        ":Doc owl:disjointWith :Person . :note rdfs:range :Doc . :bob a :Person .",
        ":alice :note :bob .",
    ),
    (
        "owl:Nothing, by its domain",
        ":note rdfs:domain owl:Nothing .",
        ":alice :note :bob .",
    ),
    (
        "irreflexive",
        ":note a owl:IrreflexiveProperty .",
        ":alice :note :alice .",
    ),
    (
        "asymmetric",
        ":note a owl:AsymmetricProperty . :bob :note :alice .",
        ":alice :note :bob .",
    ),
    (
        "disjoint object properties",
        ":note owl:propertyDisjointWith :q . :alice :q :bob .",
        ":alice :note :bob .",
    ),
    (
        "a datatype range",
        ":note a owl:DatatypeProperty ; rdfs:range xsd:integer .",
        ":alice :note \"x\" .",
    ),
    (
        "a complement, by its domain",
        ":Doc rdfs:subClassOf [ owl:complementOf :Person ] . :note rdfs:domain :Doc . \
         :alice a :Person .",
        ":alice :note :bob .",
    ),
    (
        "three disjoint classes, by its domain",
        "[] a owl:AllDisjointClasses ; owl:members ( :Doc :Person :Other ) . \
         :note rdfs:domain :Doc . :alice a :Person .",
        ":alice :note :bob .",
    ),
    (
        "three disjoint object properties",
        "[] a owl:AllDisjointProperties ; owl:members ( :note :q :r ) . :alice :q :bob .",
        ":alice :note :bob .",
    ),
    (
        "disjoint data properties",
        ":note a owl:DatatypeProperty ; owl:propertyDisjointWith :d . :d a owl:DatatypeProperty . \
         :alice :d \"v\" .",
        ":alice :note \"v\" .",
    ),
    (
        "a complement, through a sub-property's domain",
        ":note rdfs:subPropertyOf :p . :p rdfs:domain :Doc . \
         :Doc rdfs:subClassOf [ owl:complementOf :Person ] . :alice a :Person .",
        ":alice :note :bob .",
    ),
];

/// The store settings the paired cases run under: the check off, and on under either
/// `gates.undecided` policy.
fn annotation_settings() -> [(nrese_store::QlConsistency, nrese_store::UndecidedPolicy); 3] {
    use nrese_store::{QlConsistency, UndecidedPolicy};
    [
        (QlConsistency::Off, UndecidedPolicy::Mark),
        (QlConsistency::On, UndecidedPolicy::Mark),
        (QlConsistency::On, UndecidedPolicy::Refuse),
    ]
}

/// Spec (reasoning-semantics.md, "Consistency" and the `owl2-ql` row: the rules, and the OWL 2
/// QL consistency assessment with them, read an annotation property's statements as any
/// property's, so a declaration in a graph a writer can't read decides none of its writes). A
/// writer that reads and writes only `g/open` writes each of [`THROUGH_AN_ANNOTATION`]'s facts
/// there: under each of [`annotation_settings`] it gets the same response (but for its request
/// id) whether or not `g/secret` declares `:note` an annotation property. With the check on, every
/// such write is refused, as each clashes; with it off, the closure's checks refuse the five
/// they state.
#[tokio::test]
async fn a_hidden_annotation_declaration_doesnt_decide_a_restricted_write_under_owl2_ql()
-> Result<(), Box<dyn std::error::Error>> {
    const POLICY: &str = r#"
default = "deny"
inferred = "supported"

[[role]]
name = "editor"
read = ["http://example.com/g/open"]
write = ["http://example.com/g/open"]
default_graph = "read"
"#;
    let open =
        |data: &str| format!("INSERT DATA {{ GRAPH <http://example.com/g/open> {{ {data} }} }}");
    let secret =
        format!("INSERT DATA {{ GRAPH <http://example.com/g/secret> {{ {HIDDEN_DECLARATION} }} }}");
    let mut wrong = Vec::new();
    for (setting, undecided) in annotation_settings() {
        for (case, data, write) in THROUGH_AN_ANNOTATION {
            let mut responses = Vec::new();
            for hidden in [false, true] {
                let app = test_app_with_store_config(
                    StoreConfig {
                        gates_undecided: undecided,
                        ..StoreConfig::default().with_ql_consistency(setting)
                    },
                    policy_of(POLICY)?,
                    ReasonerConfig::for_mode(ReasoningMode::Owl2Ql),
                )?;
                for setup in [Some(open(data)), hidden.then(|| secret.clone())]
                    .into_iter()
                    .flatten()
                {
                    let status = update(
                        &app,
                        &["nrese.admin"],
                        &format!("{ANNOTATION_PREFIXES}{setup}"),
                    )
                    .await?;
                    assert_eq!(status, StatusCode::NO_CONTENT, "{case}: setup {setup}");
                }
                let (status, body) = send(
                    &app,
                    &["editor"],
                    Method::POST,
                    "/dataset/update",
                    Some("application/sparql-update"),
                    &format!("{ANNOTATION_PREFIXES}{}", open(write)),
                )
                .await?;
                // The request id is new per request; the rest is what the writer is told.
                let mut told: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                if let Some(problem) = told.as_object_mut() {
                    problem.remove("request_id");
                }
                if setting == nrese_store::QlConsistency::On && status != StatusCode::BAD_REQUEST {
                    wrong.push(format!(
                        "{setting:?}, {undecided:?}, {case}, declared in secret {hidden}: {status} {body}"
                    ));
                }
                responses.push((status, told));
            }
            if responses[0] != responses[1] {
                wrong.push(format!(
                    "{setting:?}, {undecided:?}, {case}: told {responses:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Spec (reasoning-semantics.md, "Consistency": a published store's verdict and hold, and what
/// `/readyz` tells, follow the assessment with the check on; the assessment reads an annotation
/// property's statements as any property's). Each of [`THROUGH_AN_ANNOTATION`]'s data and
/// facts, loaded past the commit gates into `g/open` of an on-disk `owl2-ql` store and rebuilt,
/// then reopened by a server, gives the same consistency verdict and hold after the rebuild, and
/// the same `/readyz` after the reopen, whether or not `g/secret` declares `:note` an annotation
/// property, under each of [`annotation_settings`].
#[tokio::test]
async fn a_hidden_annotation_declaration_doesnt_decide_a_rebuilt_or_reopened_stores_verdict()
-> Result<(), Box<dyn std::error::Error>> {
    let mut wrong = Vec::new();
    for (setting, undecided) in annotation_settings() {
        let config = |dir: &std::path::Path| StoreConfig {
            gates_undecided: undecided,
            ..StoreConfig::on_disk(dir).with_ql_consistency(setting)
        };
        for (case, data, write) in THROUGH_AN_ANNOTATION {
            let mut observed = Vec::new();
            for hidden in [false, true] {
                let dir = tempfile::tempdir()?;
                let trig = dir.path().join("data.trig");
                let secret = if hidden {
                    format!("<http://example.com/g/secret> {{ {HIDDEN_DECLARATION} }}")
                } else {
                    String::new()
                };
                std::fs::write(
                    &trig,
                    format!(
                        "@prefix : <http://example.com/> . \
                         @prefix owl: <http://www.w3.org/2002/07/owl#> . \
                         @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> . \
                         @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n\
                         <http://example.com/g/open> {{ {data} {write} }}\n{secret}\n"
                    ),
                )?;
                let store_dir = dir.path().join("store");
                let owl2_ql = || ReasonerConfig::for_mode(ReasoningMode::Owl2Ql);
                let (loaded, rebuilt) = {
                    let state = test_state_with_store_config(
                        config(&store_dir),
                        policy_of("default = \"deny\"\n")?,
                        owl2_ql(),
                    )?;
                    let store = state.store();
                    store.bulk_load(&nrese_store::BulkLoadRequest {
                        files: vec![trig],
                        replace: false,
                        graph: nrese_store::GraphTarget::DefaultGraph,
                        invalid: None,
                    })?;
                    let loaded = (store.consistency().as_str(), store.is_quarantined());
                    store.rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)?;
                    (
                        loaded,
                        (store.consistency().as_str(), store.is_quarantined()),
                    )
                };
                let app = test_app_with_store_config(
                    config(&store_dir),
                    policy_of("default = \"deny\"\n")?,
                    owl2_ql(),
                )?;
                let response = app
                    .clone()
                    .oneshot(Request::builder().uri("/readyz").body(Body::empty())?)
                    .await?;
                let reopened = (response.status(), body_text(response).await?);
                observed.push((loaded, rebuilt, reopened));
            }
            if observed[0] != observed[1] {
                wrong.push(format!("{setting:?}, {undecided:?}, {case}: {observed:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
