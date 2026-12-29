//! A store opens only in the role its first open gave it, the server's opens included. The
//! server is this build's binary ([`super::upgrade_tests::Server`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nrese_store::access::AccessControl;
use nrese_store::{Runtime, StoreConfig, StoreRole, StoreService, SystemStore};

use super::upgrade_tests::{Process, Server, configure};

type Outcome = Result<(), Box<dyn std::error::Error>>;

/// Everything under `dir`, by its path: a file with its bytes, a directory with `None`.
fn entries(dir: &Path) -> std::io::Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    let mut found = BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(&next)? {
            let path = entry?.path();
            let held = path.is_file().then(|| std::fs::read(&path)).transpose()?;
            if path.is_dir() {
                open.push(path.clone());
            }
            found.insert(path, held);
        }
    }
    Ok(found)
}

/// Runs a server on `data` that records one change in its access state.
async fn record_a_change(dir: &Path, data: &Path) -> Outcome {
    let server = Server::start(&configure(dir, data)?).await?;
    server
        .send(
            reqwest::Method::PUT,
            "/api/v1/access/settings",
            r#"{"reason": "a test", "users_create_workspaces": false}"#,
        )
        .await?;
    Ok(())
}

/// How many changes the access state of the server on `data` records.
fn changes(data: &Path) -> Result<usize, Box<dyn std::error::Error>> {
    let runtime = Arc::new(Runtime::new(0, 0));
    let system = SystemStore::beside(&StoreConfig::on_disk(data), runtime)?;
    Ok(AccessControl::open(system, "urn:nrese:")?
        .history(10)?
        .len())
}

/// A server that must refuse to start on `data` ends by itself, naming what the directory
/// it refuses holds.
async fn refused_start(dir: &Path, data: &Path, holds: StoreRole) -> Outcome {
    match Server::start(&configure(dir, data)?).await {
        Ok(_) => Err("a store opened in another role".into()),
        Err(error) => {
            let error = error.to_string();
            assert!(error.contains("ended ("), "{error}");
            assert!(error.contains(&format!("holds {holds} and")), "{error}");
            Ok(())
        }
    }
}

/// Spec: a store opens only in the role its first open gave it. The server answers 404 for one
/// in another role, and leaves it as it was.
#[tokio::test]
async fn a_server_serves_a_store_only_in_its_role() -> Outcome {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("data");
    let inner = root.join("repositories");
    record_a_change(dir.path(), &inner).await?;
    let before = entries(&inner.join("system"))?;
    let server = Server::start(&configure(dir.path(), &root)?).await?;
    let path = "/api/v1/repositories/system";
    let query = format!("{path}/query");
    let queried = server
        .status_of(reqwest::Method::POST, &query, "SELECT * WHERE {}")
        .await?;
    assert_eq!(
        queried,
        reqwest::StatusCode::NOT_FOUND,
        "the query's status"
    );
    let deleted = server.status_of(reqwest::Method::DELETE, path, "").await?;
    assert_eq!(
        deleted,
        reqwest::StatusCode::NOT_FOUND,
        "the deletion's status"
    );
    drop(server);
    assert!(
        entries(&inner.join("system"))? == before,
        "the refused open wrote there"
    );
    assert_eq!(changes(&inner)?, 1);
    Ok(())
}

/// Spec: a store opens only in the role its first open gave it. A server that would open one
/// in another doesn't start, and the store keeps what it held.
#[tokio::test]
async fn a_server_starts_on_a_store_only_in_its_role() -> Outcome {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("data");
    let inner = root.join("repositories");
    {
        let server = Server::start(&configure(dir.path(), &root)?).await?;
        let path = "/api/v1/repositories/system";
        server.send(reqwest::Method::PUT, path, "{}").await?;
        let insert = "INSERT DATA { <urn:x:s> <urn:x:p> <urn:x:o> }";
        server.update("system", insert).await?;
    }
    let before = entries(&inner.join("system"))?;
    refused_start(dir.path(), &inner, StoreRole::Repository).await?;
    assert!(
        entries(&inner.join("system"))? == before,
        "the refused open wrote there"
    );
    let store = StoreService::new(StoreConfig::on_disk(inner.join("system")))?;
    assert_eq!(store.stats()?.quad_count, 1);
    Ok(())
}

/// Spec: a store opens only in the role its first open gave it, whichever that was.
#[tokio::test]
async fn a_server_starts_on_a_store_only_in_its_role_whichever_it_is() -> Outcome {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("data");
    record_a_change(dir.path(), &root).await?;
    let before = entries(&root.join("system"))?;
    refused_start(dir.path(), &root.join("system"), StoreRole::System).await?;
    assert!(
        entries(&root.join("system"))? == before,
        "the refused open wrote there"
    );
    assert_eq!(changes(&root)?, 1);
    Ok(())
}

