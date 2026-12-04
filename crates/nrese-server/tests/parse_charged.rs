//! Spec: what reading a request's text holds is charged to the request's memory envelope.
//! Each case reads one text twice: once with room, where what it holds beyond its charge
//! stays within a constant per byte of the text; and once within a limit, where it is
//! refused with the memory refusal (never a syntax error) and the server goes on answering.
//! Measured (`nrese_exec::measure`, every thread counts), so this file is a test binary of
//! its own, and each case runs alone in a process of its own.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use nrese_exec::measure;
use nrese_reasoner::ReasonerService;
use nrese_server::ai::AiSuggestionService;
use nrese_server::policy::PolicyConfig;
use nrese_server::{AppState, DeploymentPosture, build_app};
use nrese_store::{StoreConfig, StoreService};
use tower::util::ServiceExt;

#[global_allocator]
static ALLOCATOR: measure::Measured<std::alloc::System> = measure::Measured(std::alloc::System);

/// Names in each text.
const NAMES: usize = 4_000;
/// What reading may hold beyond its charge, per byte of the text.
const PER_BYTE: usize = 32;
/// What a request through the server holds whatever its text: its machinery.
const MACHINERY: usize = 2 << 20;
/// The limit the second reading runs within.
const LIMIT: usize = 1 << 20;

const S: &str = "<http://example.org/s>";
const P: &str = "<http://example.org/p>";

fn namespace() -> String {
    format!("http://example.org/{}/", "n".repeat(4_096))
}

fn each(n: usize, item: impl Fn(usize) -> String, between: &str) -> String {
    (1..=n).map(item).collect::<Vec<_>>().join(between)
}

#[derive(Clone)]
struct Call {
    method: Method,
    uri: String,
    content_type: Option<&'static str>,
    body: String,
}

fn call(method: Method, path: &str, content_type: Option<&'static str>, body: String) -> Call {
    Call {
        method,
        uri: format!("/api/v1/repositories/nrese{path}"),
        content_type,
        body,
    }
}

struct Server {
    store: StoreService,
    app: axum::Router,
    runtime: tokio::runtime::Runtime,
}

/// A server whose requests share a budget (`limit`, else 1 GiB), each within `limit` too.
fn server(limit: Option<usize>) -> Server {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes: limit.unwrap_or(1 << 30),
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let mut policy = PolicyConfig::default();
    if let Some(limit) = limit {
        policy.limits.max_query_memory_bytes = limit;
    }
    let state = AppState::new(
        store.clone(),
        ReasonerService::new(Default::default()),
        policy,
        AiSuggestionService::disabled(),
        DeploymentPosture::OpenWorkbench,
    );
    state.mark_ready();
    Server {
        store,
        app: build_app(state),
        runtime,
    }
}

