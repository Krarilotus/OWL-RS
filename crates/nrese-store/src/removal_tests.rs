//! A repository's removal on disk (`crate::removal`), through the catalogue.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::catalog::{Catalog, CatalogError, Removal, RepositorySettings};
use crate::removal::{TRASH, mark_path, marked, staging_path};

fn on_disk(dir: &Path) -> Catalog {
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
    Catalog::open(
        store,
        nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
    )
    .unwrap()
}

fn with_statement(catalog: &Catalog, id: &str) {
    catalog.create(id, RepositorySettings::default()).unwrap();
    let pipeline = Arc::clone(&*catalog.get(id).unwrap().pipeline.read());
    pipeline
        .apply(
            crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(
                "INSERT DATA { <urn:a> <urn:p> <urn:b> }",
            )),
            &crate::Requester::all(),
            &crate::MutationTicket::new(),
        )
        .expect("acknowledged");
}

/// The names the server stages in the repositories' folder: only a mark's, and no id's
/// staging name is any id's mark, a repository's directory (no `~`) or trash. The mark's
/// staging name was the mark's own plus `.tmp`: the mark of the id ending in `.tmp`, which a
/// crash left there. Ids: the review's, a 64-character one.
#[test]
fn a_marks_staging_name_is_no_other_files_name() {
    let root = Path::new("repositories");
    let long = "a".repeat(64);
    let ids = [
        "made",
        "made.tmp",
        "made.tmp.tmp",
        "Made.TMP",
        long.as_str(),
    ];
    for staged in ids.map(|id| staging_path(root, id)) {
        let name = staged.file_name().unwrap().to_str().unwrap();
        for other in ids {
            assert_ne!(
                staged,
                mark_path(root, other),
                "{name} is the mark of {other}"
            );
            assert!(
                !name.eq_ignore_ascii_case(&format!("~removed-{other}")),
                "{name}"
            );
        }
        assert!(marked(name).is_none(), "{name} reads as a mark");
        assert!(name.starts_with('~') && !name.starts_with(TRASH), "{name}");
    }
}

/// A removal drops its own handle on the repository's store before it moves the directory
/// aside: on Windows a store still open can't be moved, and the removal would wait for the
/// next start. Here nothing else holds it, so no handle is left at the move.
#[test]
fn a_removal_holds_no_handle_on_the_store_at_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "probe");
    let store = Arc::downgrade(catalog.get("probe").unwrap().pipeline.read().store());
    let seen = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    crate::removal::tests::BEFORE_MOVE.set(Some(Box::new(move || {
        *record.lock().unwrap() = Some(store.strong_count());
    })));
    let removal = catalog.delete("probe");
    crate::removal::tests::BEFORE_MOVE.set(None);
    assert_eq!(
        *seen.lock().unwrap(),
        Some(0),
        "handles on the store at the move"
    );
    assert_eq!(removal.unwrap(), Removal::Reclaimed);
}

/// Whether repository `id` serves the statement [`with_statement`] wrote.
fn has_statement(catalog: &Catalog, id: &str) -> bool {
    let store = Arc::clone(catalog.get(id).unwrap().pipeline.read().store());
    let answer = store.execute_query_str("ASK { <urn:a> <urn:p> <urn:b> }");
    String::from_utf8(answer.unwrap().payload)
        .unwrap()
        .contains("true")
}

/// A DELETE that fails before its mark is in place (here a non-empty directory at the mark's
/// staging name, so the mark can't be staged) is an error and changes nothing: the repository
/// is still served and answers its statement, no mark is there, and the next start opens it.
#[test]
fn a_delete_that_fails_before_the_rename_leaves_the_repository_serving() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "kept");
    let root = dir.path().join("repositories");
    std::fs::create_dir_all(staging_path(&root, "kept").join("x")).unwrap();
    assert!(catalog.delete("kept").is_err(), "the premise: DELETE fails");
    assert!(
        catalog.get("kept").is_some() && has_statement(&catalog, "kept"),
        "not served after a DELETE that failed before the rename"
    );
    assert!(!mark_path(&root, "kept").exists(), "a mark left");
    drop(catalog);
    let catalog = on_disk(dir.path());
    assert!(
        catalog.get("kept").is_some() && has_statement(&catalog, "kept"),
        "not opened by the next start"
    );
}

