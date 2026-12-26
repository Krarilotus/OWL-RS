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
    app_over(dir, StoreConfig::in_memory())
}

/// [`app`] over a store of `config`.
fn app_over(
    dir: &std::path::Path,
    config: StoreConfig,
) -> TestResult<(axum::Router, StoreService)> {
    let (app, store, _) = served(dir, config)?;
    Ok((app, store))
}

/// [`app_over`], with the app's state.
fn served(
    dir: &std::path::Path,
    config: StoreConfig,
) -> TestResult<(axum::Router, StoreService, AppState)> {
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
    let store = StoreService::new(config)?;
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
    Ok((build_app(state.clone()), store, state))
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
    assert!(body.contains("nothing was applied"), "{body}");
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, the import's answers): an import whose load was published and
/// whose reasoning was then stopped at the process's memory limit is 500 with the published
/// revision and "Don't send it again", and doesn't say that nothing was applied.
#[test]
fn an_import_that_was_published_and_stopped_reasoning_says_that_it_is_in() -> TestResult {
    alone(published_import())
}

async fn published_import() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    loaded(&app).await?;
    let before = store.current_revision();
    let (status, _, body) = at_the_lowest_limit(
        &app,
        Method::POST,
        "/api/v1/repositories/nrese/import",
        Some((
            "application/n-triples",
            "<urn:ex:n> <urn:ex:p> <urn:ex:o> .\n",
        )),
    )
    .await?;
    // The premise: the load is in, and its reasoning was stopped at the limit.
    let revision = store.current_revision();
    assert!(revision > before, "nothing published: {status} {body}");
    assert!(body.contains(AT_THE_LIMIT), "{status} {body}");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let told = format!("published revision {revision}");
    assert!(body.contains(&told), "{body}");
    assert!(body.contains("Don't send it again"), "{body}");
    assert!(!body.contains("nothing was applied"), "{body}");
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

/// What this process logs at `ERROR` once [`quarantined_write`] listens.
static LOG: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

struct Logged;

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        LOG.lock().expect("the log").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Spec (`docs/spec/reasoning-semantics.md`, a store in quarantine: the commit stands and is
/// answered as a success, also where the check after it fails): a write that is in, and whose
/// check of the whole store was then stopped at the process's memory limit, is 204. The store
/// is still in quarantine, and the log says why the check failed.
#[test]
fn a_write_in_quarantine_is_a_success_though_the_check_after_it_is_stopped() -> TestResult {
    alone(quarantined_write())
}

async fn quarantined_write() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    const DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::ERROR)
            .with_ansi(false)
            .with_writer(|| Logged)
            .finish(),
    )?;
    let dir = tempfile::tempdir()?;
    let (app, store, state) = served(dir.path(), StoreConfig::in_memory())?;
    let clash = "<urn:ex:A> <http://www.w3.org/2002/07/owl#disjointWith> <urn:ex:B> .\n\
                 <urn:ex:x> a <urn:ex:A> , <urn:ex:B> .\n";
    let uri = "/api/v1/repositories/nrese/import";
    send(&app, ADMIN, Method::POST, uri, Some(("text/turtle", clash))).await?;
    assert!(state.is_quarantined(), "setup: the import's clash");
    let before = store.current_revision();
    LOG.lock().expect("the log").clear();

    // The limit is reached after the write's own checks: the write is held at its claim.
    let hold = state.pipeline().hold_before_commit_claim();
    let writer = app.clone();
    let write = tokio::spawn(async move {
        let repair = "DELETE DATA { <urn:ex:x> a <urn:ex:B> }";
        let update = Some(("application/sparql-update", repair));
        send(&writer, ADMIN, Method::POST, "/dataset/update", update)
            .await
            .map_err(|error| error.to_string())
    });
    hold.wait(DEADLINE);
    let answer = {
        let _restore = Restore(process_limit());
        set_process_limit(1);
        assert!(hold.release(DEADLINE), "the write resumed by itself");
        write.await??
    };

    let (status, _, body) = answer;
    assert_eq!((status, body.as_str()), (StatusCode::NO_CONTENT, ""));
    assert_eq!(store.current_revision(), before + 1, "the write is in");
    let left = store.execute_query_str("ASK { <urn:ex:x> a <urn:ex:B> }")?;
    let left = String::from_utf8(left.payload)?;
    assert!(left.contains("false"), "the write is in: {left}");
    // The data is repaired: only a check that ended would have let the store out.
    assert!(state.is_quarantined(), "the check after the write ended");
    let (status, _, body) = send(&app, ADMIN, Method::GET, "/readyz", None).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("quarantined"), "{body}");
    let log = String::from_utf8(std::mem::take(&mut *LOG.lock().expect("the log")))?;
    let told = "revalidation after a commit in quarantine failed";
    let lines: Vec<&str> = log.lines().filter(|line| line.contains(told)).collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains(AT_THE_LIMIT), "{log}");
    Ok(())
}

