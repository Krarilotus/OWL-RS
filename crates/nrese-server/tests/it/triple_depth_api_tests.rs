//! A write that would store a triple term nested deeper than the store's limit is the
//! client's error on every route that writes: a 400 whose text names the term's depth, the
//! limit and the setting that sets it. Never a 500. So is a query or an update that would
//! build such a term: the whole request is refused, no value left out of its answer and no
//! part of the update applied.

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

/// The query `text` sent with `accept`: its status and text.
async fn query(
    app: &Router,
    accept: &str,
    text: &str,
) -> Result<(StatusCode, String), Box<dyn std::error::Error>> {
    let headers = [
        ("content-type", "application/sparql-query"),
        ("accept", accept),
    ];
    let (status, _, body) = send(
        app,
        Method::POST,
        "/dataset/query",
        &headers,
        text.to_owned(),
    )
    .await?;
    Ok((status, body))
}

/// The term `TRIPLE()` builds one level above `:r :p`'s object.
const ONE_MORE: &str = "TRIPLE(<http://example.com/s>, <http://example.com/p>, ?t)";

/// A query that would build a term one level past the limit, by `TRIPLE()` in `BIND`, in
/// the projection or in a filter, is refused whole with the error that names the limit:
/// never answered with the value left unbound or the row filtered out. A `SELECT` in JSON
/// and TSV; an `ASK` in JSON (TSV has no boolean form).
#[tokio::test]
async fn a_query_building_a_term_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let app = holding_the_bound().await?;
    let (json, tsv) = (
        "application/sparql-results+json",
        "text/tab-separated-values",
    );
    let queries = [
        (
            format!(
                "SELECT ?u WHERE {{ <http://example.com/r> <http://example.com/p> ?t BIND({ONE_MORE} AS ?u) }}"
            ),
            &[json, tsv][..],
        ),
        (
            format!(
                "SELECT ({ONE_MORE} AS ?u) WHERE {{ <http://example.com/r> <http://example.com/p> ?t }}"
            ),
            &[json, tsv][..],
        ),
        (
            format!(
                "ASK {{ <http://example.com/r> <http://example.com/p> ?t FILTER(isTRIPLE({ONE_MORE})) }}"
            ),
            &[json][..],
        ),
    ];
    for (text, accepts) in &queries {
        for accept in *accepts {
            let (status, body) = query(&app, accept, text).await?;
            assert!(refused(status, &body), "{accept}: {text}: {status}: {body}");
        }
    }
    Ok(())
}

/// A filter that would build a term one level past the limit refuses the query whole even
/// where another disjunct, or another conjunct under a `!`, already decides the filter, and
/// whether or not the store holds the term's subject: `TRIPLE()`'s subject here is an IRI the
/// store doesn't hold.
#[tokio::test]
async fn a_build_past_the_limit_is_refused_whatever_else_decides_its_filter() -> TestResult {
    let app = holding_the_bound().await?;
    let build = "isTRIPLE(TRIPLE(<http://example.com/new>, <http://example.com/p>, ?t))";
    let mut answered = Vec::new();
    for filter in [
        format!("isTRIPLE(?t) || {build}"),
        format!("!(!isTRIPLE(?t) && {build})"),
    ] {
        let text = format!(
            "SELECT ?t WHERE {{ <http://example.com/r> <http://example.com/p> ?t FILTER({filter}) }}"
        );
        let (status, body) = query(&app, "application/sparql-results+json", &text).await?;
        if !refused(status, &body) {
            answered.push(format!("{filter}: {status}: {body}"));
        }
    }
    assert!(answered.is_empty(), "{answered:#?}");
    Ok(())
}

/// `TRIPLE()` whose subject is no IRI or blank node is an error, and its object is never
/// built (SPARQL 1.2 §17.4.6.1): the value is unbound however deep that object would be,
/// and nothing is refused.
#[tokio::test]
async fn a_triple_with_a_literal_subject_builds_no_object_and_refuses_nothing() -> TestResult {
    let app = holding_the_bound().await?;
    let text = format!(
        "SELECT ?t ?u WHERE {{ <http://example.com/r> <http://example.com/p> ?t \
         BIND(TRIPLE(0, <http://example.com/p>, {ONE_MORE}) AS ?u) }}"
    );
    let (status, body) = query(&app, "text/tab-separated-values", &text).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rows(&body), [format!("{}\t", deep(B))]);
    Ok(())
}

