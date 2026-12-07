//! `INSERT DATA` and `DELETE DATA` hold RDF statements only. An update whose data holds what
//! RDF can't (a variable, a literal subject; a blank node in `DELETE DATA`) is refused with a
//! syntax error that names the term and points at the statement holding it, or at the graph
//! name when that is the term (SPARQL 1.1 Update §3.1.1–3.1.2 and its grammar's note 8,
//! RDF 1.1 Concepts §3.1; the error's place and cause as `docs/ops/http-api.md` describes).

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::util::ServiceExt;

use crate::support::{body_text, test_app};

#[tokio::test]
async fn data_that_rdf_cant_hold_is_refused_at_its_term() -> Result<(), Box<dyn std::error::Error>>
{
    let app = test_app()?;
    for (update, detail) in [
        (
            "INSERT DATA {\n  <http://example.com/a> <http://example.com/p> \"y\" .\n  \"x\" <http://example.com/p> <http://example.com/b> .\n}",
            "SPARQL syntax error: line 3, column 3: INSERT DATA can't hold the literal \"x\" as a subject",
        ),
        (
            "INSERT DATA { <http://example.com/a> <http://example.com/p> ?value }",
            "SPARQL syntax error: line 1, column 15: INSERT DATA can't hold the variable ?value as an object",
        ),
        (
            "INSERT DATA { GRAPH ?g { <http://example.com/a> <http://example.com/p> <http://example.com/b> } }",
            "SPARQL syntax error: line 1, column 21: INSERT DATA can't hold the variable ?g as a graph name",
        ),
        (
            "DELETE DATA { _:b <http://example.com/p> <http://example.com/o> }",
            "SPARQL syntax error: line 1, column 15: DELETE DATA can't hold a blank node as a subject",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/dataset/update")
                    .method(Method::POST)
                    .header("content-type", "application/sparql-update")
                    .body(Body::from(update))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{update}");
        let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
        assert_eq!(problem["detail"], detail, "{update}");
    }
    Ok(())
}

/// A refused term is shown as an excerpt, so the error stays small however long the term
/// is: at most 200 bytes of it (the bound `nrese_sparql_syntax::term::REFUSED_TERM_BYTES`
/// states), cut on a character boundary and marked with `…`.
#[tokio::test]
async fn a_refused_term_is_shown_as_a_bounded_excerpt() -> Result<(), Box<dyn std::error::Error>> {
    const TERM_BYTES: usize = 200;
    let app = test_app()?;
    let literal = format!("\"{}\"", "a".repeat(1 << 20));
    let update =
        format!("INSERT DATA {{ {literal} <http://example.com/p> <http://example.com/o> }}");
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/update")
                .method(Method::POST)
                .header("content-type", "application/sparql-update")
                .body(Body::from(update))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let problem: serde_json::Value = serde_json::from_str(&body_text(response).await?)?;
    let detail = problem["detail"]
        .as_str()
        .ok_or("the problem has a detail")?;
    let before = "SPARQL syntax error: line 1, column 15: INSERT DATA can't hold the literal ";
    let after = " as a subject";
    assert!(
        detail.len() <= before.len() + TERM_BYTES + '…'.len_utf8() + after.len(),
        "the detail has {} bytes",
        detail.len()
    );
    assert!(
        detail.starts_with(before) && detail.ends_with(after),
        "{detail}"
    );
    let shown = &detail[before.len()..detail.len() - after.len()];
    assert!(
        shown.starts_with("\"aaaa") && shown.ends_with('…'),
        "{shown}"
    );
    Ok(())
}