/// The default repository, through the engine API.
const REPOSITORY: &str = "/api/v1/repositories/nrese";
/// A user rule, uploaded as a file.
const RULES: &str = "@prefix : <urn:ex:> .\n{ ?x :parent ?y } => { ?y :child ?x } .\n";

/// `DATA`, written by an administrator.
async fn loaded(app: &axum::Router) -> TestResult {
    let update = Some(("application/sparql-update", DATA));
    let (status, _, body) = send(app, ADMIN, Method::POST, "/dataset/update", update).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    Ok(())
}

/// An administrator's request sent with the process's limit at its lowest, set back as it
/// was once answered.
async fn at_the_lowest_limit(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<(&str, &str)>,
) -> TestResult<(StatusCode, bool, String)> {
    let _restore = Restore(process_limit());
    set_process_limit(1);
    send(app, ADMIN, method, uri, body).await
}

/// The default repository goes on as it was: its reasoning still `reasoning`, and a write
/// published through its write path.
async fn goes_on_as_it_was(
    app: &axum::Router,
    store: &StoreService,
    reasoning: &str,
) -> TestResult {
    let (status, _, body) = send(app, ADMIN, Method::GET, REPOSITORY, None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(
        view["reasoning"], reasoning,
        "the reasoning changed: {body}"
    );
    let before = store.current_revision();
    let insert = "INSERT DATA { <urn:ex:c> a <urn:ex:C> }";
    let update = Some(("application/sparql-update", insert));
    let (status, _, body) = send(app, ADMIN, Method::POST, "/dataset/update", update).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "no write path: {body}");
    assert_ne!(
        store.current_revision(),
        before,
        "the write published nothing"
    );
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, the repository's `PATCH` and the busy row): a change of a
/// repository's reasoning that the process's memory limit stops before its inferences are
/// published publishes nothing, leaves the earlier reasoning and write path in effect, and is
/// the server being busy, with `Retry-After`; not a server fault.
#[test]
fn a_reasoning_change_stopped_at_the_process_limit_is_busy() -> TestResult {
    alone(reasoning_change())
}

async fn reasoning_change() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    loaded(&app).await?;
    let before = store.current_revision();
    let change = Some(("application/json", r#"{"reasoning": "rdfs"}"#));
    let (status, retry, body) =
        at_the_lowest_limit(&app, Method::PATCH, REPOSITORY, change).await?;
    // The premise: it was stopped at the limit, and published nothing.
    assert!(
        body.contains(AT_THE_LIMIT),
        "the reasoning change wasn't stopped at the limit: {status} {body}"
    );
    assert_eq!(
        store.current_revision(),
        before,
        "a stopped change published"
    );
    goes_on_as_it_was(&app, &store, "owl2-rl").await?;
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "a reasoning change stopped at the limit: {body}"
    );
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, a repository's rules and the busy row): an upload of user
/// rules that the process's memory limit stops publishes nothing, stores no rules, leaves the
/// earlier reasoning and write path in effect, and is the server being busy, with
/// `Retry-After`.
#[test]
fn a_rules_upload_stopped_at_the_process_limit_is_busy() -> TestResult {
    alone(rules_upload())
}

async fn rules_upload() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    loaded(&app).await?;
    let before = store.current_revision();
    let uri = format!("{REPOSITORY}/rules?name=family.n3");
    let rules = Some(("text/n3", RULES));
    let (status, retry, body) = at_the_lowest_limit(&app, Method::PUT, &uri, rules).await?;
    // The premise: it was stopped at the limit, and published nothing.
    assert!(
        body.contains(AT_THE_LIMIT),
        "the rules upload wasn't stopped at the limit: {status} {body}"
    );
    assert_eq!(
        store.current_revision(),
        before,
        "a stopped upload published"
    );
    let rules_uri = format!("{REPOSITORY}/rules");
    let (stored, _, text) = send(&app, ADMIN, Method::GET, &rules_uri, None).await?;
    assert_eq!(
        stored,
        StatusCode::NOT_FOUND,
        "stopped rules were stored: {text}"
    );
    goes_on_as_it_was(&app, &store, "owl2-rl").await?;
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "a rules upload stopped at the limit: {body}"
    );
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, a repository's rules and the busy row): a removal of user
/// rules that the process's memory limit stops publishes nothing, keeps the rules, leaves the
/// earlier reasoning and write path in effect, and is the server being busy, with
/// `Retry-After`.
#[test]
fn a_rules_removal_stopped_at_the_process_limit_is_busy() -> TestResult {
    alone(rules_removal())
}

async fn rules_removal() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let (app, store) = app(dir.path())?;
    loaded(&app).await?;
    let upload = format!("{REPOSITORY}/rules?name=family.n3");
    let rules = Some(("text/n3", RULES));
    let (status, _, body) = send(&app, ADMIN, Method::PUT, &upload, rules).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = store.current_revision();
    let rules_uri = format!("{REPOSITORY}/rules");
    let (status, retry, body) = at_the_lowest_limit(&app, Method::DELETE, &rules_uri, None).await?;
    // The premise: it was stopped at the limit, and published nothing.
    assert!(
        body.contains(AT_THE_LIMIT),
        "the rules removal wasn't stopped at the limit: {status} {body}"
    );
    assert_eq!(
        store.current_revision(),
        before,
        "a stopped removal published"
    );
    let (kept, _, text) = send(&app, ADMIN, Method::GET, &rules_uri, None).await?;
    assert_eq!(kept, StatusCode::OK, "the rules are gone: {text}");
    let kept: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(kept["name"], "family.n3", "{text}");
    goes_on_as_it_was(&app, &store, "owl2-rl").await?;
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "a rules removal stopped at the limit: {body}"
    );
    Ok(())
}

