//! GraphDB's repository calls (`/rest/repositories`): the list, one repository, and a
//! creation from a multipart configuration, sent as GraphDB's clients send them (no
//! `Accept`, no credentials unless the server asks, no browser marks). Spec: GraphDB's
//! "Managing repositories with the REST API" where it states an answer, and the accepted
//! contract (`docs/ops/http-api.md`, GraphDB's repository calls) where it doesn't.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use nrese_reasoner::ReasonerConfig;
use nrese_server::auth::{AuthConfig, StaticBearerConfig};
use nrese_server::policy::PolicyConfig;
use nrese_store::StoreConfig;
use serde_json::Value;
use tower::util::ServiceExt;

const HOST: &str = "localhost:7878";
const BOUNDARY: &str = "nrese-test-boundary-5c1f";
/// What a `config` part may hold: a repository configuration is kilobytes.
const CONFIG_BOUND: usize = 1 << 20;
/// What the whole creation may hold: the part and its multipart framing.
const BODY_BOUND: usize = CONFIG_BOUND + 64 * 1024;

/// A repository configuration in the shape GraphDB's clients send: a `rep:Repository`
/// with its id, a GraphDB sail and its settings; `ruleset` is the sail's ruleset
/// statements (Turtle, ending in `;`), `label` its title.
pub(crate) fn config(id: &str, ruleset: &str, label: &str) -> String {
    format!(
        r#"@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rep: <http://www.openrdf.org/config/repository#> .
@prefix sr: <http://www.openrdf.org/config/repository/sail#> .
@prefix sail: <http://www.openrdf.org/config/sail#> .
@prefix graphdb: <http://www.ontotext.com/config/graphdb#> .
@prefix owlim: <http://www.ontotext.com/trree/owlim#> .
[] a rep:Repository ;
  rep:repositoryID "{id}" ;
  rdfs:label "{label}" ;
  rep:repositoryImpl [
    rep:repositoryType "graphdb:SailRepository" ;
    sr:sailImpl [
      sail:sailType "graphdb:Sail" ;
      {ruleset}
      graphdb:base-URL "http://example.org/" ;
      graphdb:defaultNS "" ;
      graphdb:entity-index-size "10000000" ;
      graphdb:entity-id-size "32" ;
      graphdb:imports "" ;
      graphdb:repository-type "file-repository"
    ]
  ] .
"#
    )
}

/// The configuration of repository `id` with GraphDB's ruleset `name`.
fn config_with_ruleset(id: &str, name: &str) -> String {
    config(
        id,
        &format!("graphdb:ruleset \"{name}\" ;"),
        "made by the rest calls",
    )
}

/// One part of a multipart body: its name, its `Content-Type` if any, its content.
pub(crate) struct Part<'a> {
    name: &'a str,
    content_type: Option<&'a str>,
    content: &'a [u8],
}

/// The `config` part as GraphDB's clients send it: filename `config.ttl`, Turtle.
pub(crate) fn config_part(content: &str) -> Part<'_> {
    Part {
        name: "config",
        content_type: Some("text/turtle"),
        content: content.as_bytes(),
    }
}

