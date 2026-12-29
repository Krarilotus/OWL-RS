//! Draft checks over HTTP (`store-check/1`, and its earlier name): the capabilities, an
//! answered check that echoes the request's identity, and the requests the server refuses.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_server::policy::{PolicyConfig, RequestTimeouts};
use nrese_store::DRAFT_CHECK_PROTOCOL_EARLIER;
use serde_json::{Value, json};
use tower::util::ServiceExt;

use crate::support::{body_text, test_app, test_app_with_policy, test_app_with_store_config};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const DATA: &str = "<https://example.test/alice> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://example.test/Person> .\n";
const SHAPES: &str = "<https://example.test/S> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> .\n\
<https://example.test/S> <http://www.w3.org/ns/shacl#targetClass> <https://example.test/Person> .\n\
<https://example.test/S> <http://www.w3.org/ns/shacl#property> _:p .\n\
_:p <http://www.w3.org/ns/shacl#path> <https://example.test/name> .\n\
_:p <http://www.w3.org/ns/shacl#minCount> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n";

async fn call(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let request = Request::builder()
        .uri(uri)
        .method(method)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    Ok((status, body_text(response).await?))
}

/// Spec: a draft is no repository. That its data clash is its check's answer, and nothing in
/// the server's log, which tells a repository in quarantine.
#[test]
fn a_draft_that_clashes_is_told_to_its_client_alone() -> Result<(), Box<dyn std::error::Error>> {
    let log = crate::fault_log_tests::Log::default();
    let dispatch = log.dispatch();
    // The check runs on a blocking thread: each of the runtime's threads writes to the log.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_start(move || {
            std::mem::forget(tracing::dispatcher::set_default(&dispatch));
        })
        .build()?;
    let reply = runtime.block_on(async {
        let told = tokio::task::spawn_blocking(|| tracing::error!("a blocking thread's"));
        told.await?;
        assert_eq!(log.lines().len(), 1, "setup: a blocking thread's line");
        let app = test_app()?;
        let mut asked = request(&capabilities(&app).await?);
        asked["operation"] = json!("reasoning");
        let clash = "<urn:a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
                     <http://www.w3.org/2002/07/owl#Nothing> .\n";
        asked["inputs"] = json!({"data": clash, "schema": ""});
        check(&app, asked).await
    })?;
    assert_eq!(reply["logical_consistent"], json!(false), "{reply}");
    assert_eq!(log.lines(), Vec::<String>::new());
    Ok(())
}

pub(crate) async fn capabilities(app: &axum::Router) -> Result<Value, Box<dyn std::error::Error>> {
    let (status, text) = call(app, Method::GET, "/api/v1/draft-check/capabilities", None).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    Ok(serde_json::from_str(&text)?)
}

pub(crate) fn request(capabilities: &Value) -> Value {
    json!({
        "protocol": "store-check/1",
        "operation": "shacl",
        "request_sha256": "a".repeat(64),
        "scope": {"project_id": "project", "owner_id": "owner"},
        "build_id": capabilities["build_id"],
        "semantics_id": capabilities["semantics"][0],
        "profile": "owl2-rl",
        "input_hashes": {"validation": "b".repeat(64)},
        "limits": {"max_seconds": 5.0, "max_results": 10, "max_triples": 100},
        "inputs": {"data": DATA, "schema": "", "shapes": SHAPES}
    })
}

pub(crate) async fn check(
    app: &axum::Router,
    body: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (status, text) = call(app, Method::POST, "/api/v1/draft-check", Some(body)).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    Ok(serde_json::from_str(&text)?)
}

