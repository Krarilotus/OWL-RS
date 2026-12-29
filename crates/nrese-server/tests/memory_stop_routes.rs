//! A read stopped at the process's memory limit, on every read route that builds a reader's
//! view: never the client's fault, never the server's where nothing was done. In a process
//! of its own: the limit is process-wide, and must not stop other server tests. So is the log,
//! which names why a request was refused.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use jsonwebtoken::{EncodingKey, Header, encode};
use nrese_exec::memory::{READS_MEMORY, process_limit, set_process_limit};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_server::ai::{AiConfig, AiProviderConfig, AiSuggestionService, OpenRouterConfig};
use nrese_server::auth::{AuthConfig, JwtBearerConfig};
use nrese_server::policy::PolicyConfig;
use nrese_server::{AppState, DeploymentPosture, build_app};
use nrese_store::{DEFAULT_SHAPES_GRAPH, GateSeverity, ShaclGate, StoreConfig, StoreService};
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

[[role]]
name = "writer"
read = ["urn:graph:g1"]
write = ["urn:graph:g1"]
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
    app_with(dir, config, AiSuggestionService::disabled())
}

/// [`app_over`] with `ai` for its query suggestions.
fn app_with(
    dir: &std::path::Path,
    config: StoreConfig,
    ai: AiSuggestionService,
) -> TestResult<(axum::Router, StoreService)> {
    let (app, store, _) = served(dir, config, ai)?;
    Ok((app, store))
}

