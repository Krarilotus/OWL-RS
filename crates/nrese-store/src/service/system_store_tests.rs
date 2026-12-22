//! A system store comes only from its own constructor: a scratch store in memory.

use nrese_rdf::{GraphName, NamedNode, Quad};

use crate::{StoreConfig, StoreService, SystemStore};

/// A scratch store is in memory: one asked for on disk is refused, and nothing is made
/// there.
#[test]
fn a_scratch_store_on_disk_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scratch");
    let opened = SystemStore::new(StoreConfig::on_disk(&path));
    assert!(opened.is_err(), "a scratch store opened on disk");
    assert!(!path.exists(), "the refused store made its directory");
}

/// A scratch store refuses a directory already in use as it refuses any on disk, and the
/// store there keeps its revision.
#[test]
fn a_scratch_store_refuses_a_directory_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let config = || StoreConfig::on_disk(dir.path());
    let revision = {
        let repository = StoreService::new(config()).unwrap();
        let node = |name: &str| NamedNode::new_unchecked(name);
        let quad = Quad::new(
            node("urn:x:s"),
            node("urn:x:p"),
            node("urn:x:o"),
            GraphName::DefaultGraph,
        );
        let mut tx = repository.engine().transaction();
        tx.insert(quad.as_ref());
        tx.commit().unwrap();
        repository.current_revision()
    };
    assert!(revision > 0, "the repository committed nothing");
    assert!(
        SystemStore::new(config()).is_err(),
        "a scratch store opened on disk"
    );
    let repository = StoreService::new(config()).unwrap();
    assert_eq!(repository.current_revision(), revision);
}