#[tokio::test]
async fn the_capabilities_name_the_protocol_operations_and_build() -> TestResult {
    let app = test_app()?;
    let declared = capabilities(&app).await?;
    // `protocol` keeps the earlier name, which today's clients compare and send back.
    assert_eq!(declared["protocol"], DRAFT_CHECK_PROTOCOL_EARLIER);
    assert_eq!(
        declared["protocols"],
        json!(["store-check/1", DRAFT_CHECK_PROTOCOL_EARLIER])
    );
    assert_eq!(
        declared["operations"],
        json!(["shacl", "query", "reasoning"])
    );
    assert!(
        declared["profiles"]
            .as_array()
            .is_some_and(|profiles| !profiles.is_empty())
    );
    assert!(
        declared["build_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("nrese-server "))
    );
    assert!(
        declared["max_seconds"]
            .as_f64()
            .is_some_and(|seconds| seconds > 0.0)
    );
    Ok(())
}

/// Spec (`budgets.pattern_text`): a draft's query and its shapes are held to the server's limit on
/// a regular expression, one at the limit accepted; a client can't set it.
#[tokio::test]
async fn a_draft_follows_the_servers_limit_on_patterns() -> TestResult {
    for (limit, completes) in [(1, false), (2, true)] {
        let app = test_app_with_store_config(
            nrese_store::StoreConfig {
                pattern_limits: nrese_sparql::value::PatternLimits {
                    text: limit,
                    ..Default::default()
                },
                ..nrese_store::StoreConfig::in_memory()
            },
            PolicyConfig::default(),
            nrese_reasoner::ReasonerConfig::default(),
        )?;
        let mut asked = request(&capabilities(&app).await?);
        asked["inputs"]["shapes"] = json!(format!(
            "{SHAPES}_:p <http://www.w3.org/ns/shacl#pattern> \"ab\" .\n"
        ));
        let mut query = asked.clone();
        query["operation"] = json!("query");
        query["inputs"] = json!({"data": DATA, "query": "ASK { FILTER REGEX(\"ab\", \"ab\") }"});
        for body in [&asked, &query] {
            let reply = check(&app, body.clone()).await?;
            let completed = reply["terminal_status"] == "completed";
            assert_eq!(completed, completes, "{limit}: {reply}");
            let detail = reply["detail"].to_string();
            assert_eq!(
                detail.contains("budgets.pattern_text"),
                !completes,
                "{reply}"
            );
        }
        asked["limits"]["pattern_text"] = json!(100);
        let uri = "/api/v1/draft-check";
        let (status, _) = call(&app, Method::POST, uri, Some(asked)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// The build a check names is this server's version, what its checks mean, and the source
/// revision when the build was given one: a client binds its evidence to that text, so it
/// stays as it is while `store-check/1` is served.
#[tokio::test]
async fn the_build_id_is_the_version_the_semantics_and_the_revision() -> TestResult {
    let declared = capabilities(&test_app()?).await?;
    let mut expected = vec![
        "nrese-server",
        env!("CARGO_PKG_VERSION"),
        "nrese:draft-check/2",
    ];
    expected.extend(
        option_env!("NRESE_BUILD_REVISION")
            .map(str::trim)
            .filter(|revision| !revision.is_empty()),
    );
    assert_eq!(declared["build_id"], expected.join(" "));
    Ok(())
}

#[tokio::test]
async fn an_answered_check_echoes_the_request_identity() -> TestResult {
    let app = test_app()?;
    let declared = capabilities(&app).await?;
    let asked = request(&declared);
    let reply = check(&app, asked.clone()).await?;
    for field in [
        "operation",
        "request_sha256",
        "scope",
        "build_id",
        "semantics_id",
        "profile",
        "input_hashes",
    ] {
        assert_eq!(reply[field], asked[field], "{field}");
    }
    assert_eq!(reply["effective_limits"], asked["limits"]);
    assert_eq!(reply["terminal_status"], "completed", "{reply}");
    assert_eq!(reply["complete"], true);
    assert_eq!(reply["shacl_conforms"], false);
    assert_eq!(reply["shacl_applicable"], true);
    assert_eq!(reply["shacl_meta_validated"], true);
    // Exactly the reply fields the protocol defines: nothing more.
    let fields: std::collections::BTreeSet<&str> = reply
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        [
            "build_id",
            "complete",
            "detail",
            "effective_limits",
            "input_hashes",
            "logical_consistent",
            "observed_ask",
            "observed_rows",
            "operation",
            "profile",
            "request_sha256",
            "scope",
            "semantics_id",
            "shacl_applicable",
            "shacl_conforms",
            "shacl_meta_validated",
            "terminal_status",
            "unsatisfiable_classes",
            "unsupported",
        ]
        .into_iter()
        .collect()
    );
    Ok(())
}

/// The form a request is sent in, made from the request as an object.
type Shape = fn(&Value) -> Value;

/// `asked` as an array: its fields in the order the protocol lists them.
fn positional(asked: &Value) -> Value {
    let fields = [
        "protocol",
        "operation",
        "request_sha256",
        "scope",
        "build_id",
        "semantics_id",
        "profile",
        "input_hashes",
        "limits",
        "inputs",
    ];
    Value::Array(fields.iter().map(|field| asked[field].clone()).collect())
}

/// The status and text of the answer to a request whose scope is `scope`, written as given.
async fn check_with_scope(
    app: &axum::Router,
    scope: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    check_shaped_with_scope(app, Value::clone, scope).await
}

/// As [`check_with_scope`], the request given the form `shape` makes of it.
async fn check_shaped_with_scope(
    app: &axum::Router,
    shape: Shape,
    scope: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let mut asked = request(&capabilities(app).await?);
    asked["scope"] = json!("SCOPE");
    let body = shape(&asked).to_string().replacen("\"SCOPE\"", scope, 1);
    let request = Request::builder()
        .uri("/api/v1/draft-check")
        .method(Method::POST)
        .header("content-type", "application/json")
        .body(Body::from(body))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    Ok((status, body_text(response).await?))
}

/// The scope an answered request's reply gives, in the bytes the reply writes it in.
async fn echoed_scope(
    app: &axum::Router,
    scope: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    #[derive(serde::Deserialize)]
    struct Reply<'a> {
        #[serde(borrow)]
        scope: &'a serde_json::value::RawValue,
    }
    let (status, text) = check_with_scope(app, scope).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    let reply: Reply = serde_json::from_str(&text)?;
    Ok(reply.scope.get().to_owned())
}

/// A scope written compactly with sorted keys comes back in the same bytes.
#[tokio::test]
async fn a_compact_sorted_scope_comes_back_in_the_same_bytes() -> TestResult {
    let app = test_app()?;
    let scope = r#"{"n":[1,2.5,"x",null,true],"owner_id":"owner","project_id":"project"}"#;
    assert_eq!(echoed_scope(&app, scope).await?, scope);
    Ok(())
}

/// The scope is echoed unchanged: its whitespace, key order and number spelling come back
/// as the caller wrote them.
#[tokio::test]
async fn a_scope_comes_back_as_written() -> TestResult {
    let app = test_app()?;
    let scope = "{ \"project_id\" : \"project\",\n  \"owner_id\":\"owner\", \"weight\": 1e2 }";
    assert_eq!(echoed_scope(&app, scope).await?, scope);
    Ok(())
}

/// A scope is JSON a strict reader takes: a lone surrogate escape, a number beyond a
/// double's range, and nesting past serde_json's limit are refused as not a draft-check
/// request. The limit counts the request's own object: a scope may nest 126 deep.
#[tokio::test]
async fn a_scope_a_strict_reader_refuses_is_a_bad_request() -> TestResult {
    let app = test_app()?;
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    for taken in [nested(126), r#"{"😀":0}"#.to_owned()] {
        assert_eq!(echoed_scope(&app, &taken).await?, taken);
    }
    for (scope, why) in [
        (r#"["\uD800"]"#.to_owned(), "unexpected end of hex escape"),
        (
            r#"{"\uDC00":0}"#.to_owned(),
            "lone leading surrogate in hex escape",
        ),
        ("[1e400]".to_owned(), "number out of range"),
        (r#"{"x":-1e400}"#.to_owned(), "number out of range"),
        (nested(127), "recursion limit exceeded"),
    ] {
        let (status, text) = check_with_scope(&app, &scope).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{why}: {text}");
        assert!(text.contains("not a draft-check request"), "{text}");
        assert!(text.contains(why), "{text}");
    }
    Ok(())
}

/// The scope of a request given as an array is held to what the scope of one given as an
/// object is: any JSON value is taken, and what a strict reader refuses is a bad request.
#[tokio::test]
async fn a_scope_in_an_array_request_is_read_as_strictly() -> TestResult {
    let app = test_app()?;
    let shapes: [(&str, Shape); 2] = [("object", Value::clone), ("array", positional)];
    for (shape_name, shape) in shapes {
        for scope in [r#"{"a":[-1,2,0.5,"x",null,true,false]}"#, "-1", "\"x\""] {
            let (status, text) = check_shaped_with_scope(&app, shape, scope).await?;
            assert_eq!(status, StatusCode::OK, "{shape_name} {scope}: {text}");
        }
        let too_deep = format!("{}{}", "[".repeat(127), "]".repeat(127));
        for scope in [r#"["\uD800"]"#, "[1e400]", too_deep.as_str()] {
            let (status, text) = check_shaped_with_scope(&app, shape, scope).await?;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{shape_name} {scope}: {text}"
            );
            assert!(text.contains("not a draft-check request"), "{text}");
        }
    }
    Ok(())
}

/// A request may give its fields as an array, in the order the protocol lists them: it
/// gets the answer the same request as an object gets.
#[tokio::test]
async fn a_request_as_an_array_gets_the_same_answer() -> TestResult {
    let app = test_app()?;
    let asked = request(&capabilities(&app).await?);
    let positional = positional(&asked);
    let uri = "/api/v1/draft-check";
    let (status, as_object) = call(&app, Method::POST, uri, Some(asked)).await?;
    assert_eq!(status, StatusCode::OK, "{as_object}");
    let (status, as_array) = call(&app, Method::POST, uri, Some(positional)).await?;
    assert_eq!(status, StatusCode::OK, "{as_array}");
    assert_eq!(as_array, as_object);
    Ok(())
}

#[tokio::test]
async fn requests_the_server_cannot_answer_as_asked_are_refused_in_the_reply() -> TestResult {
    let app = test_app()?;
    let declared = capabilities(&app).await?;
    let mut other_build = request(&declared);
    other_build["build_id"] = json!("another build");
    assert_eq!(check(&app, other_build).await?["terminal_status"], "failed");

    let mut other_profile = request(&declared);
    other_profile["profile"] = json!("owl2-full");
    assert_eq!(
        check(&app, other_profile).await?["terminal_status"],
        "unsupported"
    );

    let mut too_long = request(&declared);
    too_long["limits"]["max_seconds"] = json!(1.0e9);
    let reply = check(&app, too_long).await?;
    assert_eq!(reply["terminal_status"], "unsupported");
    assert_eq!(reply["effective_limits"]["max_seconds"], json!(1.0e9));

    let mut tampered = request(&declared);
    tampered["input_hashes"]["@active_data"] = json!("0".repeat(64));
    let reply = check(&app, tampered).await?;
    assert_eq!(reply["terminal_status"], "failed");
    assert!(
        reply["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("@active_data"))
    );
    Ok(())
}

/// Today's client reads the capabilities, checks that `protocol` is the earlier name and
/// sends `protocol`, `build_id` and the first `semantics` back, with every input given (the
/// unused ones empty). It gets the answer a request under `store-check/1` gets, byte for
/// byte, for its reasoning check and for a query.
#[tokio::test]
async fn the_earlier_protocol_name_gets_the_same_answer() -> TestResult {
    let app = test_app()?;
    let declared = capabilities(&app).await?;
    assert_eq!(declared["protocol"], DRAFT_CHECK_PROTOCOL_EARLIER);
    let schema = format!("<{EX}Impossible> <{RDFS}subClassOf> <{OWL}Nothing> .\n");
    let mut reasoning = request(&declared);
    reasoning["operation"] = json!("reasoning");
    reasoning["inputs"] = json!({"data": "", "schema": schema, "shapes": "", "query": ""});
    let mut query = request(&declared);
    query["operation"] = json!("query");
    let ask = format!("ASK {{ ?s a <{EX}Person> }}");
    query["inputs"] = json!({"data": DATA, "schema": "", "shapes": "", "query": ask});
    for asked in [reasoning, query] {
        let mut earlier = asked.clone();
        earlier["protocol"] = declared["protocol"].clone();
        let (status, by_earlier) =
            call(&app, Method::POST, "/api/v1/draft-check", Some(earlier)).await?;
        assert_eq!(status, StatusCode::OK, "{by_earlier}");
        let (status, by_name) =
            call(&app, Method::POST, "/api/v1/draft-check", Some(asked)).await?;
        assert_eq!(status, StatusCode::OK, "{by_name}");
        assert_eq!(by_earlier, by_name);
        assert!(
            by_name.contains("\"terminal_status\":\"completed\""),
            "{by_name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_request_of_another_protocol_or_shape_is_a_bad_request() -> TestResult {
    let app = test_app()?;
    let declared = capabilities(&app).await?;
    let mut other_protocol = request(&declared);
    other_protocol["protocol"] = json!("something-else/1");
    let (status, _) = call(
        &app,
        Method::POST,
        "/api/v1/draft-check",
        Some(other_protocol),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let mut extra = request(&declared);
    extra["unexpected"] = json!(true);
    let (status, _) = call(&app, Method::POST, "/api/v1/draft-check", Some(extra)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

/// A check whose client is gone stops: the server drops the handler, and the check's
/// blocking work ends at its next cancellation check instead of running on unobserved
/// (the contract of `http::blocking`, which the server's other blocking handlers follow).
///
/// The check is a query over a three-way cross product of 1,000 rows (10⁹ rows through a
/// filter): it runs for tens of seconds on its own and checks its token while it runs. The
/// server and the check allow it an hour, so no time limit ends it. The runtime has one
/// blocking thread, which the check takes; a probe given to the pool after the client has
/// gone runs only once the check has ended. The bound, [`STOPS_WITHIN`], is far above how
/// long a cancelled query takes to see its token and far below the check's own length.
#[test]
fn a_check_whose_client_is_gone_stops() -> TestResult {
    const STOPS_WITHIN: Duration = Duration::from_secs(5);
    const AN_HOUR: Duration = Duration::from_secs(3600);
    let blocking_threads = Arc::new(AtomicUsize::new(0));
    let check_started = Arc::new(tokio::sync::Notify::new());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .on_thread_start({
            let (blocking_threads, check_started) =
                (Arc::clone(&blocking_threads), Arc::clone(&check_started));
            move || {
                blocking_threads.fetch_add(1, Ordering::SeqCst);
                check_started.notify_one();
            }
        })
        .build()?;
    let stopped = runtime.block_on(async {
        let app = test_app_with_policy(PolicyConfig {
            timeouts: RequestTimeouts {
                query: AN_HOUR,
                ..RequestTimeouts::default()
            },
            ..PolicyConfig::default()
        })?;
        let mut asked = request(&capabilities(&app).await?);
        let rows: String = (0..1_000)
            .map(|i| format!("<{EX}s{i}> <{EX}p> \"v{i}\" .\n"))
            .collect();
        let query =
            "SELECT (COUNT(*) AS ?n) WHERE { ?a ?p ?b . ?c ?q ?d . ?e ?r ?f FILTER(?b != ?f) }";
        asked["operation"] = json!("query");
        asked["limits"] =
            json!({"max_seconds": AN_HOUR.as_secs_f64(), "max_results": 10, "max_triples": 1_000});
        asked["inputs"] = json!({"data": rows, "schema": "", "shapes": "", "query": query});
        // Nothing before the check has used the pool, so the first blocking thread the
        // runtime starts is the check's.
        assert_eq!(blocking_threads.load(Ordering::SeqCst), 0);
        let mut client = tokio::spawn({
            let app = app.clone();
            async move {
                call(&app, Method::POST, "/api/v1/draft-check", Some(asked))
                    .await
                    .map_err(|error| error.to_string())
            }
        });
        // A request that ends without starting its check fails here instead of waiting on.
        tokio::select! {
            () = check_started.notified() => {}
            ended = &mut client => {
                return Err(format!("the request ended before its check started: {ended:?}").into());
            }
        }
        client.abort();
        let gone = client.await;
        assert!(
            gone.as_ref().is_err_and(|error| error.is_cancelled()),
            "the check ended before its client left: {gone:?}"
        );
        let probe = tokio::task::spawn_blocking(|| ());
        Ok::<_, Box<dyn std::error::Error>>(tokio::time::timeout(STOPS_WITHIN, probe).await.is_ok())
    })?;
    // Not `drop`: a check that runs on would hold the runtime's shutdown until it ends.
    runtime.shutdown_background();
    assert!(
        stopped,
        "the check ran on for {STOPS_WITHIN:?} after its client was gone"
    );
    Ok(())
}

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const EX: &str = "https://example.test/";

/// `subject ⊑ ∃r.filler`.
fn some(subject: &str, filler: &str) -> String {
    format!(
        "<{subject}> <{RDFS}subClassOf> _:r .\n\
         _:r <{RDF}type> <{OWL}Restriction> .\n\
         _:r <{OWL}onProperty> <{EX}r> .\n\
         _:r <{OWL}someValuesFrom> <{filler}> .\n"
    )
}

/// `A ⊑ ∀R.∃S.⊥` with `R ∘ S ⊑ S` and `S ∘ R ⊑ R`: with `a : A` and `R(a, b)` no model,
/// and the universal over the irregular `R` is left out of the DL engines.
fn irregular() -> String {
    let chain = |p: &str, first: &str, second: &str, l: &str| {
        format!(
            "<{EX}{p}> <{OWL}propertyChainAxiom> _:{l}1 .\n\
             _:{l}1 <{RDF}first> <{EX}{first}> .\n_:{l}1 <{RDF}rest> _:{l}2 .\n\
             _:{l}2 <{RDF}first> <{EX}{second}> .\n_:{l}2 <{RDF}rest> <{RDF}nil> .\n"
        )
    };
    format!(
        "<{EX}R> <{RDF}type> <{OWL}ObjectProperty> .\n\
         <{EX}S> <{RDF}type> <{OWL}ObjectProperty> .\n\
         <{EX}A> <{RDF}type> <{OWL}Class> .\n\
         {}{}\
         <{EX}A> <{RDFS}subClassOf> _:u .\n\
         _:u <{RDF}type> <{OWL}Restriction> .\n_:u <{OWL}onProperty> <{EX}R> .\n\
         _:u <{OWL}allValuesFrom> _:e .\n\
         _:e <{RDF}type> <{OWL}Restriction> .\n_:e <{OWL}onProperty> <{EX}S> .\n\
         _:e <{OWL}someValuesFrom> <{OWL}Nothing> .\n",
        chain("S", "R", "S", "s"),
        chain("R", "S", "R", "q"),
    )
}

/// The reasoning check's verdict (`nrese:draft-check/2`, notes N4 design G4-1 to G4-3):
/// `logical_consistent` is `false` where the OWL 2 RL rules or the OWL 2 DL engines found
/// no model, `true` where neither did and both decided, `null` where nothing decided. An
/// inconsistent input lists no unsatisfiable class. Inputs from the witnesses
/// `lane-d-draft-witness-cab7e725` and `lane-d-classification-witness-84baa169`.
#[tokio::test]
async fn the_verdict_is_the_rules_and_dl_engines_or_null() -> TestResult {
    let member = format!("<{EX}a> <{RDF}type> <{EX}A> .\n");
    let thing = format!("{OWL}Thing");
    let nothing = format!("{OWL}Nothing");
    let a = format!("{EX}A");
    // (name, schema, data, logical_consistent, complete)
    let cases = [
        // ⊤ ⊑ ∃r.⊥: no model; the DL engines see it, the RL rules don't.
        (
            "top",
            some(&thing, &nothing),
            String::new(),
            json!(false),
            json!(true),
        ),
        // A ⊑ ∃r.⊥ with a : A.
        (
            "member",
            some(&a, &nothing),
            member.clone(),
            json!(false),
            json!(true),
        ),
        // a : ⊥, which the RL rules see (cls-nothing2).
        (
            "rules",
            String::new(),
            format!("<{EX}a> <{RDF}type> <{OWL}Nothing> .\n"),
            json!(false),
            json!(true),
        ),
        // No model, and nothing decides it.
        (
            "undecided",
            irregular(),
            format!("{member}<{EX}a> <{EX}R> <{EX}b> .\n"),
            Value::Null,
            json!(false),
        ),
        // A ⊑ ∃r.B with a : A: a model.
        (
            "consistent",
            some(&a, &format!("{EX}B")),
            member,
            json!(true),
            json!(true),
        ),
    ];
    let app = test_app()?;
    let declared = capabilities(&app).await?;
    let mut wrong = Vec::new();
    for (name, schema, data, consistent, complete) in cases {
        let mut asked = request(&declared);
        asked["operation"] = json!("reasoning");
        asked["inputs"] = json!({"data": data, "schema": schema});
        let reply = check(&app, asked).await?;
        let got = (
            &reply["terminal_status"],
            &reply["logical_consistent"],
            &reply["complete"],
        );
        if got != (&json!("completed"), &consistent, &complete) {
            wrong.push(format!(
                "{name}: (status, logical_consistent, complete) {got:?}, \
                 expected (completed, {consistent}, {complete}): {reply}"
            ));
        }
        if consistent == json!(false) && reply["unsatisfiable_classes"] != json!([]) {
            wrong.push(format!(
                "{name}: an inconsistent input lists unsatisfiable classes {}",
                reply["unsatisfiable_classes"]
            ));
        }
    }
    // The field's meaning changed, so the semantics identifier did.
    if declared["semantics"] != json!(["nrese:draft-check/2"]) {
        wrong.push(format!("semantics {}", declared["semantics"]));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}