/// Only the word a removal writes deletes. A mark without it (an earlier version's empty
/// one, a failed write's) beside a repository holds the repository at the next start:
/// neither opened nor deleted, listed with both steps. A DELETE then removes one; the other,
/// its mark moved out of the folder while stopped, serves its statement after the start.
#[test]
fn a_mark_without_the_word_holds_its_repository() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "kept");
    with_statement(&catalog, "dropped");
    drop(catalog);
    let root = dir.path().join("repositories");
    for id in ["kept", "dropped"] {
        std::fs::write(mark_path(&root, id), b"").unwrap();
    }
    let catalog = on_disk(dir.path());
    assert!(
        root.join("kept").is_dir(),
        "deleted on a mark without the word"
    );
    assert!(catalog.get("kept").is_none(), "opened beside a mark");
    let why = catalog.unavailable("kept").expect("listed");
    assert!(
        why.contains("~removed-kept")
            && why.contains("To keep")
            && why.contains("To remove it, DELETE it; if ")
            && why.contains(
                "~removed-kept is a directory, which a DELETE can't replace, move it out and start the server first"
            ),
        "{why}"
    );
    assert_eq!(catalog.delete("dropped").unwrap(), Removal::Reclaimed);
    assert!(!root.join("dropped").exists());
    drop(catalog);
    std::fs::rename(mark_path(&root, "kept"), dir.path().join("moved-mark")).unwrap();
    let catalog = on_disk(dir.path());
    assert!(
        has_statement(&catalog, "kept"),
        "the kept repository's data"
    );
}

/// A link at a mark's staging name is unlinked, never written through: on Unix, with
/// `~staging-removed-a` a link to `~removed-b`, a DELETE of `a` leaves `b` serving its
/// statement after the next start.
#[cfg(unix)]
#[test]
fn a_link_at_the_staging_name_is_never_written_through() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "a");
    with_statement(&catalog, "b");
    let root = dir.path().join("repositories");
    std::os::unix::fs::symlink(mark_path(&root, "b"), staging_path(&root, "a")).unwrap();
    assert_eq!(catalog.delete("a").unwrap(), Removal::Reclaimed);
    drop(catalog);
    let catalog = on_disk(dir.path());
    assert!(
        catalog.get("b").is_some() && has_statement(&catalog, "b"),
        "b gone: {:?}",
        catalog.unavailable_list()
    );
}

/// A mark that isn't a plain file (a directory of its name; on Unix a dangling link, which
/// a read through it would take for no mark) is never read as absent: its repository is
/// listed unavailable, not opened and not deleted, and the id can't be created. A DELETE
/// can't put its mark over the directory and fails; with the directory moved out while
/// stopped and a start, as the held message says, a DELETE then removes the repository.
#[test]
fn a_mark_that_isnt_a_plain_file_is_not_absent() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "probe");
    with_statement(&catalog, "linked");
    drop(catalog);
    let root = dir.path().join("repositories");
    std::fs::create_dir(mark_path(&root, "probe")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("nowhere"), mark_path(&root, "linked")).unwrap();
    let ids: &[&str] = if cfg!(unix) {
        &["probe", "linked"]
    } else {
        &["probe"]
    };
    let catalog = on_disk(dir.path());
    for &id in ids {
        assert!(catalog.get(id).is_none(), "{id} opened beside its mark");
        assert!(root.join(id).is_dir(), "{id} deleted");
        assert!(catalog.unavailable(id).is_some(), "{id} not listed");
        let created = catalog.create(id, RepositorySettings::default());
        assert!(
            matches!(created, Err(CatalogError::Conflict(_))),
            "{created:?}"
        );
    }
    assert!(
        catalog.delete("probe").is_err(),
        "the premise: DELETE fails"
    );
    drop(catalog);
    std::fs::rename(mark_path(&root, "probe"), dir.path().join("moved-mark")).unwrap();
    let removal = on_disk(dir.path()).delete("probe");
    assert_eq!(removal.unwrap(), Removal::Reclaimed);
    assert!(!root.join("probe").exists());
}