/// A repository's creation that the process's memory limit stops, by `method` at `uri`: the
/// premise (stopped at the limit) and what it leaves (no repository, the id free: the same
/// request then creates it, answering `created`); its answer as stopped.
async fn stopped_creation(
    method: Method,
    uri: &str,
    created: StatusCode,
) -> TestResult<(StatusCode, bool, String)> {
    let dir = tempfile::tempdir()?;
    let (app, _) = app_over(dir.path(), StoreConfig::on_disk(dir.path().join("data")))?;
    let (status, retry, body) = at_the_lowest_limit(&app, method.clone(), uri, None).await?;
    // The premise: its new store's inferences were stopped at the limit.
    assert!(
        body.contains(AT_THE_LIMIT),
        "the creation wasn't stopped at the limit: {status} {body}"
    );
    let made = "/api/v1/repositories/made";
    let (found, _, text) = send(&app, ADMIN, Method::GET, made, None).await?;
    assert_eq!(
        found,
        StatusCode::NOT_FOUND,
        "a stopped creation made it: {text}"
    );
    // Its files are durably gone: no directory, and no tombstone keeping the id taken.
    let root = dir.path().join("data").join("repositories");
    assert!(!root.join("made").exists(), "its directory stayed");
    assert!(!root.join("~deleted-made").exists(), "its tombstone stayed");
    let (again, _, text) = send(&app, ADMIN, method, uri, None).await?;
    assert_eq!(again, created, "the id isn't free again: {text}");
    Ok((status, retry, body))
}

/// Spec (`docs/ops/http-api.md`, the repository's `PUT` and the busy row): a creation that
/// the process's memory limit stops makes nothing, leaves the id free, and is the server being
/// busy, with `Retry-After`; not a server fault.
#[test]
fn a_creation_stopped_at_the_process_limit_is_busy() -> TestResult {
    alone(creation())
}

async fn creation() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let uri = "/api/v1/repositories/made";
    let (status, retry, body) = stopped_creation(Method::PUT, uri, StatusCode::CREATED).await?;
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "a creation stopped at the limit: {body}"
    );
    Ok(())
}

/// Spec (`docs/ops/http-api.md`, the busy row; RDF4J's repository creation): a creation by
/// the RDF4J protocol that the process's memory limit stops makes nothing, leaves the id free,
/// and is the server being busy, with `Retry-After`.
#[test]
fn an_rdf4j_creation_stopped_at_the_process_limit_is_busy() -> TestResult {
    alone(rdf4j_creation())
}

async fn rdf4j_creation() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    let uri = "/repositories/made";
    let (status, retry, body) = stopped_creation(Method::PUT, uri, StatusCode::NO_CONTENT).await?;
    assert_eq!(
        (status, retry),
        (StatusCode::SERVICE_UNAVAILABLE, true),
        "an RDF4J creation stopped at the limit: {body}"
    );
    Ok(())
}
