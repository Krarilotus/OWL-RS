//! [`super::last_commit`]: a store's last change read from its files, the store not opened.

use std::path::{Path, PathBuf};

use super::fault;
use super::last_commit;
use super::tests::{commit, config};
use crate::Engine;

/// A store in `dir` with one commit a time in `times` (revisions 1, 2, ...); `between` runs
/// after each commit with its revision, the engine still open.
fn store(dir: &Path, times: &[u64], between: &mut dyn FnMut(&Engine, u64)) {
    let engine = Engine::open(dir, config()).unwrap();
    for (n, at) in times.iter().enumerate() {
        fault::CLOCK.set(Some(*at));
        commit(&engine, n as u64).unwrap();
        fault::CLOCK.set(None);
        between(&engine, n as u64 + 1);
    }
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let found = super::wal::list_segments(&super::wal::wal_dir(dir)).unwrap();
    found.into_iter().map(|(_, path)| path).collect()
}

/// The higher revision wins: an older log file beside a newer checkpoint gives the checkpoint's
/// revision and time.
#[test]
fn a_newer_checkpoint_wins_over_an_older_log() {
    let dir = tempfile::tempdir().unwrap();
    let mut kept = None;
    store(
        dir.path(),
        &[1000, 2000],
        &mut |engine, revision| match revision {
            1 => kept = Some(std::fs::read(&segments(dir.path())[0]).unwrap()),
            _ => drop(engine.checkpoint().unwrap()),
        },
    );
    // The log file as it was after revision 1, back beside the checkpoint of revision 2.
    let older = super::wal::wal_dir(dir.path()).join(format!("{:020}.wal", 1));
    std::fs::write(&older, kept.unwrap()).unwrap();
    assert_eq!(last_commit(dir.path()).unwrap(), Some((2, Some(2000))));
}

/// The newest log file may hold no record yet: the answer comes from the file before it.
#[test]
fn an_empty_newest_log_file_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path(), &[1000, 2000], &mut |_, _| {});
    let empty = super::wal::wal_dir(dir.path()).join(format!("{:020}.wal", 99));
    std::fs::write(empty, b"").unwrap();
    assert_eq!(last_commit(dir.path()).unwrap(), Some((2, Some(2000))));
}

/// A checkpoint whose time word carries the unknown-time bit has no time to give: its revision
/// alone, never the store's clock in that word.
#[test]
fn a_checkpoint_of_unknown_time_gives_its_revision_alone() {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path(), &[1000], &mut |engine, _| {
        engine.checkpoint().unwrap();
    });
    let image = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "nck"))
        .unwrap();
    let mut bytes = std::fs::read(&image).unwrap();
    let at = bytes.len() - 12;
    // The unknown-time bit (the top one) over a clock of 5000.
    bytes[at..at + 8].copy_from_slice(&(5000u64 | 1 << 63).to_le_bytes());
    std::fs::write(&image, bytes).unwrap();
    assert_eq!(last_commit(dir.path()).unwrap(), Some((1, None)));
}

/// A torn tail (a crash during an append) is no record: the last whole one before it answers.
#[test]
fn a_torn_tail_is_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path(), &[1000, 2000, 3000], &mut |_, _| {});
    let newest = segments(dir.path()).pop().unwrap();
    let len = std::fs::metadata(&newest).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&newest)
        .unwrap()
        .set_len(len - 5)
        .unwrap();
    assert_eq!(last_commit(dir.path()).unwrap(), Some((2, Some(2000))));
}

/// Reading changes nothing in the store's folder: every file there, and its bytes, as before.
#[test]
fn reading_the_last_commit_changes_no_byte() {
    let dir = tempfile::tempdir().unwrap();
    store(dir.path(), &[1000, 2000], &mut |engine, revision| {
        if revision == 1 {
            engine.checkpoint().unwrap();
        }
    });
    fn files(dir: &Path, into: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true => files(&path, into),
                false => into.push((path.clone(), std::fs::read(&path).unwrap())),
            }
        }
    }
    let (mut before, mut after) = (Vec::new(), Vec::new());
    files(dir.path(), &mut before);
    assert_eq!(last_commit(dir.path()).unwrap(), Some((2, Some(2000))));
    files(dir.path(), &mut after);
    before.sort();
    after.sort();
    assert_eq!(before, after);
}

/// Spec: of a raised store the last change is read as of any other: its revision and its time,
/// from the log while that holds the commit, then from the checkpoint alone.
#[test]
fn a_raised_stores_last_commit_is_read_from_its_log_and_from_its_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut raised = config();
    raised.durability.format = crate::StoreFormat::Raised;
    let engine = Engine::open(dir.path(), raised).unwrap();
    fault::CLOCK.set(Some(1000));
    commit(&engine, 0).unwrap();
    fault::CLOCK.set(None);
    let newest = segments(dir.path()).pop().unwrap();
    assert!(std::fs::read(newest).unwrap().starts_with(b"NRESEWL7"));
    assert_eq!(last_commit(dir.path()).unwrap(), Some((1, Some(1000))));
    engine.checkpoint().unwrap();
    drop(engine);
    std::fs::remove_dir_all(super::wal::wal_dir(dir.path())).unwrap();
    let image = std::fs::read(dir.path().join(format!("checkpoint-{:020}.nck", 1))).unwrap();
    assert!(image.starts_with(b"NRESECKD"));
    assert_eq!(last_commit(dir.path()).unwrap(), Some((1, Some(1000))));
}