/// `sameTerm` whose first argument is an error (`SUBJECT` of an IRI the store doesn't hold,
/// no triple term) is that error without its second being evaluated: a `TRIPLE()` there
/// builds nothing and refuses nothing, and the filter's other disjunct keeps the row.
#[tokio::test]
async fn a_same_term_whose_first_argument_fails_builds_no_second_and_refuses_nothing() -> TestResult
{
    let app = holding_the_bound().await?;
    let text = format!(
        "SELECT ?t WHERE {{ <http://example.com/r> <http://example.com/p> ?t \
         FILTER(sameTerm(SUBJECT(<http://example.com/new>), {ONE_MORE}) || BOUND(?t)) }}"
    );
    let (status, body) = query(&app, "text/tab-separated-values", &text).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rows(&body), [deep(B)]);
    Ok(())
}

/// A `CONSTRUCT` that would build a term one level past the limit, in its template or by
/// `TRIPLE()` in `BIND`, is refused whole with the error that names the limit: never
/// answered with that triple left out.
#[tokio::test]
async fn a_construct_building_a_term_past_the_limit_is_a_bad_request_naming_it() -> TestResult {
    let app = holding_the_bound().await?;
    let queries = [
        "CONSTRUCT { <http://example.com/r> <http://example.com/q> \
             <<( <http://example.com/s> <http://example.com/p> ?t )>> } \
         WHERE { <http://example.com/r> <http://example.com/p> ?t }"
            .to_owned(),
        format!(
            "CONSTRUCT {{ <http://example.com/r> <http://example.com/q> ?u }} \
             WHERE {{ <http://example.com/r> <http://example.com/p> ?t BIND({ONE_MORE} AS ?u) }}"
        ),
    ];
    for text in &queries {
        for accept in ["application/n-triples", "text/turtle"] {
            let (status, body) = query(&app, accept, text).await?;
            assert!(refused(status, &body), "{accept}: {text}: {status}: {body}");
        }
    }
    Ok(())
}