/// A mark that names no child of the folder (`~removed-`, `~removed-..`: the folder itself or
/// its parent) is skipped before any path is joined, whatever it holds: nothing is moved,
/// listed or cleared, and the repositories beside it serve.
#[test]
fn a_mark_of_the_folder_itself_or_its_parent_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "beside");
    let root = dir.path().join("repositories");
    for name in ["~removed-", "~removed-.."] {
        std::fs::write(root.join(name), b"removed\n").unwrap();
    }
    let catalog = on_disk(dir.path());
    assert!(
        catalog.unavailable_list().is_empty(),
        "{:?}",
        catalog.unavailable_list()
    );
    assert!(catalog.get("beside").is_some());
    assert!(root.join("~removed-").exists(), "the mark was read");
}

/// The mark is unlinked only once the move is durable: a move whose sync fails keeps the mark
/// (and its trash) for the next start, which finishes the removal. Unlinked first, a crash
/// could keep the unlink and lose the move: the repository back, its DELETE answered.
#[test]
fn the_mark_stays_until_the_move_is_durable() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "probe");
    // The fault starts after the mark is written, at the move.
    crate::removal::tests::BEFORE_MOVE.set(Some(Box::new(|| {
        crate::metadata::tests::FAIL_DIR_SYNC.set(true);
    })));
    let removal = catalog.delete("probe");
    crate::removal::tests::BEFORE_MOVE.set(None);
    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
    let root = dir.path().join("repositories");
    assert!(
        mark_path(&root, "probe").exists(),
        "unlinked before the move was durable"
    );
    assert_eq!(removal.unwrap(), Removal::Pending);
    drop(catalog);
    let catalog = on_disk(dir.path());
    assert!(!mark_path(&root, "probe").exists() && !root.join("probe").exists());
    assert!(catalog.get("probe").is_none());
}

/// A held repository whose DELETE can't move its directory aside (here a non-empty directory
/// already at its trash name) stays listed with why and the steps by hand, not dropped from
/// the list until the next start. The steps leave the mark: once the directory is deleted by
/// hand while stopped, the start finishes the removal and the id is free.
#[test]
fn a_listed_repository_whose_removal_cant_move_stays_listed() {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "kept");
    let root = dir.path().join("repositories");
    std::fs::write(mark_path(&root, "kept"), b"").unwrap();
    let catalog = on_disk(dir.path());
    assert!(catalog.unavailable("kept").is_some(), "the premise: held");
    let blocker = root.join(format!("{TRASH}kept-0"));
    crate::removal::tests::BEFORE_MOVE.set(Some(Box::new(move || {
        std::fs::create_dir_all(blocker.join("x")).unwrap();
    })));
    let removal = catalog.delete("kept");
    crate::removal::tests::BEFORE_MOVE.set(None);
    assert_eq!(removal.unwrap(), Removal::Pending, "the premise: not moved");
    let why = catalog.unavailable("kept").expect("dropped from the list");
    assert!(
        why.contains("couldn't be moved aside")
            && why.contains("the start deletes")
            && why.contains("Leave the mark"),
        "{why}"
    );
    drop(catalog);
    std::fs::remove_dir_all(root.join("kept")).unwrap();
    let catalog = on_disk(dir.path());
    assert!(
        !mark_path(&root, "kept").exists(),
        "the removal not finished"
    );
    catalog
        .create("kept", RepositorySettings::default())
        .unwrap();
}

/// A mark beside no directory is cleared by a start whose sync held, whatever it holds and
/// however long its id: an earlier version's mark of a 64-character id's `.tmp` is one.
#[test]
fn a_mark_of_no_directory_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    drop(on_disk(dir.path()));
    let root = dir.path().join("repositories");
    std::fs::create_dir_all(&root).unwrap();
    let long = format!("{}.tmp", "a".repeat(64));
    std::fs::write(mark_path(&root, &long), b"").unwrap();
    std::fs::write(mark_path(&root, "gone"), b"removed\n").unwrap();
    let catalog = on_disk(dir.path());
    assert!(!mark_path(&root, &long).exists());
    assert!(!mark_path(&root, "gone").exists());
    assert!(catalog.unavailable_list().is_empty());
}

