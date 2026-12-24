//! A store opens only in the role its first open gave it. Another role's open is refused and
//! writes nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nrese_store::access::{AccessControl, Change, Principal, SettingsPatch};
use nrese_store::{
    Runtime, StoreConfig, StoreError, StoreResult, StoreRole, StoreService, SystemStore,
};

use crate::support::Writes;

/// The store in `dir`, opened as a repository.
fn repository(dir: &Path) -> StoreResult<StoreService> {
    StoreService::new(StoreConfig::on_disk(dir))
}

/// The system store of the server whose data directory is `data`.
fn system(data: &Path) -> StoreResult<SystemStore> {
    let runtime = Arc::new(Runtime::new(0, 0));
    SystemStore::beside(&StoreConfig::on_disk(data), runtime)
}

/// Whether an open was refused because its directory holds `role`.
fn holds<T>(role: StoreRole, opened: StoreResult<T>) -> bool {
    matches!(opened, Err(StoreError::OtherRole { role: held, .. }) if held == role)
}

/// How many changes the access state in `system` records.
fn changes(system: SystemStore) -> usize {
    let access = AccessControl::open(system, "urn:nrese:").unwrap();
    access.history(100).unwrap().len()
}

/// Records one change in the access state in `system`.
fn change(system: SystemStore) {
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
}

/// Everything under `dir`, by its path there: a file with its bytes, a directory with
/// `None`.
pub fn entries(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(next) = open.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            // A lock file isn't read: it is empty, and Windows lets nobody read a held one.
            let held = path.is_file().then(|| match path.ends_with("LOCK") {
                true => Vec::new(),
                false => std::fs::read(&path).unwrap(),
            });
            found.insert(path.strip_prefix(dir).unwrap().to_path_buf(), held);
            if path.is_dir() {
                open.push(path);
            }
        }
    }
    found
}

/// The data directory `fixture` an earlier version's server left (`nrese-server`'s
/// fixtures), copied to `to`.
pub fn earlier(fixture: &str, to: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../nrese-server/tests/fixtures")
        .join(fixture)
        .join("data");
    // In path order: a directory before what it holds.
    for (path, held) in entries(&from) {
        match held {
            Some(bytes) => std::fs::write(to.join(path), bytes).unwrap(),
            None => std::fs::create_dir(to.join(path)).unwrap(),
        }
    }
}

/// Spec: a store opens only in the role its first open gave it. Another role's open is
/// refused with nothing written, and its own opens it again with what it held.
#[test]
fn a_store_opens_only_in_its_first_role() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("system");
    let revision = {
        let store = repository(&dir).unwrap();
        store
            .execute_update_str("INSERT DATA { <urn:x:s> <urn:x:p> <urn:x:o> }")
            .unwrap();
        store.current_revision()
    };
    let before = entries(&dir);
    assert!(
        holds(StoreRole::Repository, system(data.path())),
        "a store opened in another role"
    );
    assert!(entries(&dir) == before, "the refused open wrote there");
    let store = repository(&dir).unwrap();
    assert_eq!(store.current_revision(), revision);
    assert_eq!(store.stats().unwrap().quad_count, 1);
}

/// Spec: a store opens only in the role its first open gave it, whichever that was.
#[test]
fn a_store_opens_only_in_its_first_role_whichever_it_is() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("system");
    change(system(data.path()).unwrap());
    let before = entries(&dir);
    assert!(
        holds(StoreRole::System, repository(&dir)),
        "a store opened in another role"
    );
    assert!(entries(&dir) == before, "the refused open wrote there");
    assert_eq!(changes(system(data.path()).unwrap()), 1);
}

/// Spec: a store from before roles were recorded that holds only the server's own graphs isn't
/// opened as a repository, whatever its place: it may be the server's own. Nothing is written.
#[test]
fn an_earlier_system_store_is_not_opened_as_a_repository() {
    let data = tempfile::tempdir().unwrap();
    earlier("main-store", data.path());
    let dir = data.path().join("system");
    let before = entries(&dir);
    let error = repository(&dir).map(drop).unwrap_err().to_string();
    assert!(error.contains("was not opened as a repository"), "{error}");
    assert!(entries(&dir) == before, "the refused open wrote there");
    assert_eq!(changes(system(data.path()).unwrap()), 7);
}

/// Spec: a store from before roles were recorded keeps the role its own contents show,
/// whichever open meets it first, and its two statements.
#[test]
fn an_earlier_store_keeps_the_role_its_contents_show() {
    let data = tempfile::tempdir().unwrap();
    earlier("main-store", data.path());
    let root = data.path().join("repositories");
    let dir = root.join("system");
    std::fs::rename(root.join("rdfs"), &dir).unwrap();
    drop(repository(&root).unwrap());
    let before = entries(&dir);
    assert!(
        holds(StoreRole::Repository, system(&root)),
        "a store opened in another role"
    );
    assert!(entries(&dir) == before, "the refused open wrote there");
    assert_eq!(repository(&dir).unwrap().stats().unwrap().quad_count, 2);
}

/// Spec: the first open of a store from before roles were recorded gives it its role,
/// which it keeps wherever its directory is moved after that.
#[test]
fn an_earlier_store_keeps_the_role_its_first_open_gave_it() {
    let data = tempfile::tempdir().unwrap();
    earlier("main-store", data.path());
    assert_eq!(changes(system(data.path()).unwrap()), 7);
    let moved = tempfile::tempdir().unwrap();
    let dir = moved.path().join("elsewhere");
    std::fs::rename(data.path().join("system"), &dir).unwrap();
    assert!(
        holds(StoreRole::System, repository(&dir)),
        "a store opened in another role"
    );
}

/// Control: each store of one data directory opens again in its own role, with what it
/// held.
#[test]
fn each_store_opens_again_in_its_own_role() {
    let data = tempfile::tempdir().unwrap();
    repository(data.path())
        .unwrap()
        .execute_update_str("INSERT DATA { <urn:x:s> <urn:x:p> <urn:x:o> }")
        .unwrap();
    change(system(data.path()).unwrap());
    for open in 1..=2 {
        let store = repository(data.path()).unwrap();
        assert_eq!(store.stats().unwrap().quad_count, 1, "open {open}");
        assert_eq!(changes(system(data.path()).unwrap()), 1, "open {open}");
    }
}

/// Control: the stores from before roles were recorded open in their roles, at the first
/// open and the next, and keep as many statements. The counts are the earlier server's own
/// (`expected/readyz.json`; the upgrade test's 8) and the access changes `make.sh` sent it.
#[test]
fn the_earlier_stores_open_with_as_many_statements() {
    for (fixture, quads, recorded) in [("hidden-union-v1.5.0", 8, 0), ("main-store", 42, 7)] {
        let data = tempfile::tempdir().unwrap();
        earlier(fixture, data.path());
        for open in 1..=2 {
            let store = repository(data.path()).unwrap();
            let kept = store.stats().unwrap().quad_count;
            assert_eq!(kept, quads, "{fixture}, open {open}: statements");
            let kept = changes(system(data.path()).unwrap());
            assert_eq!(kept, recorded, "{fixture}, open {open}: access changes");
        }
    }
}
