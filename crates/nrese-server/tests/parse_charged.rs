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

/// How many times its usual size a case that reads `PARSE_CHARGED_SCALE` reads (1 unset).
fn scale() -> usize {
    let set = std::env::var("PARSE_CHARGED_SCALE").ok();
    set.and_then(|scale| scale.parse().ok()).unwrap_or(1)
}

fn each(n: usize, item: impl Fn(usize) -> String, between: &str) -> String {
    (1..=n).map(item).collect::<Vec<_>>().join(between)
}

#[derive(Clone)]
struct Call {
    method: Method,
    uri: String,
    content_type: Option<&'static str>,
    body: Vec<u8>,
}

/// A request to the default repository's `path`.
fn call(
    method: Method,
    path: &str,
    content_type: Option<&'static str>,
    body: impl Into<Vec<u8>>,
) -> Call {
    call_to(
        method,
        &format!("/api/v1/repositories/nrese{path}"),
        content_type,
        body,
    )
}

fn call_to(
    method: Method,
    uri: &str,
    content_type: Option<&'static str>,
    body: impl Into<Vec<u8>>,
) -> Call {
    Call {
        method,
        uri: uri.to_owned(),
        content_type,
        body: body.into(),
    }
}

struct Server {
    store: StoreService,
    app: axum::Router,
    runtime: tokio::runtime::Runtime,
}

/// The budget a roomy server's requests share.
const ROOM: usize = 1 << 30;

/// A server whose requests share `shared` bytes, each within `own` (`None`: the default
/// policy's limit).
fn server(own: Option<usize>, shared: usize) -> Server {
    let config = StoreConfig {
        total_query_memory_bytes: shared,
        ..StoreConfig::in_memory()
    };
    let mut policy = PolicyConfig::default();
    if let Some(own) = own {
        policy.limits.max_query_memory_bytes = own;
    }
    server_with(config, policy)
}

fn server_with(config: StoreConfig, policy: PolicyConfig) -> Server {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let store = StoreService::new(config).unwrap();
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
        "ASK {}",
    )
}

