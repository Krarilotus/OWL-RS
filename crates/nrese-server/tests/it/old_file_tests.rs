//! What a user is told of a file an earlier version exported, which may hold
//! `"x"^^rdf:langString`, no literal of RDF's (RDF 1.2 Concepts §3.3): the restore, the import
//! and the load command read the plain string `"x"` and say so; a single write refuses it.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::json;
use tower::util::ServiceExt;

use super::support::body_is_as_described;
use super::upgrade_tests::{Server, configure};

const LANG_STRING: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#langString";
const REPOSITORY: &str = "/api/v1/repositories/nrese";

/// Two statements in N-Quads, the second's literal of `datatype`.
fn backup(datatype: &str) -> String {
    format!("<urn:s> <urn:p> \"a\" .\n<urn:s> <urn:q> \"x\"^^<{datatype}> .\n")
}

/// The same in RDF/XML.
fn rdf_xml(datatype: &str) -> String {
    format!(
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"urn:e:\">\
         <rdf:Description rdf:about=\"urn:s\"><e:p>a</e:p>\
         <e:q rdf:datatype=\"{datatype}\">x</e:q></rdf:Description></rdf:RDF>"
    )
}

/// A replacing load, logging from the level `log` on: whether it succeeded, and what it wrote
/// to standard error.
fn load(config: &Path, file: &Path, log: &str) -> std::io::Result<(bool, String)> {
    let output = Command::new(env!("CARGO_BIN_EXE_nrese-server"))
        .args(["load", "--replace", "--config"])
        .arg(config)
        .arg(file)
        .env("RUST_LOG", log)
        .env("NO_COLOR", "1")
        .output()?;
    let errors = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((output.status.success(), errors))
}

/// Spec: the restore's answer counts the statements read, merged and held; of the repaired
/// ones it gives the count, each as the backup has it with the byte it ends at, and where the
/// originals are. Without any, it gives the counts alone. The log gets the count alone.
#[tokio::test]
async fn a_restore_says_what_it_repaired() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let server = Server::start(&config).await?;
    let restore = format!("{REPOSITORY}/restore");
    let (post, media) = (reqwest::Method::POST, "application/n-quads");
    let token = "http://www.w3.org/2001/XMLSchema#token";
    let end = backup(LANG_STRING).len() - 1;
    let example = format!("the backup, byte {end}: <urn:s> <urn:q> \"x\"^^<{LANG_STRING}>");
    let one = json!({"count": 1, "examples": [example],
        "note": "The originals are in the file that was sent."});
    for (datatype, repaired) in [(token, json!({"count": 0})), (LANG_STRING, one)] {
        let body = backup(datatype);
        let text = server.send_as(post.clone(), &restore, media, &body).await?;
        let answer: serde_json::Value = serde_json::from_str(&text)?;
        let counts = ["read", "merged", "quad_count"].map(|name| answer[name].as_u64());
        assert_eq!(counts, [Some(2), Some(0), Some(2)], "{text}");
        assert_eq!(answer["repaired"], repaired, "{text}");
        let path = "/api/v1/repositories/{id}/restore";
        assert!(body_is_as_described("post", path, &answer), "{text}");
    }
    let warned = |line: &str| line.contains("WARN") && line.contains("count=1");
    let output = server.output_with(Duration::from_secs(10), warned).await?;
    let count = output.lines().filter(|line| warned(line)).count();
    assert_eq!(count, 1, "{output}");
    assert!(!output.contains("urn:s"), "{output}");
    let rows = server.query("nrese", "SELECT ?o { ?s <urn:q> ?o }").await?;
    assert_eq!(rows, ["?o", "\"x\""]);
    Ok(())
}

/// Spec: the load command succeeds and prints to standard error how many statements it repaired
/// and the first of them, whatever the log's level; the log's own line has the count and the
/// file, and nothing of the data. A file without any is loaded without a word of it.
#[test]
fn a_replacing_load_says_what_it_repaired() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let file = dir.path().join("export.nq");
    std::fs::write(&file, backup(LANG_STRING))?;
    let example = format!("<urn:s> <urn:q> \"x\"^^<{LANG_STRING}>");
    for (log, logged) in [("warn", 1), ("error", 0)] {
        let (loaded, errors) = load(&config, &file, log)?;
        assert!(loaded, "{errors}");
        let lines = |text: &str| -> Vec<&str> {
            errors.lines().filter(|line| line.contains(text)).collect()
        };
        assert_eq!(lines("warning: 1 statements").len(), 1, "{errors}");
        assert!(
            matches!(lines("urn:s")[..], [line] if line.ends_with(&example)),
            "{errors}"
        );
        let warned = lines("WARN");
        assert_eq!(warned.len(), logged, "{errors}");
        let says = |line: &&str| line.contains("count=1") && line.contains("export.nq");
        assert!(warned.iter().all(says), "{errors}");
    }
    std::fs::write(&file, "<urn:s> <urn:p> \"a\" .\n")?;
    let (loaded, errors) = load(&config, &file, "warn")?;
    assert!(loaded, "{errors}");
    assert!(!errors.contains("language string"), "{errors}");
    Ok(())
}

