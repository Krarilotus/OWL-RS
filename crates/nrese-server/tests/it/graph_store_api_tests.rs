use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use tower::util::ServiceExt;

use crate::support::{body_text, test_app};

#[tokio::test]
async fn graph_put_rejects_unsupported_content_type_with_problem_json()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/data?graph=http%3A%2F%2Fexample.com%2Funsupported")
                .method(Method::PUT)
                .header("content-type", "application/json")
                .body(Body::from("{\"not\":\"rdf\"}"))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json")
    );
    let text = body_text(response).await?;
    assert!(text.contains("unsupported graph content type"));

    Ok(())
}

#[tokio::test]
async fn graph_put_rejects_malformed_turtle_with_problem_json()
-> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/data?graph=http%3A%2F%2Fexample.com%2Fmalformed")
                .method(Method::PUT)
                .header("content-type", "text/turtle")
                .body(Body::from(
                    "@prefix ex: <http://example.com/> . ex:broken ex:p ",
                ))?,
        )
        .await?;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("application/problem+json")
    );
    let text = body_text(response).await?;
    assert!(text.contains("Bad Request"));

    Ok(())
}

#[tokio::test]
async fn graph_put_honors_content_location_as_base_iri() -> Result<(), Box<dyn std::error::Error>> {
    let app = test_app()?;
    let put_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dataset/data")
                .method(Method::PUT)
                .header("content-type", "text/turtle")
                .header("content-location", "https://www.w3.org/ns/prov.ttl")
                .body(Body::from(
                    "@prefix : <#> . :generated <http://www.w3.org/2002/07/owl#inverseOf> :wasGeneratedBy .",
                ))?,
        )
        .await?;
    assert_eq!(put_response.status(), StatusCode::NO_CONTENT);

    let get_response = app
        .oneshot(
            Request::builder()
                .uri("/dataset/query?query=PREFIX%20owl%3A%20%3Chttp%3A%2F%2Fwww.w3.org%2F2002%2F07%2Fowl%23%3E%20ASK%20WHERE%20%7B%20%3Chttps%3A%2F%2Fwww.w3.org%2Fns%2Fprov.ttl%23generated%3E%20owl%3AinverseOf%20%3Chttps%3A%2F%2Fwww.w3.org%2Fns%2Fprov.ttl%23wasGeneratedBy%3E%20%7D")
                .method(Method::GET)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(get_response.status(), StatusCode::OK);
    assert!(body_text(get_response).await?.contains("true"));

    Ok(())
}

/// Spec (docs/ops/http-api.md, the Graph Store): `Content-Location` gives the base IRI of a
/// payload, an absolute one. Another is the client's error, told at the request that sends it,
/// on every route that reads one and in every format, also a header that isn't text; an
/// absolute one is taken, and an empty header is none.
#[tokio::test]
async fn a_content_location_that_is_no_absolute_iri_is_refused_on_every_route()
-> Result<(), Box<dyn std::error::Error>> {
    async fn send(
        app: &axum::Router,
        (method, uri): (Method, &str),
        (media, body): (&str, &str),
        base: Option<&[u8]>,
    ) -> Result<axum::response::Response, Box<dyn std::error::Error>> {
        let mut request = Request::builder()
            .uri(uri)
            .method(method)
            .header("content-type", media);
        if let Some(base) = base {
            request = request.header("content-location", base);
        }
        let request = request.body(Body::from(body.to_owned()))?;
        Ok(app.clone().oneshot(request).await?)
    }
    let app = test_app()?;
    let none = ("text/plain", "");
    let begun = send(
        &app,
        (Method::POST, "/repositories/nrese/transactions"),
        none,
        None,
    )
    .await?;
    let transaction = begun.headers()["location"].to_str()?.to_owned();
    let transaction = &transaction[transaction.find("/repositories").expect("a path")..];
    let sessions = (Method::POST, "/api/v1/repositories/nrese/sessions");
    let begun = send(&app, sessions, none, None).await?;
    let begun: serde_json::Value = serde_json::from_str(&body_text(begun).await?)?;
    let session = begun["path"].as_str().expect("a session's path");
    let routes = [
        (Method::PUT, "/dataset/data?default".to_owned()),
        (Method::POST, "/dataset/data?default".to_owned()),
        (Method::POST, "/dataset/tell".to_owned()),
        (Method::POST, "/dataset/shacl".to_owned()),
        (Method::POST, "/repositories/nrese/statements".to_owned()),
        (Method::PUT, "/repositories/nrese/statements".to_owned()),
        (Method::PUT, format!("{transaction}?action=ADD")),
        (Method::PUT, format!("{transaction}?action=DELETE")),
        (Method::POST, format!("{session}/data")),
        (Method::DELETE, format!("{session}/data")),
    ];
    let payloads = [
        ("text/turtle", "<#a> <http://example.com/p> <#b> ."),
        (
            "application/n-triples",
            "<http://example.com/a> <http://example.com/p> <http://example.com/b> .\n",
        ),
    ];
    let mut wrong = Vec::new();
    for (method, uri) in &routes {
        for payload in payloads {
            let refused: [&[u8]; 4] = [
                b"data/file.ttl",
                b"/data/file.ttl",
                b"http://[bad",
                b"http://example.com/\xff",
            ];
            for base in refused {
                let response = send(&app, (method.clone(), uri), payload, Some(base)).await?;
                let status = response.status();
                let text = body_text(response).await?;
                if status != StatusCode::BAD_REQUEST || !text.contains("Content-Location") {
                    wrong.push(format!(
                        "{method} {uri} {} {}: {status} {text}",
                        payload.0,
                        base.escape_ascii()
                    ));
                }
            }
            for base in [&b"http://example.com/data/file.ttl"[..], b""] {
                // Without a base only a payload of absolute IRIs is taken.
                if base.is_empty() && payload.0 == "text/turtle" {
                    continue;
                }
                let response = send(&app, (method.clone(), uri), payload, Some(base)).await?;
                if response.status().is_success() {
                    continue;
                }
                let status = response.status();
                let text = body_text(response).await?;
                wrong.push(format!(
                    "{method} {uri} {} taken {}: {status} {text}",
                    payload.0,
                    base.escape_ascii()
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}