/// What the next start lists for repository `live` (one statement), held by an empty mark whose
/// time is `marked` of the time just after its commit.
fn held_message(marked: fn(SystemTime) -> SystemTime) -> String {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "live");
    let root = dir.path().join("repositories");
    let mark = std::fs::File::create(mark_path(&root, "live")).unwrap();
    mark.set_modified(marked(SystemTime::now())).unwrap();
    drop(mark);
    on_disk(dir.path()).unavailable("live").expect("held")
}

const FLAG: &str = ": the change is later than the mark";

/// A held repository committed to after its mark was made is flagged "the change is later than
/// the mark", with the sentence that says these are times only.
#[test]
fn a_held_repository_written_after_its_mark_is_flagged() {
    let why = held_message(|commit| commit - Duration::from_secs(7200));
    assert!(why.contains("Its last change: revision"), "{why}");
    assert!(why.contains(FLAG), "not flagged: {why}");
    assert!(
        why.contains("These are times only: a write can have ended during the removal, and clocks can differ. Check your own record of removals before you delete."),
        "{why}"
    );
}

/// The newest time of a file under `dir`.
fn newest_file(dir: &Path) -> SystemTime {
    let mut newest = SystemTime::UNIX_EPOCH;
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let meta = entry.metadata().unwrap();
        let time = match meta.is_dir() {
            true => newest_file(&entry.path()),
            false => meta.modified().unwrap(),
        };
        newest = newest.max(time);
    }
    newest
}

/// The flag goes by the commit's own time, not by file times: the mark made after the last
/// commit, then a checkpoint written (a close may write one), the order checked, the
/// repository isn't flagged.
#[test]
fn a_checkpoint_after_the_mark_doesnt_flag() {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "live");
    let committed = SystemTime::now();
    let root = dir.path().join("repositories");
    std::thread::sleep(Duration::from_millis(50));
    std::fs::write(mark_path(&root, "live"), b"").unwrap();
    let marked = std::fs::metadata(mark_path(&root, "live"))
        .and_then(|meta| meta.modified())
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(root.join("live"))).unwrap();
    store.engine().checkpoint().unwrap();
    drop(store);
    assert!(
        committed < marked && newest_file(&root.join("live")) > marked,
        "the premise: commit, mark, checkpoint in that order"
    );
    let why = on_disk(dir.path()).unavailable("live").expect("held");
    assert!(why.contains("Its last change: revision"), "{why}");
    assert!(!why.contains(FLAG), "flagged by a checkpoint: {why}");
}

/// A held repository whose last commit is before its mark may be live: it is listed without any
/// word that calls it removed (the mark's own name aside).
#[test]
fn a_held_repository_is_never_called_removed() {
    let why = held_message(|commit| commit + Duration::from_secs(60));
    let text = why.replace("~removed-live", "");
    assert!(!text.contains("removed"), "called removed: {why}");
    assert!(!why.contains(FLAG), "{why}");
}

/// The names in the repositories' folder, sorted.
fn names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A start of the catalogue whose syncs of the repositories' folder fail where `fail`, the
/// default store's not (as in the server, its inferences settled before the catalogue opens).
fn start(dir: &Path, fail: bool) -> Catalog {
    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
    let rules = nrese_reasoner::ReasonerConfig::default();
    store.settle_inferences(&rules).unwrap();
    crate::metadata::tests::FAIL_DIR_SYNC.set(fail);
    let catalog = Catalog::open(store, nrese_reasoner::ReasonerService::new(rules)).unwrap();
    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
    catalog
}