/// An update whose `INSERT` takes a term that `TRIPLE()` would build one level past the
/// limit is refused whole with the error that names the limit, and its `DELETE` is not
/// applied: the store still holds the term it read.
#[tokio::test]
async fn an_update_binding_a_term_past_the_limit_is_refused_whole() -> TestResult {
    let app = holding_the_bound().await?;
    let update = format!(
        "DELETE {{ <http://example.com/r> <http://example.com/p> ?t }} \
         INSERT {{ <http://example.com/r> <http://example.com/q> ?u }} \
         WHERE {{ <http://example.com/r> <http://example.com/p> ?t BIND({ONE_MORE} AS ?u) }}"
    );
    let headers = [("content-type", "application/sparql-update")];
    let (status, _, text) = send(&app, Method::POST, "/dataset/update", &headers, update).await?;
    assert!(refused(status, &text), "{status}: {text}");
    let json = "application/sparql-results+json";
    let (status, kept) = query(
        &app,
        json,
        "ASK { <http://example.com/r> <http://example.com/p> ?t }",
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert!(kept.contains("true"), "the term read is gone: {kept}");
    Ok(())
}

/// The rows of a TSV answer without its header, sorted.
fn rows(tsv: &str) -> Vec<&str> {
    let mut rows: Vec<&str> = tsv.lines().skip(1).collect();
    rows.sort_unstable();
    rows
}

/// A term at the limit is answered with its value: a query that adds no level builds
/// nothing past the limit, so nothing is refused.
#[tokio::test]
async fn a_term_at_the_limit_is_read_with_its_value() -> TestResult {
    let app = holding_the_bound().await?;
    let text = "SELECT ?t WHERE { <http://example.com/r> <http://example.com/p> ?t }";
    let (status, body) = query(&app, "text/tab-separated-values", text).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(rows(&body), [deep(B).as_str()]);
    Ok(())
}

/// A term at the limit is compared, and rebuilt from its `SUBJECT`, `PREDICATE` and
/// `OBJECT`, as any other term: neither adds a level, so nothing is refused.
#[tokio::test]
async fn a_term_at_the_limit_is_compared_and_rebuilt() -> TestResult {
    let app = holding_the_bound().await?;
    let read = "<http://example.com/r> <http://example.com/p>";
    let rebuilt = "TRIPLE(SUBJECT(?t), PREDICATE(?t), OBJECT(?t))";
    let queries = [
        format!("ASK {{ {read} ?t . {read} ?u FILTER(?t = ?u) }}"),
        format!("ASK {{ {read} ?t FILTER(sameTerm({rebuilt}, ?t)) }}"),
        format!("ASK {{ {read} ?t BIND({rebuilt} AS ?u) FILTER(sameTerm(?u, ?t)) }}"),
    ];
    for text in &queries {
        let (status, body) = query(&app, "application/sparql-results+json", text).await?;
        assert_eq!(status, StatusCode::OK, "{text}: {body}");
        assert!(body.contains("true"), "{text}: {body}");
    }
    Ok(())
}

/// A triple term pattern matches stored terms and builds none: where the term it would
/// compose is one level past the limit, no stored term is it, and the query is answered
/// with its other rows, in a basic graph pattern, an `OPTIONAL` and an `EXISTS` alike.
#[tokio::test]
async fn a_pattern_one_level_above_a_term_at_the_limit_matches_nothing() -> TestResult {
    let app = holding_the_bound().await?;
    let data = "INSERT DATA { <http://example.com/a> <http://example.com/p> <http://example.com/b> . \
         <http://example.com/x> <http://example.com/q> \
         <<( <http://example.com/a> <http://example.com/p> <http://example.com/b> )>> }";
    let update = [("content-type", "application/sparql-update")];
    let (status, _, text) = send(
        &app,
        Method::POST,
        "/dataset/update",
        &update,
        data.to_owned(),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    let read = "?s <http://example.com/p> ?o";
    let quoted = "?r <http://example.com/q> <<( ?s <http://example.com/p> ?o )>>";
    let (a, r, x) = (
        "<http://example.com/a>",
        "<http://example.com/r>",
        "<http://example.com/x>",
    );
    let cases = [
        (
            format!("SELECT ?r WHERE {{ {read} . {quoted} }}"),
            vec![x.to_owned()],
        ),
        (
            format!("SELECT ?s ?r WHERE {{ {read} OPTIONAL {{ {read} . {quoted} }} }}"),
            vec![format!("{a}\t{x}"), format!("{r}\t")],
        ),
        (
            format!("SELECT ?s WHERE {{ {read} FILTER EXISTS {{ {read} . {quoted} }} }}"),
            vec![a.to_owned()],
        ),
    ];
    for (text, expected) in &cases {
        let (status, body) = query(&app, "text/tab-separated-values", text).await?;
        assert_eq!(status, StatusCode::OK, "{text}: {body}");
        assert_eq!(rows(&body), *expected, "{text}");
    }
    Ok(())
}

/// A `CONSTRUCT` template's triple term with a literal subject, or an unbound predicate,
/// is no RDF triple, and its instance gives no triple (SPARQL 1.1 §16.2) however deep its
/// object: nothing is built, so nothing is refused, and the template's other triples are
/// answered.
#[tokio::test]
async fn a_template_instance_that_is_no_triple_refuses_nothing() -> TestResult {
    let app = holding_the_bound().await?;
    let text = "CONSTRUCT { <http://example.com/r> <http://example.com/seen> ?l . \
         <http://example.com/r> <http://example.com/q> <<( ?l <http://example.com/p> ?t )>> . \
         <http://example.com/r> <http://example.com/q> <<( <http://example.com/s> ?none ?t )>> } \
         WHERE { <http://example.com/r> <http://example.com/p> ?t BIND(\"lit\" AS ?l) }";
    let (status, body) = query(&app, "application/n-triples", text).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let triples: Vec<&str> = body
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with("VERSION"))
        .collect();
    assert_eq!(
        triples,
        ["<http://example.com/r> <http://example.com/seen> \"lit\" ."]
    );
    Ok(())
}