/// `parts` as a `multipart/form-data` body, each with a filename, after `preamble`.
pub(crate) fn multipart(preamble: &[u8], parts: &[Part<'_>]) -> Vec<u8> {
    let mut body = preamble.to_vec();
    for part in parts {
        body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"; filename=\"config.ttl\"\r\n",
                part.name
            )
            .as_bytes(),
        );
        if let Some(content_type) = part.content_type {
            body.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(part.content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// A request body that counts the times it is polled: `content` at its first poll, then its
/// end, or, if it `stalls`, nothing more ever (the rest of a body that never comes).
struct Counted {
    content: Option<axum::body::Bytes>,
    stalls: bool,
    polls: Arc<AtomicUsize>,
}

impl Counted {
    /// `content` as a body, and the count of its polls.
    fn body(content: Vec<u8>, stalls: bool) -> (Body, Arc<AtomicUsize>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let counted = Counted {
            content: Some(content.into()),
            stalls,
            polls: Arc::clone(&polls),
        };
        (Body::new(counted), polls)
    }
}

impl http_body::Body for Counted {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        match self.content.take() {
            Some(content) => Poll::Ready(Some(Ok(http_body::Frame::data(content)))),
            None if self.stalls => Poll::Pending,
            None => Poll::Ready(None),
        }
    }
}

pub(crate) fn multipart_type() -> String {
    format!("multipart/form-data; boundary={BOUNDARY}")
}

/// `request` answered: its status, headers and body as text. Every request names the
/// server's host, as a client's does.
async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, String) {
    send_body(app, method, uri, headers, Body::from(body)).await
}

/// [`send`] with any body.
async fn send_body(
    app: &axum::Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> (StatusCode, HeaderMap, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", HOST);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// The creation of a repository from `parts`, with `headers` beside the multipart type.
async fn create(
    app: &axum::Router,
    headers: &[(&str, &str)],
    parts: &[Part<'_>],
) -> (StatusCode, HeaderMap, String) {
    let content_type = multipart_type();
    let mut all = vec![("content-type", content_type.as_str())];
    all.extend_from_slice(headers);
    send(
        app,
        Method::POST,
        "/rest/repositories",
        &all,
        multipart(b"", parts),
    )
    .await
}

/// Whether repository `id` exists, by RDF4J's size call (200 or 404).
async fn exists(app: &axum::Router, id: &str) -> bool {
    let (status, _, body) = send(
        app,
        Method::GET,
        &format!("/repositories/{id}/size"),
        &[],
        Vec::new(),
    )
    .await;
    assert!(
        status == StatusCode::OK || status == StatusCode::NOT_FOUND,
        "{id}: {status} {body}"
    );
    status == StatusCode::OK
}

/// A SPARQL update of repository `id` by RDF4J's statements call: its status.
async fn update(app: &axum::Router, id: &str, update: &str) -> StatusCode {
    let body = serde_urlencoded::to_string([("update", update)]).unwrap();
    let (status, _, text) = send(
        app,
        Method::POST,
        &format!("/repositories/{id}/statements"),
        &[("content-type", "application/x-www-form-urlencoded")],
        body.into_bytes(),
    )
    .await;
    assert!(status.is_success(), "{id}: {status} {text}");
    status
}

/// An ASK of repository `id` by RDF4J's query call.
async fn ask(app: &axum::Router, id: &str, query: &str) -> bool {
    let query = serde_urlencoded::to_string([("query", query)]).unwrap();
    let (status, _, body) = send(
        app,
        Method::GET,
        &format!("/repositories/{id}?{query}"),
        &[("accept", "application/sparql-results+json")],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{id}: {body}");
    serde_json::from_str::<Value>(&body).unwrap()["boolean"]
        .as_bool()
        .unwrap()
}

fn json(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|error| panic!("{error}: {body}"))
}

/// The object of repository `id` in the list `list`.
fn listed<'a>(list: &'a Value, id: &str) -> &'a Value {
    list.as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .find(|object| object["id"] == id)
        .unwrap_or_else(|| panic!("{id} not listed: {list}"))
}

/// A repository object of the list: exactly GraphDB's nine fields, each of its JSON type,
/// `uri` this server's absolute URL of the repository, `location` empty (this server),
/// `local` true.
fn assert_repository_object(object: &Value, id: &str) {
    let fields = [
        ("id", "string"),
        ("title", "string"),
        ("uri", "string"),
        ("type", "string"),
        ("sesameType", "string"),
        ("location", "string"),
        ("readable", "bool"),
        ("writable", "bool"),
        ("local", "bool"),
    ];
    let map = object
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {object}"));
    let mut names: Vec<&str> = map.keys().map(String::as_str).collect();
    names.sort_unstable();
    let mut expected: Vec<&str> = fields.iter().map(|(name, _)| *name).collect();
    expected.sort_unstable();
    assert_eq!(names, expected, "{object}");
    for (name, kind) in fields {
        let typed = match kind {
            "string" => map[name].is_string(),
            _ => map[name].is_boolean(),
        };
        assert!(typed, "{name} is not a {kind}: {object}");
    }
    assert_eq!(object["id"], id, "{object}");
    assert_eq!(
        object["uri"],
        format!("http://{HOST}/repositories/{id}"),
        "{object}"
    );
    assert_eq!(object["location"], "", "{object}");
    assert_eq!(object["local"], true, "{object}");
}

/// Spec: R1 lists every repository of the catalogue as JSON, to every reader, with no
/// `Accept`: the same ids as RDF4J's `GET /repositories`, each object GraphDB's nine fields.
#[tokio::test]
async fn rest_list_is_the_catalogue_as_json() {
    let app = crate::support::test_app().unwrap();
    let (status, _, body) = send(
        &app,
        Method::PUT,
        "/repositories/made-by-rest",
        &[("content-type", "text/turtle")],
        config_with_ruleset("made-by-rest", "empty").into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, headers, body) =
        send(&app, Method::GET, "/rest/repositories", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let content_type = headers["content-type"].to_str().unwrap();
    assert!(
        content_type.starts_with("application/json"),
        "{content_type}"
    );
    let list = json(&body);
    for id in ["nrese", "made-by-rest"] {
        assert_repository_object(listed(&list, id), id);
    }
    let mut rest_ids: Vec<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|object| object["id"].as_str().unwrap().to_owned())
        .collect();
    rest_ids.sort();
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/repositories",
        &[("accept", "application/sparql-results+json")],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut rdf4j_ids: Vec<String> = json(&body)["results"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"]["value"].as_str().unwrap().to_owned())
        .collect();
    rdf4j_ids.sort();
    assert_eq!(rest_ids, rdf4j_ids);
}

/// Spec: `uri` is built from `server.public_url` when that is set (a proxy's path prefix
/// kept), not from the request's host.
#[tokio::test]
async fn rest_list_uri_follows_the_public_url() {
    let state = crate::support::test_state_with_store_config(
        StoreConfig::default(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap()
    .with_public_url(Some("https://example.org/x".to_owned()));
    let app = crate::support::build_app(state);
    let (status, _, body) = send(&app, Method::GET, "/rest/repositories", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        listed(&json(&body), "nrese")["uri"],
        "https://example.org/x/repositories/nrese"
    );
}

/// Spec: R2 of an id no repository has is 404, a problem document (GraphDB's clients
/// read the 404 as "create it").
#[tokio::test]
async fn rest_probe_of_a_missing_repository_is_404() {
    let app = crate::support::test_app().unwrap();
    let (status, headers, body) = send(
        &app,
        Method::GET,
        "/rest/repositories/missing-one",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        headers["content-type"], "application/problem+json",
        "{body}"
    );
}

/// Spec: R3 creates the repository its multipart `config` part names (201, `Location`,
/// no body); R2 then finds it, and it serves RDF4J's calls: empty, and `CLEAR ALL` works.
#[tokio::test]
async fn rest_create_takes_the_multipart_config_and_probe_finds_it() {
    let app = crate::support::test_app().unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    let (status, headers, body) = create(&app, &[], &[config_part(&config)]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(headers["location"], "/rest/repositories/made-by-rest");
    assert!(body.is_empty(), "{body}");
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/rest/repositories/made-by-rest",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_repository_object(&json(&body), "made-by-rest");
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/repositories/made-by-rest/size",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!((status, body.trim()), (StatusCode::OK, "0"));
    assert_eq!(
        update(&app, "made-by-rest", "CLEAR ALL").await,
        StatusCode::NO_CONTENT
    );
}

/// Spec: R3 answers 409 only when a repository of exactly this id is open; any other
/// refusal the catalogue calls a conflict (here an id differing only in case) is the
/// server's state, 503 with the catalogue's reason, and makes nothing.
#[tokio::test]
async fn rest_create_conflicts_answer_409_only_for_the_same_id() {
    let app = crate::support::test_app().unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    for expected in [StatusCode::CREATED, StatusCode::CONFLICT] {
        let (status, _, body) = create(&app, &[], &[config_part(&config)]).await;
        assert_eq!(status, expected, "{body}");
    }
    let other_case = config_with_ruleset("Made-By-Rest", "empty");
    let (status, _, body) = create(&app, &[], &[config_part(&other_case)]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let detail = json(&body)["detail"].as_str().unwrap().to_owned();
    assert!(detail.contains("'made-by-rest'"), "{detail}");
    assert!(!exists(&app, "Made-By-Rest").await);
}

/// Spec: GraphDB's `ruleset` in the configuration sets the new repository's reasoning:
/// `rdfsplus-optimized` derives an instance's superclass.
#[tokio::test]
async fn rest_create_honours_the_ruleset() {
    let app = crate::support::test_app().unwrap();
    let config = config_with_ruleset("made-by-rest-rules", "rdfsplus-optimized");
    let (status, _, body) = create(&app, &[], &[config_part(&config)]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    update(
        &app,
        "made-by-rest-rules",
        "INSERT DATA { <urn:a> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:b> . \
         <urn:x> a <urn:a> }",
    )
    .await;
    assert!(ask(&app, "made-by-rest-rules", "ASK { <urn:x> a <urn:b> }").await);
}

/// Spec: R3 reads its `config` part within its own bound, 1 MiB, and the whole request
/// within that and 64 KiB of framing: past either, 413 and nothing made; the server goes
/// on serving.
#[tokio::test]
async fn rest_create_holds_the_config_to_its_bound() {
    let app = crate::support::test_app().unwrap();
    // A valid configuration one byte past the part's bound, by a long title.
    let empty = config("made-by-rest", "graphdb:ruleset \"empty\" ;", "");
    let over = config(
        "made-by-rest",
        "graphdb:ruleset \"empty\" ;",
        &"a".repeat(CONFIG_BOUND + 1 - empty.len()),
    );
    assert_eq!(over.len(), CONFIG_BOUND + 1);
    let (status, _, body) = create(&app, &[], &[config_part(&over)]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(!exists(&app, "made-by-rest").await);
    // A valid configuration after a preamble that takes the request past its bound: the
    // framework's body limit stops the reading.
    let small = config_with_ruleset("made-by-rest", "empty");
    let preamble = vec![b'p'; BODY_BOUND + 1];
    let (status, _, body) = send(
        &app,
        Method::POST,
        "/rest/repositories",
        &[("content-type", multipart_type().as_str())],
        multipart(&preamble, &[config_part(&small)]),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert!(!exists(&app, "made-by-rest").await);
    let (status, _, _) = send(&app, Method::GET, "/healthz", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::OK);
}

/// A GraphDB ruleset file (`.pie`): `parent` gives `child` the other way.
const FAMILY_PIE: &str = "Prefices\n{\n  ex : http://example.com/\n}\nAxioms\n{\n}\nRules\n{\nId: child\n  x <ex:parent> y\n  ------------------------------------\n  y <ex:child> x\n}\n";

/// A path as a Turtle string's content.
fn turtle_path(path: &std::path::Path) -> String {
    path.display().to_string().replace('\\', "\\\\")
}

/// Spec: R3 reads no ruleset file the configuration names, however it names it (any
/// predicate whose local name is `ruleset`, the last of several, any case, spaces around):
/// 400 with the refusal and no error of the file system, and nothing made. The control:
/// RDF4J's `PUT` reads the same file and reasons with its rule, so the file is readable and
/// valid.
#[tokio::test]
async fn rest_create_reads_no_ruleset_file() {
    let app = crate::support::test_app().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pie = dir.path().join("family.pie");
    std::fs::write(&pie, FAMILY_PIE).unwrap();
    let path = turtle_path(&pie);
    // On a file system that tells case apart this one doesn't exist: refused the same.
    let upper = turtle_path(&dir.path().join("FAMILY.PIE"));
    let shapes = [
        format!("graphdb:ruleset \"{path}\" ;"),
        format!("<urn:x#ruleset> \"{path}\" ;"),
        format!("owlim:ruleset \"empty\" ; graphdb:ruleset \"{path}\" ;"),
        format!("graphdb:ruleset \"  {upper}  \" ;"),
    ];
    let mut wrong = Vec::new();
    for shape in &shapes {
        let config = config("made-by-rest", shape, "made by the rest calls");
        let (status, _, body) = create(&app, &[], &[config_part(&config)]).await;
        let detail = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|document| document["detail"].as_str().map(str::to_owned));
        if status != StatusCode::BAD_REQUEST
            || detail.as_deref() != Some("this route reads no ruleset file")
        {
            wrong.push(format!("{shape}: {status} {body}"));
        }
        if exists(&app, "made-by-rest").await {
            wrong.push(format!("{shape}: a repository was made"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // The control: the first shape by RDF4J's PUT, which reads the file.
    let (status, _, body) = send(
        &app,
        Method::PUT,
        "/repositories/made-by-rest-rules",
        &[("content-type", "text/turtle")],
        config("made-by-rest-rules", &shapes[0], "control").into_bytes(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    update(
        &app,
        "made-by-rest-rules",
        "INSERT DATA { <http://example.com/a> <http://example.com/parent> <http://example.com/b> }",
    )
    .await;
    assert!(
        ask(
            &app,
            "made-by-rest-rules",
            "ASK { <http://example.com/b> <http://example.com/child> <http://example.com/a> }"
        )
        .await
    );
}

/// Spec: the multipart cases. A `config` part untyped or `application/octet-stream` is
/// Turtle; another type it can't read is 415; a second `config` part, a part of another
/// name, a location (parameter or GraphDB's header), no `config` part, or no
/// `rep:repositoryID` are 400; a body that isn't multipart is 415. Only the first makes a
/// repository.
#[tokio::test]
async fn rest_create_multipart_cases() {
    let app = crate::support::test_app().unwrap();
    let first = config_with_ruleset("made-by-rest", "empty");
    let config = config_with_ruleset("made-by-rest-rules", "empty");
    let no_id = config_with_ruleset("made-by-rest-rules", "empty")
        .replace("rep:repositoryID \"made-by-rest-rules\" ;", "");
    assert!(!no_id.contains("repositoryID"));
    let typed = |content_type| Part {
        name: "config",
        content_type,
        content: config.as_bytes(),
    };
    let octet = Part {
        name: "config",
        content_type: Some("application/octet-stream"),
        content: first.as_bytes(),
    };
    let other = Part {
        name: "other",
        content_type: Some("text/plain"),
        content: b"anything",
    };
    let content_type = multipart_type();
    let mut wrong = Vec::new();
    let mut check = |case: &str, got: (StatusCode, HeaderMap, String), expected: StatusCode| {
        if got.0 != expected {
            wrong.push(format!("{case}: {} (expected {expected}) {}", got.0, got.2));
        }
    };
    check(
        "octet-stream",
        create(&app, &[], &[octet]).await,
        StatusCode::CREATED,
    );
    check(
        "text/html",
        create(&app, &[], &[typed(Some("text/html"))]).await,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
    );
    check(
        "two config parts",
        create(&app, &[], &[config_part(&config), config_part(&config)]).await,
        StatusCode::BAD_REQUEST,
    );
    check(
        "another part",
        create(&app, &[], &[other, config_part(&config)]).await,
        StatusCode::BAD_REQUEST,
    );
    check(
        "not multipart",
        send(
            &app,
            Method::POST,
            "/rest/repositories",
            &[("content-type", "text/turtle")],
            config.clone().into_bytes(),
        )
        .await,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
    );
    check(
        "location parameter",
        send(
            &app,
            Method::POST,
            "/rest/repositories?location=http%3A%2F%2Felsewhere.example%3A7200",
            &[("content-type", content_type.as_str())],
            multipart(b"", &[config_part(&config)]),
        )
        .await,
        StatusCode::BAD_REQUEST,
    );
    check(
        "location header",
        create(
            &app,
            &[(
                "x-graphdb-repository-location",
                "http://elsewhere.example:7200",
            )],
            &[config_part(&config)],
        )
        .await,
        StatusCode::BAD_REQUEST,
    );
    check(
        "no config part",
        create(&app, &[], &[]).await,
        StatusCode::BAD_REQUEST,
    );
    check(
        "no rep:repositoryID",
        create(&app, &[], &[config_part(&no_id)]).await,
        StatusCode::BAD_REQUEST,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(exists(&app, "made-by-rest").await);
    assert!(!exists(&app, "made-by-rest-rules").await);
    // An untyped part is Turtle.
    let untyped = typed(None);
    let (status, _, body) = create(&app, &[], &[untyped]).await;
    assert_eq!(status, StatusCode::CREATED, "untyped: {body}");
    let (status, _, body) = send(
        &app,
        Method::DELETE,
        "/repositories/made-by-rest-rules",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // A part of another RDF type the server reads is read in it.
    let n_triples = "_:r <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.openrdf.org/config/repository#Repository> .
_:r <http://www.openrdf.org/config/repository#repositoryID> \"made-by-rest-rules\" .
_:r <http://www.openrdf.org/config/repository#repositoryImpl> _:i .
_:i <http://www.openrdf.org/config/repository#repositoryType> \"graphdb:SailRepository\" .
_:i <http://www.openrdf.org/config/repository/sail#sailImpl> _:s .
_:s <http://www.openrdf.org/config/sail#sailType> \"graphdb:Sail\" .
_:s <http://www.ontotext.com/config/graphdb#ruleset> \"empty\" .
";
    let part = Part {
        name: "config",
        content_type: Some("application/n-triples"),
        content: n_triples.as_bytes(),
    };
    let (status, _, body) = create(&app, &[], &[part]).await;
    assert_eq!(status, StatusCode::CREATED, "application/n-triples: {body}");
}

/// Spec: a part other than the one `config` is refused at its headers, its content unread:
/// a second part whose content never ends is answered 400 at once, and nothing is made.
#[tokio::test]
async fn rest_create_refuses_another_part_before_its_content() {
    let app = crate::support::test_app().unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    // The config part whole, then another part's headers and the start of a content that
    // never ends (no closing boundary ever comes).
    let mut sent = multipart(b"", &[config_part(&config)]);
    sent.truncate(sent.len() - format!("--{BOUNDARY}--\r\n").len());
    sent.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"other\"\r\n\r\nthe start of"
        )
        .as_bytes(),
    );
    let (body, _) = Counted::body(sent, true);
    let content_type = multipart_type();
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        send_body(
            &app,
            Method::POST,
            "/rest/repositories",
            &[("content-type", content_type.as_str())],
            body,
        ),
    )
    .await;
    let Ok((status, _, text)) = answer else {
        panic!("no answer within 5 s: the reader waited for the other part's content");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(!exists(&app, "made-by-rest").await);
}

/// Spec: a request a browser marks as coming from another site is refused before any byte
/// of its body is read (a small body of declared length too, which authentication would
/// read ahead). A request without the mark is authenticated as on every route, authentication
/// reading a small body ahead of its answer, and served.
#[tokio::test]
async fn rest_create_refuses_a_marked_request_before_reading_its_body() {
    let app = crate::support::test_app_with_policy(PolicyConfig {
        auth: AuthConfig::BearerStatic(StaticBearerConfig {
            read_token: None,
            admin_token: "admin-token".to_owned(),
        }),
        ..PolicyConfig::default()
    })
    .unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    let sent = multipart(b"", &[config_part(&config)]);
    let length = sent.len().to_string();
    let content_type = multipart_type();
    let admin = ("authorization", "Bearer admin-token");
    let typed = ("content-type", content_type.as_str());
    let declared = ("content-length", length.as_str());
    let post = |headers: Vec<(&'static str, &'static str)>| {
        let (body, polls) = Counted::body(sent.clone(), false);
        let mut all = vec![typed, declared];
        all.extend(headers);
        let app = &app;
        async move {
            let (status, _, text) =
                send_body(app, Method::POST, "/rest/repositories", &all, body).await;
            (status, polls.load(Ordering::SeqCst), text)
        }
    };
    let (status, polls, text) = post(vec![admin, ("sec-fetch-site", "cross-site")]).await;
    assert_eq!((status, polls), (StatusCode::FORBIDDEN, 0), "{text}");
    // Nothing made: asked as the administrator, as this server requires credentials.
    let (status, _, text) = send(
        &app,
        Method::GET,
        "/repositories/made-by-rest/size",
        &[admin],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
    // Without the mark: no credentials, refused after the body was read ahead.
    let (status, polls, text) = post(Vec::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert!(polls > 0, "authentication read the small body ahead");
    let (status, _, text) = post(vec![admin]).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
}

/// Spec: on a read replica the creation is not served (the deployment posture's 404 for
/// an administrator's change), before the catalogue is asked; nothing is made.
#[tokio::test]
async fn rest_create_on_a_read_replica_is_404() {
    use nrese_server::replication::{ReplicationConfig, ReplicationMode};
    let dir = tempfile::tempdir().unwrap();
    let store = nrese_store::StoreService::new(StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(dir.path())
    })
    .unwrap();
    let state = nrese_server::AppState::new(
        store,
        nrese_reasoner::ReasonerService::new(ReasonerConfig::default()),
        PolicyConfig::default(),
        nrese_server::ai::AiSuggestionService::disabled(),
        nrese_server::DeploymentPosture::OpenWorkbench,
    )
    .with_replication(ReplicationConfig {
        mode: ReplicationMode::Replica,
        primary: Some("http://127.0.0.1:9".to_owned()),
        ..ReplicationConfig::default()
    });
    state.mark_ready();
    let app = crate::support::build_app(state);
    let config = config_with_ruleset("made-by-rest", "empty");
    let (status, _, body) = create(&app, &[], &[config_part(&config)]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = send(&app, Method::GET, "/rest/repositories", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        json(&body)
            .as_array()
            .unwrap()
            .iter()
            .all(|object| object["id"] != "made-by-rest"),
        "{body}"
    );
}

/// Spec: R3 refuses a request a browser marks as coming from another site (403, nothing
/// made): `Sec-Fetch-Site` other than `same-origin` or `none`, or, without it, an `Origin`
/// that isn't the server's own, `null` included. A request marked same-origin, or not
/// marked at all (every client that isn't a browser), is served.
#[tokio::test]
async fn rest_create_refuses_a_request_marked_from_another_site() {
    let app = crate::support::test_app().unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    let mut wrong = Vec::new();
    for mark in [
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-site", "same-site"),
        ("origin", "https://elsewhere.example"),
        ("origin", "null"),
    ] {
        let (status, _, body) = create(&app, &[mark], &[config_part(&config)]).await;
        if status != StatusCode::FORBIDDEN {
            wrong.push(format!("{mark:?}: {status} {body}"));
        }
        if exists(&app, "made-by-rest").await {
            wrong.push(format!("{mark:?}: a repository was made"));
            break;
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let (status, _, body) = create(
        &app,
        &[("sec-fetch-site", "same-origin")],
        &[config_part(&config)],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let unmarked = config_with_ruleset("made-by-rest-rules", "empty");
    let (status, _, body) = create(&app, &[], &[config_part(&unmarked)]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Spec: while the default repository can't serve, the three calls still answer: they
/// don't touch it (the list and the probe read the catalogue, which lists it unreadable).
#[tokio::test]
async fn rest_routes_answer_while_the_default_is_unavailable() {
    let state = crate::support::test_state_with_store_config(
        StoreConfig::default(),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    state
        .store()
        .unavailable_flag()
        .set("a change failed".to_owned())
        .unwrap();
    let app = crate::support::build_app(state);
    let (status, _, body) = send(&app, Method::GET, "/rest/repositories", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(listed(&json(&body), "nrese")["readable"], false, "{body}");
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/rest/repositories/missing-one",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let config = config_with_ruleset("made-by-rest", "empty");
    let (status, _, body) = create(&app, &[], &[config_part(&config)]).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/rest/repositories/nrese",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(json(&body)["readable"], false, "{body}");
}

/// Spec: R3 is an administrator's, as RDF4J's `PUT /repositories/{id}` is: a reader is
/// refused (403, nothing made) and may still list.
#[tokio::test]
async fn rest_create_needs_the_admin_right() {
    let app = crate::support::test_app_with_policy(PolicyConfig {
        auth: AuthConfig::BearerStatic(StaticBearerConfig {
            read_token: Some("reader-token".to_owned()),
            admin_token: "admin-token".to_owned(),
        }),
        ..PolicyConfig::default()
    })
    .unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    let reader = ("authorization", "Bearer reader-token");
    let (status, _, body) = create(&app, &[reader], &[config_part(&config)]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/repositories/made-by-rest/size",
        &[("authorization", "Bearer admin-token")],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = send(
        &app,
        Method::GET,
        "/rest/repositories",
        &[reader],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A reader without credentials, where the server requires them, is refused the list.
    let (status, _, body) = send(&app, Method::GET, "/rest/repositories", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

/// Spec: nothing else of that API is served, and what isn't is one answer, 404: another
/// method on these paths, another `/rest/` path. `HEAD` is answered as HTTP answers it, as
/// `GET` without the body.
#[tokio::test]
async fn rest_serves_nothing_else() {
    let app = crate::support::test_app().unwrap();
    let config = config_with_ruleset("made-by-rest", "empty");
    let mut wrong = Vec::new();
    for (method, uri, expected) in [
        (Method::PUT, "/rest/repositories", StatusCode::NOT_FOUND),
        (
            Method::PUT,
            "/rest/repositories/made-by-rest",
            StatusCode::NOT_FOUND,
        ),
        (
            Method::DELETE,
            "/rest/repositories/made-by-rest",
            StatusCode::NOT_FOUND,
        ),
        (
            Method::POST,
            "/rest/repositories/made-by-rest",
            StatusCode::NOT_FOUND,
        ),
        (Method::GET, "/rest/locations", StatusCode::NOT_FOUND),
        (Method::HEAD, "/rest/repositories", StatusCode::OK),
        (Method::HEAD, "/rest/repositories/nrese", StatusCode::OK),
    ] {
        let (status, _, body) = send(
            &app,
            method.clone(),
            uri,
            &[("content-type", multipart_type().as_str())],
            multipart(b"", &[config_part(&config)]),
        )
        .await;
        let bodiless = method != Method::HEAD || body.is_empty();
        if status != expected || !bodiless {
            wrong.push(format!(
                "{method} {uri}: {status} (expected {expected}) {body}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
