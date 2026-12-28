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
/// [`STOPPED_CODE`] at its stop: `copy`, just after its image is copied, before the copy is
/// synced, or `named`, just after the image has its name; with 4 where the restore ends
/// otherwise. In a test run (no variable) it does nothing.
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
    nrese_engine::fault_points::at_file_step(&at, || -> std::io::Result<()> {
        std::process::exit(STOPPED_CODE)
    });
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
    image_of(root, "restored", 1)
}

/// The image in `root/backup-{name}` (`root/backup` for `restored`) of a store in
/// `root/source-{name}` that holds `<urn:{name}> <urn:p> <urn:o>`, written by the first of
/// `commits` commits.
fn image_of(root: &Path, name: &str, commits: usize) -> PathBuf {
    let suffix = if name == "restored" {
        String::new()
    } else {
        format!("-{name}")
    };
    let store = StoreService::new(StoreConfig::on_disk(root.join(format!("source{suffix}"))));
    let store = store.unwrap();
    for n in 0..commits {
        let subject = if n == 0 {
            name.to_owned()
        } else {
            format!("{name}{n}")
        };
        store
            .execute_update_str(&format!(
                "INSERT DATA {{ <urn:{subject}> <urn:p> <urn:o> }}"
            ))
            .unwrap();
    }
    let backup = root.join(format!("backup{suffix}"));
    store.backup_image(&backup).unwrap();
    backup
}

/// The image's file name in the backup `backup`.
fn file(backup: &Path) -> String {
    nrese_store::read_manifest(backup).unwrap().file
}

/// Whether the next open of the store in `dir` refuses it as an unfinished restore.
fn refused(dir: &Path) -> Result<(), String> {
    match StoreService::new(StoreConfig::on_disk(dir)) {
        Err(StoreError::Engine(EngineError::UnfinishedRestore)) => Ok(()),
        Err(error) => Err(format!("the open: {error}")),
        Ok(store) => Err(format!(
            "opened, {} quads",
            store.stats().unwrap().quad_count
        )),
    }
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

/// Spec (`docs/ops/backups.md`, restoring): a plain restore takes over only the mark of the same
/// image: another image, here of the same revision and so of the same file name, is refused
/// into a folder a stopped restore left marked, and the next open still refuses it.
#[test]
fn another_image_is_refused_where_a_stopped_restore_left_its_mark() {
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let other = image_of(root.path(), "other", 1);
    assert_eq!(file(&backup), file(&other), "the set-up: one file name");
    let target = root.path().join("target");
    let code = stopped("image", "copy", &backup, &target);
    assert_eq!(code, Some(STOPPED_CODE), "the set-up: stopped in the copy");
    assert!(
        restore_image(&other, &target).is_err(),
        "another image taken in"
    );
    assert_eq!(refused(&target), Ok(()));
}

/// Spec (`docs/ops/backups.md`, restoring): a plain restore that fails with an ordinary error
/// (a test's, as a full disk gives) during its image's copy or once the image has its name leaves
/// its mark: the next open refuses the folder, and the same restore again succeeds with the
/// image's statement. Every row is checked.
#[test]
fn a_plain_restore_that_fails_leaves_its_mark_and_the_same_again_goes_on() {
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let name = file(&backup);
    let mut wrong = Vec::new();
    for (stop, at) in [("copy", format!("{name}.placing")), ("named", name.clone())] {
        let target = root.path().join(format!("failed-{stop}"));
        nrese_engine::fault_points::at_file_step(&target.join(&at), || {
            Err(std::io::Error::other("a test's failure"))
        });
        let failed = restore_image(&backup, &target);
        assert!(failed.is_err(), "{stop}: the set-up: the restore failed");
        if let Err(why) = refused(&target) {
            wrong.push(format!("{stop}: {why}"));
        }
        match restore_image(&backup, &target) {
            Ok(_) if holds(&target) => {}
            Ok(_) => wrong.push(format!("{stop}: restored without the image's statement")),
            Err(error) => wrong.push(format!("{stop}: the same restore again: {error}")),
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`docs/ops/backups.md`, restoring): an image kept read-only, its restore stopped during
/// the copy, is restored by the same restore again (on Unix, by a user other than root, whom no
/// mode stops).
#[cfg(unix)]
#[test]
fn a_read_only_image_stopped_during_its_copy_is_restored_again() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let kept = backup.join(file(&backup));
    let mode = |bits| fs::set_permissions(&kept, fs::Permissions::from_mode(bits));
    mode(0o444).unwrap();
    let writable = fs::OpenOptions::new().write(true).open(&kept).is_ok();
    let target = root.path().join("target");
    let code = stopped("image", "copy", &backup, &target);
    let again = restore_image(&backup, &target);
    mode(0o644).unwrap();
    assert!(
        !writable,
        "the set-up: a read-only file opened for writing (run as root?)"
    );
    assert_eq!(code, Some(STOPPED_CODE), "the set-up: stopped in the copy");
    if let Err(error) = again {
        panic!("the same restore again: {error}");
    }
    assert!(holds(&target), "restored without the image's statement");
}

/// Spec (`docs/ops/backups.md`, restoring): the same restore again doesn't take in what came
/// into its marked folder meanwhile: another store's newer checkpoint, or its log, fails it, and
/// the next open still refuses the folder. Every row is checked.
#[test]
fn what_came_into_a_marked_folder_fails_the_restore_again() {
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let newer = image_of(root.path(), "newer", 3);
    let (ours, theirs) = (
        nrese_store::read_manifest(&backup).unwrap().revision,
        nrese_store::read_manifest(&newer).unwrap().revision,
    );
    assert!(
        theirs > ours,
        "the set-up: a newer store ({theirs} after {ours})"
    );
    let log = root.path().join("source-newer").join("wal");
    let mut wrong = Vec::new();
    for row in ["checkpoint", "log"] {
        let target = root.path().join(format!("foreign-{row}"));
        let code = stopped("image", "copy", &backup, &target);
        assert_eq!(
            code,
            Some(STOPPED_CODE),
            "{row}: the set-up: stopped in the copy"
        );
        match row {
            "checkpoint" => {
                let name = file(&newer);
                fs::copy(newer.join(&name), target.join(&name)).unwrap();
            }
            _ => {
                fs::create_dir_all(target.join("wal")).unwrap();
                for entry in fs::read_dir(&log).unwrap() {
                    let path = entry.unwrap().path();
                    fs::copy(&path, target.join("wal").join(path.file_name().unwrap())).unwrap();
                }
            }
        }
        if restore_image(&backup, &target).is_ok() {
            wrong.push(format!("{row}: the same restore again took it in"));
        }
        if let Err(why) = refused(&target) {
            wrong.push(format!("{row}: {why}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`docs/ops/backups.md`, restoring): the same restore again after a stop once the image
/// has its name copies nothing again: the image there passes its check against the manifest and
/// is kept (no copy is written, a fault point's count).
#[test]
fn the_same_restore_again_keeps_an_image_that_has_its_name() {
    let root = tempdir().unwrap();
    let backup = image(root.path());
    let target = root.path().join("target");
    let code = stopped("image", "named", &backup, &target);
    assert_eq!(code, Some(STOPPED_CODE), "the set-up: stopped once named");
    let copied = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = std::rc::Rc::clone(&copied);
    let copy = target.join(format!("{}.placing", file(&backup)));
    nrese_engine::fault_points::at_file_step(&copy, move || {
        seen.set(true);
        Ok(())
    });
    restore_image(&backup, &target).unwrap();
    assert!(!copied.get(), "the image copied again");
    assert!(holds(&target), "restored without the image's statement");
}
