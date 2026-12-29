//! What the one-shot commands do to an older store that holds `"x"^^rdf:langString`, a literal RDF
//! doesn't have. `print-query` and `backup` leave it as it is, in its format, and say on standard
//! error how many such literals there are, and that opening the store for writing converts them.
//! `query`, which may have to derive inferences, upgrades it as the server does.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nrese_engine::{Engine, EngineConfig, QuadPattern, ReadModel};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, NamedNodeRef, Quad};

pub(super) fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{name}"))
}

/// `value` of a language datatype without its tag, as an earlier version stored it.
#[allow(clippy::disallowed_methods)]
pub(super) fn untagged(value: &str, datatype: NamedNodeRef<'_>) -> Literal {
    Literal::new_typed_literal(value, Datatype::stored(datatype.into_owned()))
}

/// Asserts `quad` by its terms' ids, unchecked: how a store comes to hold what no way of writing
/// takes any more.
pub(super) fn assert_by_id(tx: &mut nrese_engine::Transaction<'_>, quad: &Quad) -> bool {
    let encoded = nrese_engine::EncodedQuad {
        subject: tx.intern(quad.subject.as_ref().into()),
        predicate: tx.intern(quad.predicate.as_ref().into()),
        object: tx.intern(quad.object.as_ref()),
        graph: match &quad.graph_name {
            GraphName::NamedNode(graph) => tx.intern(graph.as_ref().into()),
            _ => nrese_engine::TermId::DEFAULT_GRAPH,
        },
    };
    tx.insert_encoded(encoded)
}

/// The store's revision and its statements, sorted.
fn held(data: &Path) -> Result<(u64, Vec<String>), Box<dyn std::error::Error>> {
    let engine = Engine::open(data, EngineConfig::default())?;
    let snapshot = engine.snapshot();
    let mut quads: Vec<String> = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).expect("a statement").to_string())
        .collect();
    quads.sort_unstable();
    Ok((snapshot.revision(), quads))
}

/// The first bytes of the newest log file in `data`: the store's format.
pub(super) fn log_format(data: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let mut files = Vec::new();
    for file in std::fs::read_dir(data.join("wal"))? {
        files.push(file?.path());
    }
    let bytes = std::fs::read(files.iter().max().ok_or("no log")?)?;
    Ok(String::from_utf8_lossy(&bytes[..8]).into_owned())
}

/// Spec: over three statements with two such literals and one with a tagged string, `print-query`
/// and `backup` succeed, say "2 literals", and leave the store at its revision with its statements,
/// in the old format. `query` then answers the plain string, and leaves the store in the new one
/// with one commit more.
#[test]
fn a_reading_command_leaves_an_older_store_and_a_query_upgrades_it()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    {
        let engine = Engine::open(&data, EngineConfig::default())?;
        let mut tx = engine.transaction();
        for (subject, object) in [
            ("s1", untagged("x", rdf::LANG_STRING)),
            ("s2", untagged("x", rdf::LANG_STRING)),
            ("s3", untagged("y", rdf::DIR_LANG_STRING)),
            ("s4", Literal::new_language_tagged_literal("x", "en")?),
        ] {
            let quad = Quad::new(iri(subject), iri("p"), object, GraphName::DefaultGraph);
            assert!(assert_by_id(&mut tx, &quad));
        }
        tx.commit()?;
    }
    let before = held(&data)?;
    let image = dir.path().join("image");
    let image = image.to_str().ok_or("a UTF-8 path")?;
    let select = "SELECT ?o WHERE { <urn:s1> <urn:p> ?o }";
    for arguments in [
        &["print-query", select][..],
        &["backup", image],
        &["query", "--format", "tsv", select],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nrese-server"))
            .current_dir(dir.path())
            .env_remove("RUST_LOG")
            .env("NO_COLOR", "1")
            .env("NRESE_STORE_MODE", "on-disk")
            .env("NRESE_DATA_DIR", &data)
            .env("NRESE_REASONING_MODE", "disabled")
            .args(arguments)
            .output()?;
        let (stdout, stderr) = (
            String::from_utf8(output.stdout)?,
            String::from_utf8(output.stderr)?,
        );
        assert!(output.status.success(), "{arguments:?}: {stderr}");
        if arguments[0] == "query" {
            assert_eq!(stdout, "?o\n\"x\"\n");
            assert_eq!(log_format(&data)?, "NRESEWL7");
            assert_eq!(held(&data)?.0, before.0 + 1);
            continue;
        }
        assert_eq!(held(&data)?, before, "{arguments:?}");
        assert_eq!(log_format(&data)?, "NRESEWL6", "{arguments:?}");
        assert!(
            stderr.contains("2 literals of a form RDF doesn't have"),
            "{arguments:?}: {stderr}"
        );
    }
    Ok(())
}

