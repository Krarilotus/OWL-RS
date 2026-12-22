//! RDF4J's lists (`GET /repositories`, `GET …/namespaces`) as SPARQL results XML, and the
//! titles, prefixes and namespaces set for them. Spec: XML 1.0 §2.2 (`Char`: what a document
//! may hold) and §2.11 (a raw CR reads as LF), and `docs/ops/http-api.md`, RDF4J protocol.

use axum::Router;
use axum::http::{Method, StatusCode};
use nrese_rdf::Term;
use nrese_reasoner::ReasonerConfig;
use nrese_server::policy::PolicyConfig;
use nrese_sparql_results::{QueryResultsFormat, QueryResultsParser, SliceQueryResultsParserOutput};
use nrese_store::StoreConfig;
use serde_json::json;

use crate::rdf4j_protocol_tests::{REPO, send};
use crate::rest_repositories_tests::{config, config_part, multipart, multipart_type};
use crate::support::{store_dir, test_app, test_app_with_store_config};

const JSON: Option<&str> = Some("application/json");

/// A list's rows as `format`, each the text of its `columns`. XML must be well-formed: of
/// XML's characters only, and read by the results parser.
async fn list(
    app: &Router,
    uri: &str,
    format: QueryResultsFormat,
    columns: [&str; 2],
) -> Vec<[String; 2]> {
    let accept = Some(format.media_type());
    let (status, document) = send(app, Method::GET, uri, None, accept, "").await;
    assert_eq!(status, StatusCode::OK, "{document}");
    if format == QueryResultsFormat::Xml {
        let foreign = document.chars().find(|c| {
            !matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
        });
        assert_eq!(foreign, None, "{uri} isn't XML 1.0: {document:?}");
    }
    let parser = QueryResultsParser::from_format(format);
    let SliceQueryResultsParserOutput::Solutions(rows) =
        parser.for_slice(document.as_bytes()).unwrap()
    else {
        panic!("{uri} is no list: {document}");
    };
    rows.map(|row| {
        let row = row.unwrap();
        columns.map(|column| match row.get(column) {
            Some(Term::Literal(literal)) => literal.value().to_owned(),
            other => panic!("{uri}: {column} is {other:?}"),
        })
    })
    .collect()
}

fn pairs(rows: &[(&str, &str)]) -> Vec<[String; 2]> {
    rows.iter()
        .map(|&(first, second)| [first.to_owned(), second.to_owned()])
        .collect()
}