/// [`app_with`], with the app's state.
fn served(
    dir: &std::path::Path,
    config: StoreConfig,
    ai: AiSuggestionService,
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
        ai,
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

/// What this process logs from [`keep_the_log`] on.
static LOG: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

/// Writes to [`LOG`].
struct Kept;

impl std::io::Write for Kept {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        LOG.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Logs to [`LOG`], from every thread, what `serve` logs by default.
fn keep_the_log() {
    static KEPT: std::sync::Once = std::sync::Once::new();
    KEPT.call_once(|| {
        tracing_subscriber::fmt()
            .with_env_filter("info")
            .with_target(false)
            .with_ansi(false)
            .compact()
            .with_writer(|| Kept)
            .init();
    });
}

/// [`send`], with the error lines the request left in the log.
async fn logged(
    app: &axum::Router,
    roles: &[&str],
    method: Method,
    uri: &str,
    body: Option<(&str, &str)>,
) -> TestResult<(StatusCode, String, Vec<String>)> {
    LOG.lock().unwrap().clear();
    let (status, _, answer) = send(app, roles, method, uri, body).await?;
    let log = String::from_utf8(std::mem::take(&mut *LOG.lock().unwrap()))?;
    let errors = log.lines().filter(|line| line.contains("ERROR"));
    Ok((status, answer, errors.map(str::to_owned).collect()))
}

/// Spec: a request refused for memory, or because the stored shapes don't compile, leaves one
/// error line in the server's log, and it names the cause, also where the answer keeps the
/// cause from a user who may not read the shapes. One line a request, so that many refused
/// requests don't log more than they need.
#[test]
fn the_log_names_why_a_request_was_refused_once() -> TestResult {
    alone(refusals_in_the_log())
}

async fn refusals_in_the_log() -> TestResult {
    if !READS_MEMORY {
        return Ok(());
    }
    keep_the_log();
    let update = "/dataset/update";
    let sparql = "application/sparql-update";

    let dir = tempfile::tempdir()?;
    let (limited, _) = app(dir.path())?;
    loaded(&limited).await?;
    let ask = "ASK { <urn:ex:a> a <urn:ex:D> }";
    let ask = Some(("application/sparql-query", ask));
    let restore = Restore(process_limit());
    set_process_limit(1);
    let read = logged(&limited, READER, Method::POST, "/dataset/query", ask).await?;
    drop(restore);

    let (shared, _) = app_over(
        dir.path(),
        StoreConfig {
            total_query_memory_bytes: 64 << 10,
            ..StoreConfig::in_memory()
        },
    )?;
    let statements: String = (0..20_000)
        .map(|i| format!("<urn:ex:s{i}> <urn:ex:p> <urn:ex:o{i}> . "))
        .collect();
    let large = format!("INSERT DATA {{ {statements} }}");
    let large = Some((sparql, large.as_str()));
    let write = logged(&shared, ADMIN, Method::POST, update, large).await?;

    let (gated, _) = app_over(
        dir.path(),
        StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            ..StoreConfig::in_memory()
        },
    )?;
    let shapes = "@prefix sh: <http://www.w3.org/ns/shacl#> .
        <urn:ex:Broken> a sh:PropertyShape ; sh:targetNode <urn:ex:a> ; sh:path \"bad\" .";
    let shapes = Some(("text/turtle", shapes));
    let import = format!(
        "{REPOSITORY}/import?graph={}",
        DEFAULT_SHAPES_GRAPH.replace('#', "%23")
    );
    let (status, _, body) = send(&gated, ADMIN, Method::POST, &import, shapes).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let small = "INSERT DATA { GRAPH <urn:graph:g1> { <urn:ex:c> a <urn:ex:C> } }";
    let small = Some((sparql, small));
    let told = logged(&gated, ADMIN, Method::POST, update, small).await?;
    let not_told = logged(&gated, &["writer"], Method::POST, update, small).await?;

    let broken = "shape <urn:ex:Broken>: sh:path isn't an IRI or a path";
    let shared_memory = "the server's query memory is in use";
    let cases = [
        ("a read at the process's limit", &read, AT_THE_LIMIT),
        ("a write past the shared memory", &write, shared_memory),
        ("a write, the shapes shown", &told, broken),
        ("a write, the shapes not shown", &not_told, broken),
    ];
    let wrong: Vec<String> = cases
        .iter()
        .filter(|(_, (_, _, errors), cause)| errors.len() != 1 || !errors[0].contains(cause))
        .map(|(case, (status, _, errors), _)| format!("{case} ({status}): {errors:?}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "not one error line naming the cause: {wrong:#?}"
    );
    // The answers: the statuses, and the cause told to all but the user it is kept from.
    let answers = cases.map(|(_, (status, body, _), cause)| (*status, body.contains(cause)));
    assert_eq!(
        answers,
        [
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::CONFLICT, true),
            (StatusCode::BAD_REQUEST, false),
        ]
    );
    Ok(())
}

/// Spec: every write is refused while the stored shapes don't compile, so the line each leaves
/// is bounded: it names ten problems and says how many more there are.
#[test]
fn a_refused_writes_line_names_ten_shape_problems_and_counts_the_rest() -> TestResult {
    alone(many_broken_shapes())
}

async fn many_broken_shapes() -> TestResult {
    let broken: String = (0..25)
        .map(|i| format!("<urn:ex:Broken{i}> a sh:PropertyShape ; sh:path \"bad\" .\n"))
        .collect();
    let (_, _, errors) = write_over(&broken, &["writer"]).await?;
    let named: Vec<usize> = errors
        .iter()
        .map(|line| line.matches("shape <urn:ex:Broken").count())
        .collect();
    assert_eq!(named, [10], "{errors:?}");
    assert!(errors[0].contains("; and 15 more"), "{errors:?}");
    Ok(())
}

/// Spec: that line is one line of bounded length whatever the stored shapes say. A line break
/// in a problem (here one a query's IRI holds escaped) is shown escaped, and a problem as long
/// as a shape's name makes it is cut and marked. The answer to a user who may read the shapes
/// tells it whole.
#[test]
fn a_shape_problem_neither_breaks_nor_floods_the_log_line() -> TestResult {
    alone(unruly_shapes())
}

async fn unruly_shapes() -> TestResult {
    let long = format!("<urn:ex:Long{}>", "n".repeat(20_000));
    let shapes = format!(
        r#"{long} a sh:PropertyShape ; sh:path "bad" .
        <urn:ex:Breaks> a sh:NodeShape ; sh:sparql [ sh:select
            "SELECT $this WHERE {{ $this <urn:a\\u000AERROR\\u0020forged> 1 }}" ] ."#
    );
    let (status, answer, errors) = write_over(&shapes, ADMIN).await?;
    let lengths: Vec<usize> = errors.iter().map(String::len).collect();
    assert_eq!(errors.len(), 1, "error lines of {lengths:?} bytes");
    assert!(lengths[0] < 2_000, "a line of {lengths:?} bytes");
    let escaped = r"<urn:a\nERROR forged> is not an absolute IRI";
    assert!(errors[0].contains(escaped), "{errors:?}");
    assert!(errors[0].contains("shape <urn:ex:Longnnn"), "{errors:?}");
    assert!(errors[0].contains("nnn…"), "{errors:?}");
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(answer.contains(&long), "the answer cuts the name");
    Ok(())
}

/// A write by `roles` to a store that holds `shapes`, which don't compile: [`logged`].
async fn write_over(shapes: &str, roles: &[&str]) -> TestResult<(StatusCode, String, Vec<String>)> {
    keep_the_log();
    let dir = tempfile::tempdir()?;
    let (gated, _) = app_over(
        dir.path(),
        StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            ..StoreConfig::in_memory()
        },
    )?;
    let shapes = format!("@prefix sh: <http://www.w3.org/ns/shacl#> .\n{shapes}");
    let import = format!(
        "{REPOSITORY}/import?graph={}",
        DEFAULT_SHAPES_GRAPH.replace('#', "%23")
    );
    let shapes = Some(("text/turtle", shapes.as_str()));
    let (status, _, body) = send(&gated, ADMIN, Method::POST, &import, shapes).await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    let write = "INSERT DATA { GRAPH <urn:graph:g1> { <urn:ex:c> a <urn:ex:C> } }";
    let write = Some(("application/sparql-update", write));
    logged(&gated, roles, Method::POST, "/dataset/update", write).await
}

/// Spec: the log names a refusal's cause only where the server wrote it. What another service
/// answered (here the provider of query suggestions, whose error may repeat the prompt and
/// break lines) is told to the client that asked, and stays out of the log: one warning, and no
/// error of the server's.
#[test]
fn what_another_service_answered_is_not_logged() -> TestResult {
    alone(provider_failure())
}

async fn provider_failure() -> TestResult {
    const ANSWERED: &str = "quota used up\nERROR the-provider-wrote-this";
    keep_the_log();
    let provider = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let api_base = format!("http://{}", provider.local_addr()?);
    tokio::spawn(async move {
        let answer = || async { (StatusCode::TOO_MANY_REQUESTS, ANSWERED) };
        axum::serve(provider, axum::Router::new().fallback(answer)).await
    });
    let ai = AiSuggestionService::new(AiConfig {
        enabled: true,
        provider: AiProviderConfig::OpenRouter(OpenRouterConfig {
            api_key: "key".to_owned(),
            api_base,
            site_url: None,
            app_name: None,
        }),
        ..AiConfig::default()
    })?;
    let dir = tempfile::tempdir()?;
    let (app, _) = app_with(dir.path(), StoreConfig::in_memory(), ai)?;

    LOG.lock().unwrap().clear();
    let (status, _, answer) = send(
        &app,
        ADMIN,
        Method::POST,
        "/api/v1/ai/query-suggestions",
        Some(("application/json", r#"{"prompt":"classes"}"#)),
    )
    .await?;
    let log = String::from_utf8(std::mem::take(&mut *LOG.lock().unwrap()))?;
    assert!(!log.contains("the-provider-wrote-this"), "{log}");
    let of = |level| log.lines().filter(|line| line.contains(level)).count();
    assert_eq!([of("ERROR"), of("WARN")], [0, 1], "{log}");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(answer.contains("the-provider-wrote-this"), "{answer}");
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
    assert!(
        !root.join("~trash-~made").exists(),
        "its staging folder stayed"
    );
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
    keep_the_log();
    let dir = tempfile::tempdir()?;
    let (app, store, state) = served(
        dir.path(),
        StoreConfig::in_memory(),
        AiSuggestionService::disabled(),
    )?;
    let clash = "<urn:ex:A> <http://www.w3.org/2002/07/owl#disjointWith> <urn:ex:B> .\n\
                 <urn:ex:x> a <urn:ex:A> , <urn:ex:B> .\n";
    let uri = "/api/v1/repositories/nrese/import";
    send(&app, ADMIN, Method::POST, uri, Some(("text/turtle", clash))).await?;
    assert!(state.is_quarantined(), "setup: the import's clash");
    let before = store.current_revision();
    LOG.lock().unwrap().clear();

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
    let log = String::from_utf8(std::mem::take(&mut *LOG.lock().unwrap()))?;
    let told = "revalidation after a commit in quarantine failed";
    let lines: Vec<&str> = log.lines().filter(|line| line.contains(told)).collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains(AT_THE_LIMIT), "{log}");
    Ok(())
}