/// Spec: a server whose own store can't open, here because its directory holds a repository's
/// settings, doesn't start, and has not upgraded the repository it was to serve.
#[test]
fn a_server_that_cannot_open_its_own_store_leaves_the_repository_as_it_was()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    drop(Engine::open(&data, EngineConfig::default())?);
    std::fs::create_dir(data.join("system"))?;
    std::fs::write(data.join("system/repository.json"), "{}")?;
    assert_eq!(log_format(&data)?, "NRESEWL6");
    let mut server = Command::new(env!("CARGO_BIN_EXE_nrese-server"))
        .current_dir(dir.path())
        .env("NRESE_STORE_MODE", "on-disk")
        .env("NRESE_DATA_DIR", &data)
        .env("NRESE_REASONING_MODE", "disabled")
        .env("NRESE_BIND_ADDR", "127.0.0.1:0")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let until = Instant::now() + Duration::from_secs(60);
    let ended = loop {
        match server.try_wait()? {
            Some(status) => break Some(status),
            None if Instant::now() > until => break None,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    if ended.is_none() {
        server.kill()?;
        server.wait()?;
    }
    assert!(ended.is_some_and(|status| !status.success()), "{ended:?}");
    assert_eq!(log_format(&data)?, "NRESEWL6");
    Ok(())
}

/// Spec: the store an earlier `main` wrote, a checkpoint of format 11 and a log, is upgraded with an
/// old literal in its log: the first open for writing makes that one a plain string, keeps every
/// other statement, and leaves the store in the new format.
#[test]
fn a_store_main_wrote_is_converted_and_raised() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/main-store/data");
    crate::upgrade_tests::copy_dir(&fixture, &data)?;
    let checkpoint = std::fs::read(data.join(format!("checkpoint-{:020}.nck", 2)))?;
    assert!(checkpoint.starts_with(b"NRESECKB"), "format 11");
    let old = Quad::new(
        iri("s"),
        iri("p"),
        untagged("an old value", rdf::LANG_STRING),
        GraphName::DefaultGraph,
    );
    {
        let engine = Engine::open(&data, EngineConfig::default())?;
        let mut tx = engine.transaction();
        assert!(assert_by_id(&mut tx, &old));
        tx.commit()?;
    }
    let (_, before) = held(&data)?;
    assert!(before.len() > 1 && before.contains(&old.to_string()));
    let output = Command::new(env!("CARGO_BIN_EXE_nrese-server"))
        .current_dir(dir.path())
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .env("NRESE_STORE_MODE", "on-disk")
        .env("NRESE_DATA_DIR", &data)
        .env("NRESE_REASONING_MODE", "disabled")
        .args(["query", "--format", "tsv"])
        .arg("SELECT ?o WHERE { <urn:s> <urn:p> ?o }")
        .output()?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8(output.stdout)?, "?o\n\"an old value\"\n");
    let datatype = format!("^^{}", rdf::LANG_STRING);
    let mut expected: Vec<String> = before
        .iter()
        .map(|statement| statement.replace(&datatype, ""))
        .collect();
    expected.sort_unstable();
    assert_eq!(held(&data)?.1, expected);
    assert_eq!(log_format(&data)?, "NRESEWL7");
    Ok(())
}

/// Spec (`docs/ops/server-setup.md`, upgrading): the first start over a store an earlier `main` wrote, with an
/// old literal in its log, makes one commit that converts it and one rebuild of the inferences.
/// The next start makes neither: the store is at the same revision, and what it records of its
/// inferences isn't written again.
#[tokio::test(flavor = "multi_thread")]
async fn an_upgrade_rebuilds_the_inferences_once_and_the_next_start_does_not()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::upgrade_tests::{Server, configure, copy_dir};
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/main-store/data"),
        &data,
    )?;
    {
        let engine = Engine::open(&data, EngineConfig::default())?;
        let mut tx = engine.transaction();
        let old = untagged("an old value", rdf::LANG_STRING);
        let quad = Quad::new(iri("s"), iri("p"), old, GraphName::DefaultGraph);
        assert!(assert_by_id(&mut tx, &quad));
        tx.commit()?;
    }
    let (before, _) = held(&data)?;
    let config = configure(dir.path(), &data)?;
    let marker = || -> std::io::Result<_> {
        let file = data.join("reasoning.state");
        Ok((std::fs::read(&file)?, std::fs::metadata(&file)?.modified()?))
    };
    let mut seen = Vec::new();
    for _ in 0..2 {
        let server = Server::start(&config).await?;
        let info: serde_json::Value = serde_json::from_str(&server.get("/dataset/info").await?)?;
        seen.push((info["revision"].as_u64(), marker()?));
    }
    assert_eq!(seen[0].0, Some(before + 2), "a conversion and a rebuild");
    assert_eq!(seen[1], seen[0], "the next start");
    assert_eq!(log_format(&data)?, "NRESEWL7");
    let (_, statements) = held(&data)?;
    assert!(statements.contains(&"<urn:s> <urn:p> \"an old value\"".to_owned()));
    Ok(())
}