/// A store that already holds a title, a prefix or a namespace with a character XML 1.0
/// can't carry still lists every entry: that character is U+FFFD in the XML form, and the
/// JSON form gives the value as it is stored. Such a repository's other settings can still
/// be changed, but the title isn't taken again.
#[tokio::test]
async fn stored_values_xml_cannot_carry_leave_the_lists_readable() {
    let dir = store_dir().unwrap();
    let app = || {
        test_app_with_store_config(
            StoreConfig::on_disk(dir.path()),
            PolicyConfig::default(),
            ReasonerConfig::default(),
        )
        .unwrap()
    };
    let repository = "/api/v1/repositories/kept";
    {
        let app = app();
        let (status, text) = send(
            &app,
            Method::PUT,
            repository,
            JSON,
            None,
            r#"{"title": "Kept"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }
    // As an earlier version kept them: written into the files, as no route sets them.
    std::fs::write(
        dir.path().join("repositories/kept/repository.json"),
        json!({"title": "a\u{1}b\u{FFFE}"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("namespaces.json"),
        json!({"ex": "http://e/", "p\u{1}": "http://p/", "q": "http://q/\u{1}x\u{FFFF}"})
            .to_string(),
    )
    .unwrap();

    let app = app();
    let titles = ["id", "title"];
    let bindings = ["prefix", "namespace"];
    let namespaces = format!("{REPO}/namespaces");
    let (xml, json) = (QueryResultsFormat::Xml, QueryResultsFormat::Json);
    assert_eq!(
        list(&app, "/repositories", xml, titles).await,
        pairs(&[("nrese", "NRESE"), ("kept", "a\u{FFFD}b\u{FFFD}")])
    );
    assert_eq!(
        list(&app, &namespaces, xml, bindings).await,
        pairs(&[
            ("ex", "http://e/"),
            ("p\u{FFFD}", "http://p/"),
            ("q", "http://q/\u{FFFD}x\u{FFFD}"),
        ])
    );
    assert_eq!(
        list(&app, "/repositories", json, titles).await,
        pairs(&[("nrese", "NRESE"), ("kept", "a\u{1}b\u{FFFE}")])
    );
    assert_eq!(
        list(&app, &namespaces, json, bindings).await,
        pairs(&[
            ("ex", "http://e/"),
            ("p\u{1}", "http://p/"),
            ("q", "http://q/\u{1}x\u{FFFF}"),
        ])
    );
    // Sent again it is set again, and refused, with the change beside it; left out it stays;
    // it can be removed and replaced.
    let settings = |text: &str| -> serde_json::Value {
        let view: serde_json::Value = serde_json::from_str(text).unwrap();
        view["settings"].clone()
    };
    let stored = "a\u{1}b\u{FFFE}";
    let again = json!({"title": stored, "query_timeout_ms": 5000}).to_string();
    let answer = send(&app, Method::PATCH, repository, JSON, None, &again).await;
    assert_eq!(unlike_refusal(answer, "title", '\u{1}'), None);
    let (_, text) = send(&app, Method::GET, repository, None, None, "").await;
    assert_eq!(settings(&text), json!({ "title": stored }), "unchanged");
    for (patch, after) in [
        (
            json!({"query_timeout_ms": 6000}),
            json!({"title": stored, "query_timeout_ms": 6000}),
        ),
        (json!({"title": null}), json!({"query_timeout_ms": 6000})),
        (
            json!({"title": "Mended"}),
            json!({"title": "Mended", "query_timeout_ms": 6000}),
        ),
    ] {
        let body = patch.to_string();
        let (status, text) = send(&app, Method::PATCH, repository, JSON, None, &body).await;
        assert_eq!(status, StatusCode::OK, "{patch}: {text}");
        assert_eq!(settings(&text), after, "{patch}");
    }
}

/// The JSON the engine API answers `GET uri` with: settings and namespaces as they are kept.
async fn kept(app: &Router, uri: &str) -> serde_json::Value {
    let (status, text) = send(app, Method::GET, uri, None, None, "").await;
    assert_eq!(status, StatusCode::OK, "{uri}: {text}");
    serde_json::from_str(&text).unwrap()
}

/// What is wrong with an answer that must refuse `field` for `character`: 400, both named.
fn unlike_refusal(
    (status, text): (StatusCode, String),
    field: &str,
    character: char,
) -> Option<String> {
    let problem: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let detail = problem["detail"].as_str().unwrap_or_default();
    let code = format!("U+{:04X}", u32::from(character));
    let named = detail.contains(&format!("the {field} ")) && detail.contains(&code);
    (status != StatusCode::BAD_REQUEST || !named)
        .then(|| format!("{code} in the {field}: {status} {text}"))
}

/// A title, prefix or namespace with a character XML 1.0 can't carry is refused where it is
/// set, on every route that sets one: 400, naming the field and the character, nothing kept.
/// Each case has an id or a prefix of its own, so that none is refused for another's.
#[tokio::test]
async fn values_xml_cannot_carry_are_refused_when_set() {
    let app = test_app().unwrap();
    let v1 = "/api/v1/repositories";
    let (turtle, plain) = (Some("text/turtle"), Some("text/plain"));
    let form = multipart_type();
    let (rdf4j, engine) = (
        format!("{REPO}/namespaces"),
        format!("{v1}/nrese/namespaces"),
    );
    let mut wrong = Vec::new();
    for character in ['\u{1}', '\u{B}', '\u{1F}', '\u{FFFE}', '\u{FFFF}'] {
        let code = format!("{:04X}", u32::from(character));
        let title = json!({"title": format!("a{character}b")}).to_string();
        let configured = |id: &str| {
            let ruleset = "graphdb:ruleset \"empty\" ;";
            config(id, ruleset, &format!("a\\u{code}b"))
        };
        let (by_rdf4j, by_rest) = (format!("rdf4j-{code}"), format!("rest-{code}"));
        let label = configured(&by_rdf4j);
        let parts = multipart(b"", &[config_part(&configured(&by_rest))]);
        let parts = String::from_utf8(parts).unwrap();
        let iri = format!("http://e/{character}x");
        // The character, percent-encoded.
        let encoded = serde_urlencoded::to_string([("", character.to_string())])
            .unwrap()
            .replace('=', "");
        let (put, patch, post) = (Method::PUT, Method::PATCH, Method::POST);
        let cases = [
            (&put, format!("{v1}/v1-{code}"), JSON, &*title, "title"),
            (&patch, format!("{v1}/nrese"), JSON, &title, "title"),
            (
                &put,
                format!("/repositories/{by_rdf4j}"),
                turtle,
                &label,
                "title",
            ),
            (
                &post,
                "/rest/repositories".into(),
                Some(&*form),
                &parts,
                "title",
            ),
            (&put, format!("{rdf4j}/r{code}"), plain, &iri, "namespace"),
            (&put, format!("{engine}/e{code}"), plain, &iri, "namespace"),
            (
                &put,
                format!("{rdf4j}/r{encoded}"),
                plain,
                "http://e/",
                "prefix",
            ),
            (
                &put,
                format!("{engine}/e{encoded}"),
                plain,
                "http://e/",
                "prefix",
            ),
        ];
        for (method, uri, content_type, body, field) in cases {
            let answer = send(&app, method.clone(), &uri, content_type, None, body).await;
            if let Some(why) = unlike_refusal(answer, field, character) {
                wrong.push(format!("{method} {uri}: {why}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let repositories = kept(&app, v1).await;
    assert_eq!(repositories.as_array().unwrap().len(), 1, "{repositories}");
    let own = kept(&app, &format!("{v1}/nrese")).await;
    assert!(own["settings"].is_null(), "{own}");
    let bound = kept(&app, &engine).await;
    let prefixes: Vec<_> = bound.as_object().unwrap().keys().collect();
    assert_eq!(prefixes, ["owl", "rdf", "rdfs", "xsd"]);
}

/// The controls XML 1.0 can carry (tab, LF, CR) are taken in a title and read back as
/// themselves: a CR as CR, not as the LF a raw one reads as.
#[tokio::test]
async fn a_title_with_line_ends_reads_back_from_the_xml_list_as_set() {
    let app = test_app().unwrap();
    let title = "one\rtwo\tthree\nfour";
    let settings = json!({"title": title}).to_string();
    let uri = "/api/v1/repositories/lines";
    let (status, text) = send(&app, Method::PUT, uri, JSON, None, &settings).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert_eq!(
        list(
            &app,
            "/repositories",
            QueryResultsFormat::Xml,
            ["id", "title"]
        )
        .await,
        pairs(&[("nrese", "NRESE"), ("lines", title)])
    );
}

/// Such a character is refused at a namespace's edge too, where trimming white space would
/// take it (U+000B and U+000C), and alone; the binding there was stays.
#[tokio::test]
async fn a_character_at_a_namespaces_edge_is_refused_and_the_binding_stays() {
    let app = test_app().unwrap();
    let engine = "/api/v1/repositories/nrese/namespaces";
    let plain = Some("text/plain");
    let mut wrong = Vec::new();
    for route in [&*format!("{REPO}/namespaces"), engine] {
        let uri = format!("{route}/ex");
        for character in ['\u{B}', '\u{C}'] {
            for iri in [
                format!("http://new/{character}"),
                format!("{character}http://new/"),
                character.to_string(),
            ] {
                let (status, text) =
                    send(&app, Method::PUT, &uri, plain, None, " http://old/\n").await;
                assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
                let answer = send(&app, Method::PUT, &uri, plain, None, &iri).await;
                if let Some(why) = unlike_refusal(answer, "namespace", character) {
                    wrong.push(format!("{uri}, {iri:?}: {why}"));
                }
                let bound = kept(&app, engine).await;
                if bound["ex"] != "http://old/" {
                    wrong.push(format!("{uri}, {iri:?}: now bound to {}", bound["ex"]));
                }
            }
        }
        let (status, text) = send(&app, Method::PUT, &uri, plain, None, " \n").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "an empty one: {text}");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The default repository is listed with the title its settings hold, one stored before such
/// titles were refused too, and with `NRESE` when they hold none.
#[tokio::test]
async fn the_default_repository_is_listed_with_its_own_title() {
    let dir = store_dir().unwrap();
    let title = json!({"title": "d\u{1}e"}).to_string();
    std::fs::write(dir.path().join("repository.json"), title).unwrap();
    let app = test_app_with_store_config(
        StoreConfig::on_disk(dir.path()),
        PolicyConfig::default(),
        ReasonerConfig::default(),
    )
    .unwrap();
    let mut listed = Vec::new();
    for settings in [
        None,
        Some(r#"{"title": "Mended"}"#),
        Some(r#"{"title": null}"#),
    ] {
        if let Some(settings) = settings {
            let uri = "/api/v1/repositories/nrese";
            let (status, text) = send(&app, Method::PATCH, uri, JSON, None, settings).await;
            assert_eq!(status, StatusCode::OK, "{text}");
        }
        for format in [QueryResultsFormat::Xml, QueryResultsFormat::Json] {
            let rows = list(&app, "/repositories", format, ["id", "title"]).await;
            assert_eq!(rows.len(), 1, "{rows:?}");
            listed.push(rows[0][1].clone());
        }
        let rest = kept(&app, "/rest/repositories/nrese").await;
        listed.push(rest["title"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        listed,
        [
            "d\u{FFFD}e",
            "d\u{1}e",
            "d\u{1}e", // as stored: XML, JSON, GraphDB's list
            "Mended",
            "Mended",
            "Mended", //
            "NRESE",
            "NRESE",
            "NRESE",
        ]
    );
}