/// What a server started with `config` says, which must end by itself.
fn failed_start(config: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let process = Process::spawn(
        std::process::Command::new(env!("CARGO_BIN_EXE_nrese-server"))
            .arg("--config")
            .arg(config),
    )?;
    let (status, output) = process.finish(std::time::Duration::from_secs(60))?;
    assert!(!status.success(), "it started: {output}");
    Ok(output)
}

/// A store in `dir` as an earlier version left it, with one statement in the default graph.
fn earlier_store(dir: &Path) -> Outcome {
    let engine = nrese_engine::Engine::open(dir, nrese_engine::EngineConfig::default())?;
    let iri = |name: &str| nrese_rdf::NamedNode::new_unchecked(name);
    let graph = nrese_rdf::GraphName::DefaultGraph;
    let mut tx = engine.transaction();
    assert!(
        tx.insert(nrese_rdf::Quad::new(iri("urn:s"), iri("urn:p"), iri("urn:o"), graph).as_ref())
    );
    tx.commit()?;
    Ok(())
}

/// [`entries`] of `data` but for the lock files.
fn unlocked(data: &Path) -> std::io::Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    let mut found = entries(data)?;
    found.retain(|path, _| path.file_name().is_none_or(|name| name != "LOCK"));
    Ok(found)
}

/// Spec (`docs/ops/server-setup.md`): a server judges the directory of its own store before it opens
/// the default repository, which an upgrade would change for good. Where that directory holds
/// something else, says so or can't be read, the server doesn't start and neither is changed. After
/// the right line in `store.role` it starts.
#[tokio::test]
async fn a_server_judges_its_own_store_before_it_opens_the_repository() -> Outcome {
    for file in [None, Some("role repository\n"), Some("role other\n")] {
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data");
        let system = data.join("system");
        std::fs::create_dir_all(&system)?;
        earlier_store(&data)?;
        earlier_store(&system)?;
        if let Some(file) = file {
            std::fs::write(system.join("store.role"), file)?;
        }
        let before = unlocked(&data)?;
        let config = configure(dir.path(), &data)?;
        let output = failed_start(&config)?;
        assert!(output.contains("store.role"), "{file:?}: {output}");
        assert!(unlocked(&data)? == before, "{file:?}: changed");
        std::fs::write(system.join("store.role"), "role system\n")?;
        drop(Server::start(&config).await?);
    }
    Ok(())
}

/// Spec: so does a replica, before it asks its primary for an image: placed, it would be the
/// largest change there is.
#[tokio::test]
async fn a_replica_judges_its_own_store_before_it_asks_for_an_image() -> Outcome {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let system = data.join("system");
    std::fs::create_dir_all(&system)?;
    earlier_store(&system)?;
    let before = unlocked(&data)?;
    let config = configure(dir.path(), &data)?;
    let mut text = std::fs::read_to_string(&config)?;
    // Nothing answers there: a start that asked it would say so.
    text.push_str(
        "[replication]\nmode = \"replica\"\nprimary = \"http://127.0.0.1:9\"\ntoken = \"x\"\n",
    );
    std::fs::write(&config, text)?;
    let output = failed_start(&config)?;
    assert!(output.contains("store.role"), "{output}");
    assert!(
        !output.contains("for an image"),
        "the primary was asked: {output}"
    );
    assert!(unlocked(&data)? == before, "changed");
    Ok(())
}

/// Spec: a repository's directory that isn't known to be one is listed as unavailable with what
/// to do about it, and the server runs on. The log doesn't call the repository unavailable.
#[tokio::test]
async fn a_directory_that_is_not_known_is_listed_with_what_to_do() -> Outcome {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let other = data.join("repositories").join("r");
    record_a_change(dir.path(), &dir.path().join("other")).await?;
    std::fs::create_dir_all(data.join("repositories"))?;
    std::fs::rename(dir.path().join("other/system"), &other)?;
    for name in ["store.role", "role.provisional"] {
        let _ = std::fs::remove_file(other.join(name));
    }
    let before = unlocked(&other)?;
    let server = Server::start(&configure(dir.path(), &data)?).await?;
    let query = "/api/v1/repositories/r/query";
    let status = server
        .status_of(reqwest::Method::POST, query, "SELECT * WHERE {}")
        .await?;
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let output = server.output();
    assert!(output.contains("`role repository`"), "{output}");
    assert!(!output.contains("repository unavailable"), "{output}");
    drop(server);
    assert!(unlocked(&other)? == before, "changed");
    Ok(())
}