/// Spec: a server whose configured ontology file an earlier version started with starts, holds
/// the plain string and its neighbour, infers from it, and warns with the count and the file.
#[tokio::test]
async fn a_server_starts_with_the_ontology_file_it_had() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let ontology = dir.path().join("ontology.rdf");
    let schema = "<rdf:Description rdf:about=\"urn:e:q\"><s:subPropertyOf \
         xmlns:s=\"http://www.w3.org/2000/01/rdf-schema#\" rdf:resource=\"urn:e:r\"/></rdf:Description></rdf:RDF>";
    let document = rdf_xml(LANG_STRING).replace("</rdf:RDF>", schema);
    std::fs::write(&ontology, document)?;
    let path = ontology.display().to_string();
    let server = Server::start_with(&config, &[("NRESE_ONTOLOGY_PATH", &path)]).await?;
    for (property, value) in [("p", "\"a\""), ("q", "\"x\""), ("r", "\"x\"")] {
        let query = format!("SELECT ?o {{ <urn:s> <urn:e:{property}> ?o }}");
        assert_eq!(server.query("nrese", &query).await?, ["?o", value]);
    }
    let output = server.output();
    let warned = |line: &&str| line.contains("count=1") && line.contains("ontology.rdf");
    assert_eq!(output.lines().filter(warned).count(), 1, "{output}");
    assert!(!output.contains("urn:s"), "{output}");
    Ok(())
}

/// Spec: every route of an ordinary write refuses the document with 400, and says how a file an
/// earlier version exported is read instead, format by format. Another syntax error's answer
/// doesn't, one that quotes the refusal's words from the document included. Nor does the
/// quarantine record of a load that kept such a statement: it was such a load.
#[tokio::test]
async fn a_refused_write_names_the_way_to_load_an_older_file()
-> Result<(), Box<dyn std::error::Error>> {
    let app = super::support::test_app()?;
    let send = |method: &str, uri: &str, media: &str, body: String| {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, media)
            .body(Body::from(body));
        let app = app.clone();
        async move {
            let response = app
                .oneshot(request.expect("a request"))
                .await
                .expect("an answer");
            let location = response.headers().get(header::LOCATION).cloned();
            let location = location.map(|at| at.to_str().expect("a path").to_owned());
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("a body");
            let text = String::from_utf8(body.to_vec()).expect("UTF-8");
            (status, text, location)
        }
    };
    let xml = "application/rdf+xml";
    let malformed = || "<rdf:RDF".to_owned();
    for (method, uri) in [
        ("POST", "/repositories/nrese/statements"),
        ("PUT", "/repositories/nrese/statements"),
        ("PUT", "/dataset/data?default"),
        ("POST", "/dataset/data?default"),
        ("POST", "/dataset/tell"),
    ] {
        for (document, names) in [(rdf_xml(LANG_STRING), true), (malformed(), false)] {
            let (status, text, _) = send(method, uri, xml, document).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {text}");
            assert_eq!(text.contains("/import"), names, "{method} {uri}: {text}");
        }
    }
    let quoted =
        r#"{"@context":{"@direction":"without a language tag"},"@id":"urn:s","urn:p":"x"}"#;
    let json = format!(r#"{{"@id":"urn:s","urn:p":{{"@value":"x","@type":"{LANG_STRING}"}}}}"#);
    for (media, document, names) in [
        ("application/ld+json", quoted.to_owned(), false),
        ("application/ld+json", json, true),
        ("application/n-quads", backup(LANG_STRING), true),
        ("text/turtle", backup(LANG_STRING), true),
    ] {
        let (status, text, _) =
            send("POST", "/repositories/nrese/statements", media, document).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{media}: {text}");
        for way in ["/import", "load --replace", "/restore"] {
            assert_eq!(text.contains(way), names, "{media}: {text}");
        }
    }
    let (status, text, location) = send(
        "POST",
        "/repositories/nrese/transactions",
        xml,
        String::new(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let transaction = location.ok_or("a transaction")?;
    let transaction = &transaction[transaction.find("/repositories").ok_or("its path")?..];
    let add = format!("{transaction}?action=ADD");
    let (status, text, _) = send("PUT", &add, xml, rdf_xml(LANG_STRING)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let commit = format!("{transaction}?action=COMMIT");
    let (status, text, _) = send("PUT", &commit, xml, String::new()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("/import"), "{text}");

    let import = format!("{REPOSITORY}/import");
    let lines = backup(LANG_STRING);
    let (status, text, _) = send("POST", &import, "application/n-quads", lines).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let report: serde_json::Value = serde_json::from_str(&text)?;
    let path = "/api/v1/repositories/{id}/import";
    assert!(body_is_as_described("post", path, &report), "{text}");
    let reason = report["examples"][0]["reason"].as_str().ok_or("a record")?;
    assert!(reason.contains("without a language tag"), "{reason}");
    assert!(!reason.contains("/import"), "{reason}");
    Ok(())
}
