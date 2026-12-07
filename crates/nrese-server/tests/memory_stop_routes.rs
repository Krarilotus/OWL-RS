//! A read stopped at the process's memory limit, on every read route that builds a reader's
//! view: never the client's fault, never the server's where nothing was done. In a process
//! of its own: the limit is process-wide, and must not stop other server tests.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use jsonwebtoken::{EncodingKey, Header, encode};
use nrese_exec::memory::{READS_MEMORY, process_limit, set_process_limit};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_server::ai::AiSuggestionService;
use nrese_server::auth::{AuthConfig, JwtBearerConfig};
use nrese_server::policy::PolicyConfig;
use nrese_server::{AppState, DeploymentPosture, build_app};
use nrese_store::{StoreConfig, StoreService};
use serde::Serialize;
use tower::util::ServiceExt;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// A reader of `urn:graph:g1` and the default graph, shown every inference: its reads build
/// a view of what the graphs it can't read assert.
const POLICY: &str = r#"
default = "deny"
inferred = "visible"

[[role]]
name = "one"
read = ["urn:graph:g1"]
default_graph = "read"
"#;
const READER: &[&str] = &["nrese.read", "one"];
const ADMIN: &[&str] = &["nrese.admin"];
const DATA: &str = "PREFIX ex: <urn:ex:> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
    INSERT DATA { ex:C rdfs:subClassOf ex:D .
        GRAPH <urn:graph:g1> { ex:a a ex:C } GRAPH <urn:graph:g2> { ex:b a ex:C } }";
/// What the store's stop at the limit says (`StoreError::ProcessMemoryLimit`).
const AT_THE_LIMIT: &str = "at the process's memory limit";

#[derive(Serialize)]
struct Claims {
    exp: usize,
    roles: Vec<String>,
}

fn token(roles: &[&str]) -> String {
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

fn app(dir: &std::path::Path) -> TestResult<axum::Router> {
    let path = dir.join("access.toml");
    std::fs::write(&path, POLICY)?;
    let policy = PolicyConfig {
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
    };
    let reasoner = ReasonerConfig::for_mode(ReasoningMode::Owl2Rl);
    let store = StoreService::new(StoreConfig::in_memory())?;
    if let Some(program) = reasoner.materialised_program() {
        store.rematerialise(&program)?;
    }
    let state = AppState::new(
        store,
        ReasonerService::new(reasoner),
        policy,
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    );
    state.mark_ready();
    Ok(build_app(state))
}

/// `roles`' request: its status, whether it says when to try again, and its body.
async fn send(
    app: &axum::Router,
    roles: &[&str],
    method: Method,
    uri: &str,
    body: Option<(&str, &str)>,
) -> TestResult<(StatusCode, bool, String)> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(roles)));
    let body = match body {
        Some((content_type, body)) => {
            request = request.header(header::CONTENT_TYPE, content_type);
            Body::from(body.to_owned())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(request.body(body)?).await?;
    let status = response.status();
    let retry = response.headers().contains_key(header::RETRY_AFTER);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, retry, String::from_utf8(bytes.to_vec())?))
}

/// Spec (`docs/ops/http-api.md`, the 503 row): a read stopped at the process's memory limit
/// is the server being busy: 503 with `Retry-After`, the same read may succeed later. Not
/// 400 (the client's fault) nor 500 (the server's). The routes: a Graph Store `GET` and
/// `HEAD`, and a query, each by a reader whose view of the data is built at the read.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_stopped_at_the_process_limit_is_busy_on_every_route() -> TestResult {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_process_limit(self.0.unwrap_or(0));
        }
    }
    if !READS_MEMORY {
        // No process limit can be enforced on this target: nothing to stop.
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let app = app(dir.path())?;
    let (status, _, body) = send(
        &app,
        ADMIN,
        Method::POST,
        "/dataset/update",
        Some(("application/sparql-update", DATA)),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let _restore = Restore(process_limit());
    set_process_limit(1);
    let graph = "/dataset/data?graph=urn%3Agraph%3Ag1";
    let ask = "PREFIX ex: <urn:ex:> ASK { ex:a a ex:D }";
    let mut wrong = Vec::new();
    let (get_status, get_retry, get_body) = send(&app, READER, Method::GET, graph, None).await?;
    // The premise: the read was stopped at the limit, as its body says.
    assert!(
        get_body.contains(AT_THE_LIMIT),
        "the Graph Store GET wasn't stopped at the limit: {get_status} {get_body}"
    );
    if (get_status, get_retry) != (StatusCode::SERVICE_UNAVAILABLE, true) {
        wrong.push(format!(
            "Graph Store GET: {get_status}, Retry-After {get_retry}"
        ));
    }
    // HEAD has no body to name its cause: the GET's stop, just met on the same view.
    let (head_status, head_retry, _) = send(&app, READER, Method::HEAD, graph, None).await?;
    if (head_status, head_retry) != (StatusCode::SERVICE_UNAVAILABLE, true) {
        wrong.push(format!(
            "Graph Store HEAD: {head_status}, Retry-After {head_retry}"
        ));
    }
    let (query_status, query_retry, query_body) = send(
        &app,
        READER,
        Method::POST,
        "/dataset/query",
        Some(("application/sparql-query", ask)),
    )
    .await?;
    assert!(
        query_body.contains(AT_THE_LIMIT),
        "the query wasn't stopped at the limit: {query_status} {query_body}"
    );
    if (query_status, query_retry) != (StatusCode::SERVICE_UNAVAILABLE, true) {
        wrong.push(format!("query: {query_status}, Retry-After {query_retry}"));
    }
    assert!(
        wrong.is_empty(),
        "a read stopped at the limit answered otherwise than busy: {wrong:?}"
    );
    Ok(())
}
