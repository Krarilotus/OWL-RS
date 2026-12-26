//! What an open says of a log that starts after the next revision.

use super::tests::{config, quad};
use super::wal::{list_segments, wal_dir};
use crate::{Engine, StoreLock};

fn commit(engine: &Engine, n: u64) {
    let mut tx = engine.transaction();
    tx.insert(quad(n).as_ref());
    tx.commit().unwrap();
}

/// Spec (docs/spec/02-storage-and-transactions.md, recovery): an open whose newest segments
/// start after the next revision and hold no record warns once, naming every revision that may
/// be missing. With the next commit in the last of them there is nothing left to warn of, nor
/// after a checkpoint that leaves a new, empty segment after it. Whoever locked the directory.
#[test]
fn a_log_that_starts_late_is_warned_of_once_until_the_next_commit() {
    warned_of_once_until_the_next_commit(|dir| Engine::open(dir, config()));
    warned_of_once_until_the_next_commit(|dir| {
        Engine::open_locked(dir, StoreLock::acquire(dir)?, config(), None)
    });
}

fn warned_of_once_until_the_next_commit(open: fn(&std::path::Path) -> crate::EngineResult<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    commit(&engine, 1);
    engine.checkpoint().unwrap();
    drop(engine);
    // One empty segment, of revision 2: two instead, of 5 and 7.
    let (first, path) = list_segments(&wal_dir(dir.path())).unwrap().remove(0);
    assert_eq!(first, 2);
    let named = |first: u64| path.with_file_name(format!("{first:020}.wal"));
    std::fs::copy(&path, named(7)).unwrap();
    std::fs::rename(&path, named(5)).unwrap();
    let open = || crate::fault_points::warnings_from("revision", || open(dir.path()).unwrap());
    let (engine, warnings) = open();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with("revisions 2 to 6 may be missing"),
        "{warnings:?}"
    );
    assert_eq!(engine.stats().revision, 1);
    commit(&engine, 2);
    drop(engine);
    let (engine, warnings) = open();
    assert_eq!((engine.stats().revision, warnings), (2, Vec::new()));
    engine.checkpoint().unwrap();
    drop(engine);
    let (engine, warnings) = open();
    assert_eq!((engine.stats().revision, warnings), (2, Vec::new()));
}
