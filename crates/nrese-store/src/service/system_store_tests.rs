//! A system store comes only from its own constructors: a scratch store in memory, and the
//! server's own state where `beside` places it.

use std::path::Path;
use std::sync::Arc;

use nrese_rdf::{GraphName, NamedNode, Quad};

use crate::access::{AccessControl, Change, Principal, SettingsPatch};
use crate::{ProcessMemory, Runtime, StoreConfig, StoreError, StoreService, SystemStore};

fn beside(repository: &Path) -> SystemStore {
    let runtime = Arc::new(Runtime::new(0, 0));
    SystemStore::beside(&StoreConfig::on_disk(repository), runtime).unwrap()
}

/// An administrator's change of the session hours to 13, with its reason.
fn change_the_session_hours(system: SystemStore) -> AccessControl {
    let access = AccessControl::open(system, "urn:nrese:").unwrap();
    let admin = Principal {
        admin: true,
        ..Principal::default()
    };
    let hours = SettingsPatch {
        session_hours: Some(13),
        ..SettingsPatch::default()
    };
    access
        .apply(&admin, Change::Settings(hours), "longer sessions")
        .unwrap();
    access
}

/// A scratch store is in memory: one asked for on disk is refused, and nothing is made
/// there.
#[test]
fn a_scratch_store_on_disk_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scratch");
    let opened = SystemStore::new(StoreConfig::on_disk(&path));
    assert!(
        matches!(opened, Err(StoreError::ScratchOnDisk)),
        "a scratch store opened on disk"
    );
    assert!(!path.exists(), "the refused store made its directory");
}

/// A scratch store refuses a directory already in use as it refuses any on disk, and the
/// system store `beside` the store there keeps its state in its own place: the store keeps
/// its revision and statements.
#[test]
fn a_scratch_store_refuses_a_directory_in_use_and_beside_keeps_its_own() {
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
        matches!(SystemStore::new(config()), Err(StoreError::ScratchOnDisk)),
        "a scratch store opened on disk"
    );
    let access = change_the_session_hours(beside(dir.path()));
    assert_eq!(
        access.history(10).unwrap().len(),
        1,
        "the system store's own history"
    );
    drop(access);
    let repository = StoreService::new(config()).unwrap();
    assert_eq!(repository.current_revision(), revision);
    assert_eq!(
        repository.stats().unwrap().quad_count,
        1,
        "the repository's statements"
    );
}

/// The system store beside an on-disk repository opens the directory reserved for it,
/// `system` in the repository's, and makes nothing else there.
#[test]
fn the_system_store_opens_its_reserved_directory_alone() {
    let dir = tempfile::tempdir().unwrap();
    drop(change_the_session_hours(beside(dir.path())));
    let entries: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["system"]);
    let config = super::config_beside(&StoreConfig::on_disk(dir.path()));
    assert_eq!(config.data_dir, dir.path().join("system"));
}

/// The system store takes the repository's memory policy. With the limit switched off (0)
/// it needs no reading, so a server whose memory can't be read, and whose limits are all 0,
/// opens its system store too.
#[test]
fn the_system_store_takes_the_repositorys_memory_policy() {
    for repository in [
        StoreConfig::in_memory(),
        StoreConfig::on_disk(std::path::PathBuf::from("unused")),
    ] {
        let repository = StoreConfig {
            process_memory_bytes: ProcessMemory::Bytes(0),
            ..repository
        };
        let policy = super::config_beside(&repository).process_memory_bytes;
        assert_eq!(policy, ProcessMemory::Bytes(0), "{:?}", repository.mode);
        assert_eq!(
            policy
                .resolve_with(true, || Err(crate::memory::Unread::Failed))
                .ok(),
            Some(0),
            "opens where memory isn't read"
        );
    }
}