/// A DELETE whose mark is in place but not durable (the folder's sync fails) answers an error
/// that says to DELETE again and takes the repository out of service. The DELETE again, once
/// the folder syncs, finishes: nothing of the repository is left in the folder.
#[test]
fn a_delete_again_after_an_undurable_mark_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "probe");
    crate::metadata::tests::FAIL_DIR_SYNC.set(true);
    let first = catalog.delete("probe");
    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
    assert!(
        matches!(&first, Err(CatalogError::Store(why)) if why.contains("DELETE it again")),
        "the premise: {first:?}"
    );
    assert!(catalog.get("probe").is_none() && catalog.unavailable("probe").is_some());
    assert_eq!(catalog.delete("probe").unwrap(), Removal::Reclaimed);
    let root = dir.path().join("repositories");
    assert!(names(&root).is_empty(), "left: {:?}", names(&root));
}

/// Only an empty plain file at `~deleted-<id>` is a removal mark. Anything else there (a file
/// with content, a directory) beside a repository holds it at the next start: neither opened
/// nor deleted, listed. Beside no directory it is left, and the id can't be created while it is.
#[test]
fn a_foreign_entry_at_the_marks_name_holds_and_refuses_creation() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "filed");
    with_statement(&catalog, "dired");
    drop(catalog);
    let root = dir.path().join("repositories");
    std::fs::write(root.join("~deleted-filed"), b"x").unwrap();
    std::fs::create_dir(root.join("~deleted-dired")).unwrap();
    std::fs::write(root.join("~deleted-free"), b"x").unwrap();
    let catalog = on_disk(dir.path());
    for id in ["filed", "dired"] {
        assert!(
            catalog.get(id).is_none(),
            "{id} opened beside its foreign entry"
        );
        assert!(root.join(id).is_dir(), "{id} deleted");
        assert!(catalog.unavailable(id).is_some(), "{id} not listed");
    }
    let created = catalog.create("free", RepositorySettings::default());
    assert!(
        matches!(created, Err(CatalogError::Conflict(_))),
        "{created:?}"
    );
    assert!(root.join("~deleted-free").exists() && !root.join("free").exists());
}

/// A mark's name whose id would hold `~` names no repository (no id has one): it decides and
/// moves nothing. Here `x`'s DELETE answered but its move failed (a non-empty directory put at
/// its trash name), and marks of the ids `~removed-x` and `~deleted-x`, `x`'s own marks'
/// names, lie in the folder. A start whose move fails again (`x`'s own mark stays), then one
/// that can move: `x` is never served again, and is gone.
#[test]
fn a_mark_of_a_name_with_a_tilde_decides_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "x");
    let root = dir.path().join("repositories");
    let blocker = root.join(format!("{TRASH}x-0"));
    crate::removal::tests::BEFORE_MOVE.set(Some(Box::new(move || {
        std::fs::create_dir_all(blocker.join("x")).unwrap();
    })));
    let removal = catalog.delete("x");
    assert_eq!(removal.unwrap(), Removal::Pending, "the premise: not moved");
    drop(catalog);
    std::fs::write(root.join("~removed-~removed-x"), b"removed\n").unwrap();
    std::fs::write(root.join("~deleted-~deleted-x"), b"").unwrap();
    let catalog = on_disk(dir.path());
    crate::removal::tests::BEFORE_MOVE.set(None);
    assert!(
        catalog.get("x").is_none(),
        "served after its DELETE answered"
    );
    assert!(
        mark_path(&root, "x").exists(),
        "x's own mark moved by a start whose move of x was blocked"
    );
    drop(catalog);
    let catalog = on_disk(dir.path());
    assert!(
        catalog.get("x").is_none(),
        "served after its DELETE answered"
    );
    assert!(!root.join("x").exists(), "not removed");
}

