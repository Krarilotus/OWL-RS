//! A write that would store a triple term nested deeper than the store's limit is the
//! client's error on every route that writes: a 400 whose text names the term's depth, the
//! limit and the setting that sets it. Never a 500.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_rdf::MAX_TRIPLE_TERM_DEPTH as B;
use nrese_server::auth::{AuthConfig, StaticBearerConfig};
use nrese_server::policy::PolicyConfig;
use tower::util::ServiceExt;

use crate::support::{body_text, test_app, test_app_with_policy};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A triple term `depth` levels deep as N-Triples text.
fn deep(depth: usize) -> String {
    let open = "<<( <http://example.com/s> <http://example.com/p> ".repeat(depth);
    format!("{open}<http://example.com/leaf>{}", " )>>".repeat(depth))
}

/// One statement whose object is a term `depth` levels deep.
fn statement(depth: usize) -> String {
    format!(
        "<http://example.com/r> <http://example.com/q> {} .\n",
        deep(depth)
    )
}

/// The update that wraps `:r :p`'s object one level deeper into `:r :q`.
const WRAP: &str = "INSERT { <http://example.com/r> <http://example.com/q> \
     <<( <http://example.com/s> <http://example.com/p> ?t )>> } \
     WHERE { <http://example.com/r> <http://example.com/p> ?t }";

/// The status, `location` header and text of `body` sent to `path`.
async fn send(
    app: &Router,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: String,
) -> Result<(StatusCode, String, String), Box<dyn std::error::Error>> {
    let mut request = Request::builder().uri(path).method(method);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app.clone().oneshot(request.body(Body::from(body))?).await?;
    let status = response.status();
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    Ok((status, location, body_text(response).await?))
}

/// An app whose store holds `:r :p` with a term `B` deep.
async fn holding_the_bound() -> Result<Router, Box<dyn std::error::Error>> {
    let app = test_app()?;
    let data = format!(
        "INSERT DATA {{ <http://example.com/r> <http://example.com/p> {} }}",
        deep(B)
    );
    let update = [("content-type", "application/sparql-update")];
    let (status, _, text) = send(&app, Method::POST, "/dataset/update", &update, data).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    Ok(app)
}

/// Whether `status` and `text` are the refusal of a term one level past the limit.
fn refused(status: StatusCode, text: &str) -> bool {
    status == StatusCode::BAD_REQUEST
        && text.contains(&format!(
            "nested {} levels deep is deeper than the limit of {B}",
            B + 1
        ))
        && text.contains("rdf.max_triple_term_depth")
}

/// An update's template, a Graph Store write and an import (N-Triples and Turtle).
#[tokio::test]
async fn a_write_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let app = holding_the_bound().await?;
    let past = statement(B + 1);
    let (import, past) = ("/api/v1/repositories/nrese/import", past.as_str());
    let (sparql, nt) = ("application/sparql-update", "application/n-triples");
    let writes = [
        (Method::POST, "/dataset/update", sparql, WRAP),
        (Method::PUT, "/dataset/data", nt, past),
        (Method::POST, "/dataset/data", nt, past),
        (Method::POST, import, nt, past),
        (Method::POST, import, "text/turtle", past),
    ];
    for (method, path, media, body) in writes {
        let headers = [("content-type", media)];
        let (status, _, text) = send(&app, method.clone(), path, &headers, body.to_owned()).await?;
        assert!(refused(status, &text), "{method} {path} {media}: {text}");
    }
    Ok(())
}

#[tokio::test]
async fn a_restore_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let app = test_app_with_policy(PolicyConfig {
        auth: AuthConfig::BearerStatic(StaticBearerConfig {
            read_token: Some("reader".to_owned()),
            admin_token: "admin".to_owned(),
        }),
        ..PolicyConfig::default()
    })?;
    let headers = [
        ("authorization", "Bearer admin"),
        ("content-type", "application/n-quads"),
    ];
    let path = "/ops/api/admin/dataset/restore";
    let (status, _, text) = send(&app, Method::POST, path, &headers, statement(B + 1)).await?;
    assert!(refused(status, &text), "{status}: {text}");
    Ok(())
}

#[tokio::test]
async fn a_transactions_read_of_a_write_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let app = holding_the_bound().await?;
    let begin = "/repositories/nrese/transactions";
    let (status, location, text) = send(&app, Method::POST, begin, &[], String::new()).await?;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let at = location
        .find("/repositories/")
        .map_or(location.as_str(), |start| &location[start..])
        .to_owned();
    let update = [("content-type", "application/sparql-update")];
    let staged = format!("{at}?action=UPDATE");
    let (status, _, text) = send(&app, Method::PUT, &staged, &update, WRAP.to_owned()).await?;
    assert_eq!(status, StatusCode::OK, "{text}");
    for action in ["GET", "SIZE"] {
        let read = format!("{at}?action={action}");
        let (status, _, text) = send(&app, Method::PUT, &read, &[], String::new()).await?;
        assert!(refused(status, &text), "{action}: {status}: {text}");
    }
    Ok(())
}
