//! A request that would build or store a triple term nested deeper than the store's limit
//! is the client's error: a 400 whose text names the term's depth, the limit and the setting
//! that sets it, for a query and for an update alike. Never a 500.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nrese_rdf::MAX_TRIPLE_TERM_DEPTH as B;
use tower::util::ServiceExt;

use crate::support::{body_text, test_app};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// `n` binds feeding `TRIPLE()` its own output, from `?b0`.
fn chain(n: usize) -> String {
    (1..=n)
        .map(|i| {
            format!(
                " BIND(TRIPLE(<http://example.com/s>, <http://example.com/p>, ?b{}) AS ?b{i})",
                i - 1
            )
        })
        .collect()
}

/// The status and text of `body` sent to `path` as `media_type`.
async fn post(
    path: &str,
    media_type: &str,
    body: String,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let response = test_app()?
        .oneshot(
            Request::builder()
                .uri(path)
                .method(Method::POST)
                .header("content-type", media_type)
                .body(Body::from(body))?,
        )
        .await?;
    let status = response.status();
    Ok((status, body_text(response).await?))
}

/// What the refusal of a term one level past the limit says.
fn names_the_depth_and_limit(text: &str) -> bool {
    text.contains(&format!(
        "nested {} levels deep is deeper than the limit of {B}",
        B + 1
    )) && text.contains("rdf.max_triple_term_depth")
}

#[tokio::test]
async fn a_query_building_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let query = format!(
        "SELECT ?b{} WHERE {{ BIND(<http://example.com/o> AS ?b0){} }}",
        B + 1,
        chain(B + 1)
    );
    let (status, text) = post("/dataset/query", "application/sparql-query", query).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(names_the_depth_and_limit(&text), "{text}");
    Ok(())
}

#[tokio::test]
async fn an_update_storing_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let update = format!(
        "INSERT {{ <http://example.com/r> <http://example.com/p> ?b{} }} \
         WHERE {{ BIND(<http://example.com/o> AS ?b0){} }}",
        B + 1,
        chain(B + 1)
    );
    let (status, text) = post("/dataset/update", "application/sparql-update", update).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(names_the_depth_and_limit(&text), "{text}");
    Ok(())
}