impl Server {
    fn send(&self, call: &Call) -> (StatusCode, String) {
        self.runtime.block_on(async {
            let mut request = Request::builder()
                .method(call.method.clone())
                .uri(&call.uri);
            if let Some(content_type) = call.content_type {
                request = request.header(header::CONTENT_TYPE, content_type);
            }
            let response = self
                .app
                .clone()
                .oneshot(request.body(Body::from(call.body.clone())).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        })
    }

    fn ready(&self, calls: &[Call]) {
        for call in calls {
            let (status, body) = self.send(call);
            assert!(
                status.is_success(),
                "{} {}: {status} {body}",
                call.method,
                call.uri
            );
        }
    }
}

fn ask() -> Call {
    call(
        Method::POST,
        "/query",
        Some("application/sparql-query"),
        "ASK {}".into(),
    )
}

/// `request` sent to a server after `setup` and a small request of its kind (`warm`), with
/// room and within [`LIMIT`]: refused there if it held more than the limit with room.
fn route(case: &str, setup: &[Call], warm: &Call, request: &Call) {
    if !measure::alone() {
        return;
    }
    let bytes = request.body.len();
    let roomy = server(None);
    roomy.ready(setup);
    roomy.ready(std::slice::from_ref(warm));
    let ((status, body), held) = measure::measure(|| roomy.send(request));
    assert!(status.is_success(), "{case}, with room: {status} {body}");
    let charged = roomy.store.query_memory().map_or(0, |(_, peak, _)| peak);
    let beyond = held.saturating_sub(charged);
    let limited = server(Some(LIMIT));
    limited.ready(setup);
    let (refused, detail) = limited.send(request);
    let memory = matches!(
        refused,
        StatusCode::PAYLOAD_TOO_LARGE | StatusCode::SERVICE_UNAVAILABLE
    );
    let (after, _) = limited.send(&ask());
    eprintln!(
        "measured: {case}: text {bytes}, held {held}, charged {charged}, beyond its charge \
         {beyond}; within {LIMIT}: {refused}, then {after}"
    );
    let within = beyond <= PER_BYTE * bytes + MACHINERY;
    // A request that holds no more than the limit with room is answered within it.
    let answered = if held > LIMIT {
        memory
    } else {
        refused.is_success()
    };
    let stopped = answered && after == StatusCode::OK;
    assert!(
        within && stopped,
        "{case}: {beyond} bytes beyond its charge for {bytes} bytes of text; within the \
         limit: {refused} {}, then {after}",
        detail.chars().take(200).collect::<String>()
    );
}

// Through the server's routes.

const QUERY: Option<&str> = Some("application/sparql-query");
const UPDATE: Option<&str> = Some("application/sparql-update");

#[test]
fn parse_is_charged_to_the_request_query_values() {
    let text = format!(
        "PREFIX a: <{}>\nASK {{ VALUES ?x {{ {} }} }}",
        namespace(),
        each(NAMES, |_| "a:x".to_owned(), " ")
    );
    route(
        "query values",
        &[],
        &ask(),
        &call(Method::POST, "/query", QUERY, text),
    );
}

#[test]
fn parse_is_charged_to_the_request_query_base() {
    let text = format!(
        "BASE <{}>\nASK {{ VALUES ?x {{ {} }} }}",
        namespace(),
        each(NAMES, |_| "<x>".to_owned(), " ")
    );
    route(
        "query base",
        &[],
        &ask(),
        &call(Method::POST, "/query", QUERY, text),
    );
}

#[test]
fn parse_is_charged_to_the_request_query_filter() {
    let text = format!(
        "PREFIX a: <{}>\nASK {{ BIND(a:x AS ?x) FILTER(?x IN ({})) }}",
        namespace(),
        each(NAMES, |_| "a:x".to_owned(), ", ")
    );
    route(
        "query filter",
        &[],
        &ask(),
        &call(Method::POST, "/query", QUERY, text),
    );
}

#[test]
fn parse_is_charged_to_the_request_query_stored_namespace() {
    let text = format!(
        "ASK {{ VALUES ?x {{ {} }} }}",
        each(NAMES, |_| "a:x".to_owned(), " ")
    );
    route(
        "query stored namespace",
        &[call(Method::PUT, "/namespaces/a", None, namespace())],
        &ask(),
        &call(Method::POST, "/query", QUERY, text),
    );
}

fn small_update() -> Call {
    call(
        Method::POST,
        "/update",
        UPDATE,
        "INSERT DATA { <http://example.org/w> <http://example.org/w> <http://example.org/w> }"
            .into(),
    )
}

#[test]
fn parse_is_charged_to_the_request_update_data() {
    let text = format!(
        "PREFIX a: <{}>\nINSERT DATA {{ {S} {P} {} }}",
        namespace(),
        each(NAMES, |_| "a:x".to_owned(), ", ")
    );
    route(
        "update data",
        &[],
        &small_update(),
        &call(Method::POST, "/update", UPDATE, text),
    );
}

#[test]
fn parse_is_charged_to_the_request_update_template_values() {
    let text = format!(
        "PREFIX a: <{}>\nINSERT {{ {S} a:x ?x }} WHERE {{ VALUES ?x {{ {} }} }}",
        namespace(),
        each(NAMES, |_| "a:x".to_owned(), " ")
    );
    route(
        "update template values",
        &[],
        &small_update(),
        &call(Method::POST, "/update", UPDATE, text),
    );
}
