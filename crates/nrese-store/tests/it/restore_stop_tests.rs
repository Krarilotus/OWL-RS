//! A restore an operator starts, stopped during the copy of its image or once the image has its
//! name (a second process of this test binary that ends there): never opened as an empty store,
//! and the same restore again goes on (`docs/ops/backups.md`, restoring).

use std::fs;
use std::path::{Path, PathBuf};

use crate::support::Writes;
use nrese_engine::EngineError;
use nrese_store::{StoreConfig, StoreError, StoreService, restore_image, restore_until};
use tempfile::tempdir;

/// The restore a second process runs and ends in: `<kind>\n<stop>\n<backup>\n<target>`.
const STOPPED: &str = "NRESE_TEST_STOPPED_RESTORE";

/// The second process's exit where its restore was stopped.
const STOPPED_CODE: i32 = 7;

/// In a second process ([`stopped`]): runs the restore [`STOPPED`] names and exits with
/// [`STOPPED_CODE`] at its stop: `copy`, just before the copy of its image is synced, or
/// `named`, just after the image has its name; with 4 where the restore ends otherwise. In a
/// test run (no variable) it does nothing.
#[test]
fn a_restore_this_process_stops() {
    let Ok(job) = std::env::var(STOPPED) else {
        return;
    };
    let mut lines = job.lines();
    let kind = lines.next().unwrap_or_default().to_owned();
    let stop = lines.next().unwrap_or_default().to_owned();
    let backup = PathBuf::from(lines.next().unwrap_or_default());
    let target = PathBuf::from(lines.next().unwrap_or_default());
    let manifest = nrese_store::read_manifest(&backup).unwrap();
    let at = match stop.as_str() {
        "copy" => target.join(format!("{}.placing", manifest.file)),
        _ => target.join(&manifest.file),
    };
    nrese_engine::fault_points::at_file_step(&at, || std::process::exit(STOPPED_CODE));
    let ended = match kind.as_str() {
        "image" => restore_image(&backup, &target).map(|_| ()),
        "until" => restore_until(&backup, &target, &[], None, None).map(|_| ()),
        _ => restore_until(&backup, &target, &[], Some(manifest.revision), None).map(|_| ()),
    };
    eprintln!("the restore ended: {ended:?}");
    std::process::exit(4);
}

/// How a second process of this test binary ended, which ran a restore of `kind` (`image`,
/// `until` without logs, `point` with a revision to stop at) from `backup` into `target` and was
/// to end at `stop` ([`a_restore_this_process_stops`]).
fn stopped(kind: &str, stop: &str, backup: &Path, target: &Path) -> Option<i32> {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "restore_stop_tests::a_restore_this_process_stops",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(
            STOPPED,
            format!("{kind}\n{stop}\n{}\n{}", backup.display(), target.display()),
        )
        .status()
        .unwrap()
        .code()
}

/// The image in `root/backup` of a store that holds `<urn:restored> <urn:p> <urn:o>`.
fn image(root: &Path) -> PathBuf {
    let store = StoreService::new(StoreConfig::on_disk(root.join("source"))).unwrap();
    store
        .execute_update_str("INSERT DATA { <urn:restored> <urn:p> <urn:o> }")
        .unwrap();
    let backup = root.join("backup");
    store.backup_image(&backup).unwrap();
    backup
}

/// Whether the store in `dir` holds the image's statement.
fn holds(dir: &Path) -> bool {
    let store = StoreService::new(StoreConfig::on_disk(dir)).unwrap();
    let answer = store
        .execute_query_str("ASK { <urn:restored> <urn:p> <urn:o> }")
        .unwrap();
    String::from_utf8_lossy(&answer.payload).contains("true")
}

/// The same plain restore of `kind` as [`stopped`] ran, in this process.
fn restore(kind: &str, backup: &Path, target: &Path) -> Result<(), StoreError> {
    match kind {
        "image" => restore_image(backup, target).map(|_| ()),
        _ => restore_until(backup, target, &[], None, None).map(|_| ()),
    }
}

/// Spec (`docs/ops/backups.md`, restoring): a restore of an image alone, by `restore_image` and
/// by `restore_until` without logs, stopped (its process ends) during its image's copy or once
/// the image has its name and before the restore is done, leaves its directory refused by the
/// next open as an unfinished restore, not opened as an empty store; the same restore again
/// succeeds, and the store holds the image's statement. Every row is checked.
#[test]
fn a_plain_restore_stopped_during_its_copy_is_refused_and_the_same_again_goes_on() {
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let mut wrong = Vec::new();
    for (kind, stop) in [
        ("image", "copy"),
        ("until", "copy"),
        ("image", "named"),
        ("until", "named"),
    ] {
        let row = format!("{kind} stopped at {stop}");
        let target = root.path().join(format!("{kind}-{stop}"));
        let code = stopped(kind, stop, &backup, &target);
        assert_eq!(code, Some(STOPPED_CODE), "{row}: the set-up: stopped");
        match StoreService::new(StoreConfig::on_disk(&target)) {
            Err(StoreError::Engine(EngineError::UnfinishedRestore)) => {}
            Err(error) => wrong.push(format!("{row}: the open: {error}")),
            Ok(store) => wrong.push(format!(
                "{row}: opened, {} quads",
                store.stats().unwrap().quad_count
            )),
        }
        if let Err(error) = restore(kind, &backup, &target) {
            wrong.push(format!("{row}: the same restore again: {error}"));
            continue;
        }
        if !holds(&target) {
            wrong.push(format!(
                "{row}: the restored store lacks the image's statement"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`docs/ops/backups.md`, restoring): a plain restore doesn't take over the mark a
/// point-in-time restore left, stopped during its image's copy: both are refused, and so is the
/// next open.
#[test]
fn a_plain_restore_doesnt_take_over_a_point_in_time_restores_mark() {
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let target = root.path().join("point");
    let code = stopped("point", "copy", &backup, &target);
    assert_eq!(code, Some(STOPPED_CODE), "the set-up: stopped in the copy");
    for kind in ["image", "until"] {
        assert!(
            restore(kind, &backup, &target).is_err(),
            "{kind}: taken over"
        );
    }
    let opened = StoreService::new(StoreConfig::on_disk(&target));
    assert!(
        matches!(
            opened,
            Err(StoreError::Engine(EngineError::UnfinishedRestore))
        ),
        "the open after them"
    );
}

/// Spec (`docs/ops/backups.md`, restoring): an open removes only a checkpoint's own temporaries:
/// a folder `x.tmp` and a file `notes.tmp` of someone else's in the data directory don't keep the
/// store from opening, and both stay as they were.
#[test]
fn an_open_leaves_what_others_named_tmp() {
    let dir = tempdir().unwrap();
    drop(StoreService::new(StoreConfig::on_disk(dir.path())).unwrap());
    let (folder, notes) = (dir.path().join("x.tmp"), dir.path().join("notes.tmp"));
    fs::create_dir(&folder).unwrap();
    fs::write(&notes, b"mine").unwrap();
    if let Err(error) = StoreService::new(StoreConfig::on_disk(dir.path())) {
        panic!("the open: {error}");
    }
    assert!(folder.is_dir(), "the folder x.tmp");
    assert_eq!(
        fs::read(&notes).ok().as_deref(),
        Some(&b"mine"[..]),
        "notes.tmp"
    );
}
