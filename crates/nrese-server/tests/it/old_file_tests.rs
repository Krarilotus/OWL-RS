//! What a user is told of a file an earlier version exported, which may hold
//! `"x"^^rdf:langString`, no literal of RDF's (RDF 1.2 Concepts §3.3): the restore, the import
//! and the load command read the plain string `"x"` and say so; a single write refuses it.

use std::path::Path;
use std::process::Command;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tower::util::ServiceExt;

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

fn load(config: &Path, file: &Path) -> std::io::Result<(bool, String)> {
    let output = Command::new(env!("CARGO_BIN_EXE_nrese-server"))
        .args(["load", "--replace", "--config"])
        .arg(config)
        .arg(file)
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .output()?;
    let errors = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((output.status.success(), errors))
}

/// Spec: the restore's answer counts the statements read, merged and held; of the repaired
/// ones it gives the count, each with its line as the backup has it, and where the originals
/// are. Without any, it gives the counts alone. The same backup as a write is refused.
#[tokio::test]
async fn a_restore_says_what_it_repaired() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let server = Server::start(&config).await?;
    let send = |path: &str, body: String| {
        let path = format!("{REPOSITORY}/{path}");
        let server = &server;
        async move {
            server
                .send_as(reqwest::Method::POST, &path, "application/n-quads", &body)
                .await
        }
    };
    let token = "http://www.w3.org/2001/XMLSchema#token";
    for (datatype, repaired) in [(token, 0), (LANG_STRING, 1)] {
        let text = send("restore", backup(datatype)).await?;
        let answer: serde_json::Value = serde_json::from_str(&text)?;
        let (revision, checksum) = (&answer["revision"], &answer["checksum_sha256"]);
        let repaired = match repaired {
            0 => r#"{"count":0}"#.to_owned(),
            _ => format!(
                r#"{{"count":1,"examples":["line 2: <urn:s> <urn:q> \"x\"^^<{datatype}>"],"note":"The originals are in the file that was sent."}}"#
            ),
        };
        let expected = format!(
            r#"{{"status":"restored","revision":{revision},"read":2,"merged":0,"quad_count":2,"repaired":{repaired},"format":"n-quads","checksum_sha256":{checksum},"checksum_verified":false,"replaced_existing":true}}"#
        );
        assert_eq!(text, expected);
    }
    let rows = server.query("nrese", "SELECT ?o { ?s <urn:q> ?o }").await?;
    assert_eq!(rows, ["?o", "\"x\""]);
    let refused = send("statements", backup(LANG_STRING))
        .await
        .expect_err("a single write")
        .to_string();
    assert!(refused.contains("400"), "{refused}");
    Ok(())
}

/// Spec: the load command succeeds and says on standard error how many statements it repaired,
/// with the literal's datatype; a file without any is loaded without a word of it.
#[test]
fn a_replacing_load_says_what_it_repaired() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let file = dir.path().join("export.nq");
    std::fs::write(&file, backup(LANG_STRING))?;
    let (loaded, errors) = load(&config, &file)?;
    assert!(loaded, "{errors}");
    let warned = |errors: &str| {
        errors
            .lines()
            .filter(|line| line.contains("WARN") && line.contains("language strings"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let lines = warned(&errors);
    assert_eq!(lines.len(), 1, "{errors}");
    assert!(
        lines[0].contains("count=1") && lines[0].contains(LANG_STRING),
        "{}",
        lines[0]
    );
    std::fs::write(&file, "<urn:s> <urn:p> \"a\" .\n")?;
    let (loaded, errors) = load(&config, &file)?;
    assert!(loaded, "{errors}");
    assert_eq!(warned(&errors), [""; 0], "{errors}");
    Ok(())
}

/// Spec: a server whose configured ontology file an earlier version started with starts, holds
/// the plain string and its neighbour, and warns.
#[tokio::test]
async fn a_server_starts_with_the_ontology_file_it_had() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = configure(dir.path(), &dir.path().join("data"))?;
    let ontology = dir.path().join("ontology.rdf");
    std::fs::write(&ontology, rdf_xml(LANG_STRING))?;
    let path = ontology.display().to_string();
    let server = Server::start_with(&config, &[("NRESE_ONTOLOGY_PATH", &path)]).await?;
    for (property, value) in [("p", "\"a\""), ("q", "\"x\"")] {
        let query = format!("SELECT ?o {{ <urn:s> <urn:e:{property}> ?o }}");
        assert_eq!(server.query("nrese", &query).await?, ["?o", value]);
    }
    let output = server.output();
    let warned = |line: &&str| line.contains("WARN") && line.contains(LANG_STRING);
    assert_eq!(output.lines().filter(warned).count(), 1, "{output}");
    Ok(())
}

/// Spec: every route of an ordinary write refuses the document with 400, and says how a file an
/// earlier version exported is read instead; another syntax error's answer doesn't. Nor does the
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
    let reason = report["examples"][0]["reason"].as_str().ok_or("a record")?;
    assert!(reason.contains("without a language tag"), "{reason}");
    assert!(!reason.contains("/import"), "{reason}");
    Ok(())
}