/// `request` sent to a server after `setup` and a small request of its kind (`warm`): with
/// room; then within [`LIMIT`] of its own, refused there with 413 if it held more than the
/// limit with room; and on a server whose requests share [`LIMIT`], refused there with 503.
fn route(case: &str, setup: &[Call], warm: &Call, request: &Call) {
    if !measure::alone() {
        return;
    }
    let bytes = request.body.len();
    let roomy = server(None, ROOM);
    roomy.ready(setup);
    roomy.ready(std::slice::from_ref(warm));
    let begun = std::time::Instant::now();
    let ((status, body), held) = measure::measure(|| roomy.send(request));
    let took = begun.elapsed();
    assert!(status.is_success(), "{case}, with room: {status} {body}");
    let charged = roomy.store.query_memory().map_or(0, |(_, peak, _)| peak);
    let beyond = held.saturating_sub(charged);
    let within = beyond <= PER_BYTE * bytes + MACHINERY;
    eprintln!(
        "measured: {case}: text {bytes}, held {held}, charged {charged}, beyond its charge \
         {beyond}, in {took:?}"
    );
    assert!(
        within,
        "{case}: {beyond} bytes beyond its charge for {bytes} bytes of text"
    );
    let limits = [
        (Some(LIMIT), ROOM, StatusCode::PAYLOAD_TOO_LARGE),
        (None, LIMIT, StatusCode::SERVICE_UNAVAILABLE),
    ];
    for (own, shared, refusal) in limits {
        let limited = server(own, shared);
        limited.ready(setup);
        let (refused, detail) = limited.send(request);
        let (after, _) = limited.send(&ask());
        eprintln!("measured: {case}: within {LIMIT} ({refusal}): {refused}, then {after}");
        // A request that holds no more than the limit with room is answered within it.
        let answered = match held > LIMIT {
            true => refused == refusal,
            false => refused.is_success(),
        };
        assert!(
            answered && after == StatusCode::OK,
            "{case}: within the limit: {refused} {}, then {after}",
            detail.chars().take(200).collect::<String>()
        );
    }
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
        "INSERT DATA { <http://example.org/w> <http://example.org/w> <http://example.org/w> }",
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

/// An update sent to RDF4J's statements route, where it is one of the request's operations.
#[test]
fn parse_is_charged_to_the_request_update_rdf4j_statements() {
    let text = format!(
        "PREFIX a: <{}>\nINSERT DATA {{ {S} {P} {} }}",
        namespace(),
        each(NAMES, |_| "a:x".to_owned(), ", ")
    );
    let statements = |body| call_to(Method::POST, "/repositories/nrese/statements", UPDATE, body);
    route(
        "update rdf4j statements",
        &[],
        &statements(small_update().body),
        &statements(text.into_bytes()),
    );
}

// More constructs, each through its route.

fn long() -> String {
    "a".repeat(4_096)
}

fn ones() -> String {
    each(NAMES, |_| "1".to_owned(), ", ")
}

fn query(case: &str, text: String) {
    route(
        case,
        &[],
        &ask(),
        &call(Method::POST, "/query", QUERY, text),
    );
}

fn update(case: &str, text: String) {
    route(
        case,
        &[],
        &small_update(),
        &call(Method::POST, "/update", UPDATE, text),
    );
}

#[test]
fn parse_is_charged_to_the_request_query_reifiers() {
    let text = format!(
        "SELECT * WHERE {{ <http://s.example/{0}> <http://p.example/{0}> \"{0}\" {1} }}",
        long(),
        "~".repeat(NAMES)
    );
    query("query reifiers", text);
}

#[test]
fn parse_is_charged_to_the_request_update_reifiers() {
    let text = format!(
        "INSERT DATA {{ <http://s.example/{0}> <http://p.example/{0}> \"{0}\" {1} }}",
        long(),
        "~".repeat(NAMES)
    );
    update("update reifiers", text);
}

#[test]
fn parse_is_charged_to_the_request_query_object_list() {
    let text = format!(
        "SELECT * WHERE {{ <http://s.example/{0}> <http://p.example/{0}> {1} }}",
        long(),
        ones()
    );
    query("query object list", text);
}

#[test]
fn parse_is_charged_to_the_request_update_graph() {
    let text = format!(
        "INSERT DATA {{ GRAPH <http://g.example/{}> {{ {S} {P} {} }} }}",
        long(),
        ones()
    );
    update("update graph", text);
}

#[test]
fn parse_is_charged_to_the_request_update_with() {
    let text = format!(
        "WITH <http://g.example/{}> INSERT {{ {S} {P} {} }} WHERE {{}}",
        long(),
        ones()
    );
    update("update with", text);
}

#[test]
fn parse_is_charged_to_the_request_query_variable_names() {
    let text = format!(
        "SELECT * WHERE {{ ?{} <http://example.org/p> 1 . <http://example.org/s> \
         <http://example.org/p> 1 {} }}",
        "_".repeat(50),
        "~".repeat(20_000 * scale())
    );
    query("query variable names", text);
}

#[test]
fn parse_is_charged_to_the_request_query_having_aliases() {
    let aliases: String = (1..=16)
        .map(|i| format!(" (CONCAT(?a{0}, ?a{0}) AS ?a{1})", i - 1, i))
        .collect();
    let text = format!(
        "SELECT (\"{}\" AS ?a0){aliases} WHERE {{ ?x <http://example.org/p> ?y }} \
         GROUP BY ?x HAVING (?a16 = \"\")",
        "a".repeat(1_024)
    );
    query("query having aliases", text);
}

#[test]
fn parse_is_charged_to_the_request_query_filter_over_union() {
    let text = format!(
        "SELECT * WHERE {{ {} FILTER(?x = \"{}\") }}",
        each(2_000 * scale(), |_| "{ ?x a 1 }".to_owned(), " UNION "),
        "a".repeat((16 << 10) * scale())
    );
    query("query filter over union", text);
}

/// Distinct queries pinned one after another hold, after their requests, no more than one
/// pinned query and the result cache's bytes: the first is pinned, and one the cache's
/// capacity has no room for is refused.
#[test]
#[ignore = "for a later package"]
fn parse_is_charged_to_the_request_pinned_queries() {
    if !measure::alone() {
        return;
    }
    const PINS: usize = 32;
    const CACHE: usize = 4 << 20;
    let text = |i: usize| {
        format!(
            "SELECT ?y WHERE {{ BIND(1 AS ?y) FILTER(STRLEN(\"{}{i}\") > 0) }}",
            "a".repeat(256 << 10)
        )
    };
    let pin = |i: usize| call(Method::PUT, &format!("/cache/pins/p{i}"), QUERY, text(i));
    let cached = || {
        server_with(
            StoreConfig {
                query_cache_bytes: CACHE,
                ..StoreConfig::in_memory()
            },
            PolicyConfig::default(),
        )
    };
    let bytes = text(0).len();
    let one = cached();
    let ((first, _), single) = measure::measure(|| one.send(&pin(0)));
    let many = cached();
    let (statuses, all) =
        measure::measure(|| (0..PINS).map(|i| many.send(&pin(i)).0).collect::<Vec<_>>());
    let pinned = statuses.iter().filter(|status| status.is_success()).count();
    let (after, _) = many.send(&ask());
    eprintln!(
        "measured: pinned queries: {PINS} texts of {bytes}, pinned {pinned}; one held {single} \
         ({first}), all held {all}; then {after}"
    );
    let full = statuses.contains(&StatusCode::BAD_REQUEST);
    assert!(
        all <= single + CACHE + MACHINERY
            && first.is_success()
            && statuses[0].is_success()
            && full
            && after == StatusCode::OK,
        "pinned queries: {all} bytes for {PINS}, {single} for one, {pinned} pinned: {statuses:?}"
    );
}

/// A saved query's text is held to the larger of the query and update routes' text limits:
/// one between the two is saved, one above the larger is refused.
#[test]
fn parse_is_charged_to_the_request_saved_query_text() {
    if !measure::alone() {
        return;
    }
    let limits = PolicyConfig::default().limits;
    let (query, update) = (limits.max_query_bytes, limits.max_update_bytes);
    let roomy = server(None, ROOM);
    let save = |name: &str, bytes: usize| {
        let text = format!("SELECT * WHERE {{ BIND(\"{}\" AS ?x) }}", "a".repeat(bytes));
        let body = serde_json::json!({ "query": text }).to_string();
        let path = format!("/api/v1/saved-queries/~someone/{name}");
        roomy.send(&call_to(Method::PUT, &path, Some("application/json"), body))
    };
    let ((between, detail), held) = measure::measure(|| save("between", query.min(update)));
    let (above, _) = save("above", query.max(update));
    let (after, _) = roomy.send(&ask());
    eprintln!(
        "measured: saved query text: limits {query} and {update}, held {held} between them; \
         {between}, above them {above}, then {after}"
    );
    assert!(
        between.is_success() && above == StatusCode::PAYLOAD_TOO_LARGE && after == StatusCode::OK,
        "saved query text: between {between} {}, above {above}, then {after}",
        detail.chars().take(200).collect::<String>()
    );
}

/// Spec: an update's parse and `WHERE` are held to the request's memory limit; its writes
/// draw on the budget the requests share. A statements write and a `CLEAR DEFAULT` whose pending
/// changes hold more than the limit (a hundred thousand statements) are done within it.
#[test]
fn writes_are_not_held_to_the_request_s_memory_limit() {
    let object = format!("\"{}\"", "o".repeat(64));
    let triples = each(100_000, |i| format!("<http://e/s{i}> {P} {object} ."), "\n");
    let statements = "/repositories/nrese/statements";
    let nt = Some("application/n-triples");
    let limited = server(Some(LIMIT), ROOM);
    limited.ready(&[
        call_to(Method::POST, statements, nt, triples),
        call(Method::POST, "/update", UPDATE, "CLEAR DEFAULT"),
    ]);
    let (_, left) = limited.send(&call(Method::POST, "/query", QUERY, "ASK { ?s ?p ?o }"));
    let peak = limited.store.query_memory().map_or(0, |(_, peak, _)| peak);
    let held = format!("{left}; peak {peak}");
    assert!(left.contains("false") && peak > LIMIT, "{held}");
}

/// Spec: what an update copies is not held to the request's memory limit, as its writes
/// aren't. An `ADD` whose source holds more than the limit is done within it.
#[test]
fn transfers_are_not_held_to_the_request_s_memory_limit() {
    let object = format!("\"{}\"", "o".repeat(64));
    let triples = each(100_000, |i| format!("<http://e/s{i}> {P} {object} ."), "\n");
    let statements = "/repositories/nrese/statements";
    let nt = Some("application/n-triples");
    let limited = server(Some(LIMIT), ROOM);
    limited.ready(&[call_to(Method::POST, statements, nt, triples)]);
    let add = "ADD DEFAULT TO <http://e/g>";
    let (added, detail) = limited.send(&call(Method::POST, "/update", UPDATE, add));
    let copied = "ASK { GRAPH <http://e/g> { <http://e/s99999> ?p ?o } }";
    let (_, there) = limited.send(&call(Method::POST, "/query", QUERY, copied));
    let seen = format!(
        "{added} {}; {there}",
        detail.chars().take(200).collect::<String>()
    );
    assert!(added.is_success() && there.contains("true"), "{seen}");
}

/// Spec: an update's parse and `WHERE` are held together to the request's memory limit, as a
/// query's parse and run are. Under a limit that each fits alone, an update that needs both
/// is refused as too large; the server goes on answering.
#[test]
fn an_update_s_where_is_held_to_the_request_s_memory_limit() {
    // The least limit of its own, within a small step, under which a request is done: its
    // first refusal where it asks for more than is left, whatever it holds by then.
    let least = |update: &Call| {
        let done = |limit| server(Some(limit), ROOM).send(update).0.is_success();
        let (mut refused, mut fits) = (0, 64 << 20);
        assert!(done(fits), "refused within {fits}");
        while fits - refused > fits / 64 {
            let limit = refused + (fits - refused) / 2;
            match done(limit) {
                true => fits = limit,
                false => refused = limit,
            }
        }
        fits
    };
    // Its parse: a long namespace written out `names` times, charged as it is read, in a
    // group of its own; its evaluation: `n` times `n` solutions. Its template binds nothing.
    let update = |names: usize, n: usize| {
        let names = each(names, |_| "a:x".to_owned(), ", ");
        let values = |v: &str| format!("VALUES ?{v} {{ {} }}", each(n, |i| i.to_string(), " "));
        let text = format!(
            "PREFIX a: <{}>\nINSERT {{ ?none {P} ?a }} WHERE {{ {} {} {{ FILTER(1 NOT IN ({names})) }} }}",
            namespace(),
            values("a"),
            values("b")
        );
        call(Method::POST, "/update", UPDATE, text)
    };
    // `update`'s text parsed alone, as a saved query's is checked: charged to a query's memory.
    let parsed = |update: &Call| {
        let text = String::from_utf8(update.body.clone()).unwrap();
        let body = serde_json::json!({ "query": text }).to_string();
        let path = "/api/v1/saved-queries/~someone/both";
        call_to(Method::PUT, path, Some("application/json"), body)
    };
    // As many names as make the parse need about what the evaluation does: the text parsed
    // alone, and its WHERE evaluated with only the parse of its values held.
    let evaluating = least(&update(0, 300));
    let per_name = least(&update(100, 1)) / 100;
    let names = evaluating / per_name.max(1) + 1;
    let combined = update(names, 300);
    let parsing = least(&parsed(&combined));
    let limit = parsing.max(evaluating);
    let limited = server(Some(limit), ROOM);
    let (parse_alone, _) = limited.send(&parsed(&combined));
    let (evaluation_alone, _) = limited.send(&update(0, 300));
    let (both, detail) = limited.send(&combined);
    let (after, _) = limited.send(&ask());
    let seen = format!(
        "parse {parsing} ({names} names), evaluation {evaluating}, within {limit}: alone \
         {parse_alone} and {evaluation_alone}, both {both} {}, then {after}",
        detail.chars().take(200).collect::<String>()
    );
    eprintln!("measured: {seen}");
    assert!(
        parse_alone.is_success() && evaluation_alone.is_success(),
        "{seen}"
    );
    assert!(
        both == StatusCode::PAYLOAD_TOO_LARGE && after == StatusCode::OK,
        "{seen}"
    );
}