/// An earlier version's mark holds; a DELETE's mark decides, beside it too, whatever the order
/// of the entries. Both beside a directory at a start: removed, both cleared. A held repository
/// DELETEd: removed, both cleared; made again, it serves none of the old data, and a start
/// opens it. Both beside no directory, the start's sync failing: nothing cleared; the next
/// start clears both.
#[test]
fn a_deletes_mark_decides_beside_an_earlier_versions() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "held");
    with_statement(&catalog, "both");
    drop(catalog);
    let root = dir.path().join("repositories");
    for name in ["~removed-held", "~removed-both", "~deleted-both"] {
        std::fs::write(root.join(name), b"").unwrap();
    }
    let catalog = on_disk(dir.path());
    assert!(
        !root.join("both").exists()
            && !root.join("~removed-both").exists()
            && !root.join("~deleted-both").exists(),
        "both marks beside a directory: {:?}",
        names(&root)
    );
    assert!(catalog.unavailable("held").is_some(), "the premise: held");
    assert_eq!(catalog.delete("held").unwrap(), Removal::Reclaimed);
    assert!(!root.join("~removed-held").exists() && !root.join("~deleted-held").exists());
    catalog
        .create("held", RepositorySettings::default())
        .unwrap();
    assert!(!has_statement(&catalog, "held"), "the old data served");
    drop(catalog);
    assert!(
        on_disk(dir.path()).get("held").is_some(),
        "made again, not opened"
    );
    for name in ["~removed-gone", "~deleted-gone"] {
        std::fs::write(root.join(name), b"").unwrap();
    }
    drop(start(dir.path(), true));
    assert!(root.join("~removed-gone").exists() && root.join("~deleted-gone").exists());
    drop(start(dir.path(), false));
    assert!(!root.join("~removed-gone").exists() && !root.join("~deleted-gone").exists());
}

/// The trash name a removal moves a directory to is found without following a link (on Unix):
/// a link at `~trash-<id>-0`, to a directory or to nothing, is taken, so the next name is used,
/// the removal finishes, and the linked-to directory's file stays, after the start's sweep too.
#[cfg(unix)]
#[test]
fn the_trash_name_is_found_without_following_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "live");
    with_statement(&catalog, "dangling");
    let root = dir.path().join("repositories");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), b"x").unwrap();
    std::os::unix::fs::symlink(&outside, root.join(format!("{TRASH}live-0"))).unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("nowhere"),
        root.join(format!("{TRASH}dangling-0")),
    )
    .unwrap();
    for id in ["live", "dangling"] {
        assert_eq!(catalog.delete(id).unwrap(), Removal::Reclaimed, "{id}");
        assert!(!root.join(id).exists(), "{id} left");
    }
    assert!(outside.join("kept").exists(), "followed");
    drop(catalog);
    drop(on_disk(dir.path()));
    assert!(
        outside.join("kept").exists(),
        "followed by the start's sweep"
    );
}

/// Every file under `dir`, by its path from `dir`, with its content, sorted.
#[cfg(unix)]
fn files(dir: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => out.extend(
                files(&path)
                    .into_iter()
                    .map(|(p, bytes)| (Path::new(path.file_name().unwrap()).join(p), bytes)),
            ),
            false => out.push((
                path.strip_prefix(dir).unwrap().to_owned(),
                std::fs::read(&path).unwrap(),
            )),
        }
    }
    out.sort();
    out
}

/// A repository's directory may be a link, followed as before; nothing is written or removed
/// through it by a removal. Beside an earlier version's mark it is held; its DELETE takes the
/// link out of the folder, and the linked-to directory keeps every file and its content (on
/// Unix).
#[cfg(unix)]
#[test]
fn a_linked_repository_is_held_and_its_delete_leaves_its_files() {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "linked");
    let root = dir.path().join("repositories");
    let target = dir.path().join("elsewhere");
    std::fs::rename(root.join("linked"), &target).unwrap();
    std::os::unix::fs::symlink(&target, root.join("linked")).unwrap();
    std::fs::write(root.join("~removed-linked"), b"").unwrap();
    let before = files(&target);
    let catalog = on_disk(dir.path());
    assert!(
        catalog.get("linked").is_none() && catalog.unavailable("linked").is_some(),
        "the premise: held"
    );
    assert_eq!(catalog.delete("linked").unwrap(), Removal::Reclaimed);
    assert!(
        std::fs::symlink_metadata(root.join("linked")).is_err(),
        "the link left in the folder"
    );
    assert!(!before.is_empty());
    assert_eq!(files(&target), before, "the linked-to directory's files");
}
