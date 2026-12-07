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

/// One test at a time: the limit is the process's, and one test's limit would stop
/// another's setup.
static LIMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The process's limit as it was, set again when dropped.
struct Restore(Option<u64>);

impl Drop for Restore {
    fn drop(&mut self) {
        set_process_limit(self.0.unwrap_or(0));
    }
}

/// `test` alone in this process, on a runtime of its own.
fn alone(test: impl std::future::Future<Output = TestResult>) -> TestResult {
    let _alone = LIMIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(test)
}

/// The app over an in-memory store under owl2-rl, the policy written to `dir`, and its
/// store.
fn app(dir: &std::path::Path) -> TestResult<(axum::Router, StoreService)> {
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
        store.clone(),
        ReasonerService::new(reasoner),
        policy,
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    );
    state.mark_ready();
    Ok((build_app(state), store))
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
#[test]
fn a_read_stopped_at_the_process_limit_is_busy_on_every_route() -> TestResult {
    alone(reads())
}

async fn reads() -> TestResult {
    if !READS_MEMORY {
        // No process limit can be enforced on this target: nothing to stop.
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, _) = app(dir.path())?;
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

/// Spec (`docs/ops/http-api.md`, the 503 row): a rematerialisation the process's memory
/// limit stops publishes nothing, and is the server being busy: 503 with `Retry-After`.
#[test]
fn a_rematerialisation_stopped_at_the_process_limit_is_busy() -> TestResult {
    alone(rematerialisation())
}

async fn rematerialisation() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    let (status, _, body) = send(
        &app,
        ADMIN,
        Method::POST,
        "/dataset/update",
        Some(("application/sparql-update", DATA)),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let before = store.current_revision();
    let _restore = Restore(process_limit());
    set_process_limit(1);
    let (status, retry, body) = send(
        &app,
        ADMIN,
        Method::POST,
        "/api/v1/repositories/nrese/reasoning/rematerialise",
        None,
    )
    .await?;
    // The premise: it was stopped at the limit, and published nothing.
    assert!(
        body.contains(AT_THE_LIMIT),
        "the rematerialisation wasn't stopped at the limit: {status} {body}"
    );
    assert_eq!(store.current_revision(), before, "a stopped run published");
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "a rematerialisation stopped at the limit: {body}"
    );
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, the 503 row): an import that published nothing (an
/// identical strict append) and whose reasoning was then stopped at the process's memory
/// limit is the server being busy, 503 with `Retry-After`; not 500 with "Don't send it
/// again", which is for a load that was published.
#[test]
fn an_import_that_published_nothing_and_was_stopped_reasoning_is_busy() -> TestResult {
    alone(import())
}

async fn import() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    let uri = "/api/v1/repositories/nrese/import?invalid=strict";
    let data = "<urn:ex:a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:ex:C> .\n";
    let (status, _, body) = send(
        &app,
        ADMIN,
        Method::POST,
        uri,
        Some(("application/n-triples", data)),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = store.current_revision();
    let _restore = Restore(process_limit());
    set_process_limit(1);
    let (status, retry, body) = send(
        &app,
        ADMIN,
        Method::POST,
        uri,
        Some(("application/n-triples", data)),
    )
    .await?;
    // The premise: the load published nothing, and its reasoning was stopped at the limit.
    assert_eq!(
        store.current_revision(),
        before,
        "the identical append published"
    );
    assert!(
        body.contains(AT_THE_LIMIT),
        "the import's reasoning wasn't stopped at the limit: {status} {body}"
    );
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "an import that published nothing, stopped at the limit: {body}"
    );
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, the load's answers: a load whose quarantine was kept isn't
/// sent again; the 503 row is for nothing done): a lenient import of only invalid
/// statements publishes no revision but records its quarantine durably; its reasoning then
/// stopped at the process's memory limit is 500 with "Don't send it again", not 503: sent
/// again, it would quarantine the same statements twice.
#[test]
fn an_import_that_only_quarantined_and_was_stopped_reasoning_is_not_sent_again() -> TestResult {
    alone(quarantined_import())
}

async fn quarantined_import() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    let (status, _, body) = send(
        &app,
        ADMIN,
        Method::POST,
        "/dataset/update",
        Some(("application/sparql-update", DATA)),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let before = store.current_revision();
    let listed = |store: &StoreService| -> TestResult<Vec<String>> {
        Ok(store
            .quarantine()
            .list(&nrese_store::QuarantineFilter::default())?
            .into_iter()
            .map(|item| item.statement.load)
            .collect())
    };
    let loads = listed(&store)?;
    let _restore = Restore(process_limit());
    set_process_limit(1);
    let (status, _, body) = send(
        &app,
        ADMIN,
        Method::POST,
        "/api/v1/repositories/nrese/import?invalid=quarantine",
        Some(("application/n-triples", "this is not a statement\n")),
    )
    .await?;
    // The premise: no revision published, a quarantine load recorded, and the reasoning
    // stopped at the limit.
    assert_eq!(store.current_revision(), before, "the import published");
    assert!(
        listed(&store)?.iter().any(|load| !loads.contains(load)),
        "the import quarantined nothing: {status} {body}"
    );
    assert!(
        body.contains(AT_THE_LIMIT),
        "the import's reasoning wasn't stopped at the limit: {status} {body}"
    );
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains("Don't send it again"), "{body}");
    Ok(())
}
