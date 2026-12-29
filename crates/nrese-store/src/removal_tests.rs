//! A repository's removal on disk (`crate::removal`), through the catalogue.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::catalog::{Catalog, CatalogError, Removal, RepositorySettings};
use crate::removal::{TRASH, held_path, mark_path, marked};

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

/// A removal writes no file but its own mark, and a mark's name is no other id's mark (case
/// folded, ids that are one directory aside), no repository's directory (no `~`) and no trash.
/// A staging name of the mark's own plus `.tmp` was the mark of the id ending in `.tmp`, which
/// a crash left there. Ids: the review's, a 64-character one. Through the catalogue: a DELETE of
/// `made` leaves `made.tmp` serving, and nothing but `made.tmp` in the folder.
#[test]
fn no_removal_writes_a_file_at_any_name_but_its_own_mark() {
    let root = Path::new("repositories");
    let long = "a".repeat(64);
    let ids = [
        "made",
        "made.tmp",
        "made.tmp.tmp",
        "Made.TMP",
        long.as_str(),
    ];
    for id in ids {
        let mark = mark_path(root, id);
        let name = mark.file_name().unwrap().to_str().unwrap();
        assert_eq!(marked(name), Some(id), "{name}");
        for other in ids.iter().filter(|other| !other.eq_ignore_ascii_case(id)) {
            assert!(
                !name.eq_ignore_ascii_case(&format!("~deleted-{other}"))
                    && !name.eq_ignore_ascii_case(&format!("~removed-{other}")),
                "{name} is a mark of {other}"
            );
        }
        assert!(name.starts_with('~') && !name.starts_with(TRASH), "{name}");
    }
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "made");
    with_statement(&catalog, "made.tmp");
    assert_eq!(catalog.delete("made").unwrap(), Removal::Reclaimed);
    drop(catalog);
    let catalog = on_disk(dir.path());
    assert!(has_statement(&catalog, "made.tmp"), "made.tmp gone");
    assert_eq!(names(&dir.path().join("repositories")), ["made.tmp"]);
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
/// name, which is no mark) is an error and changes nothing: the repository is still served and
/// answers its statement, and no mark is made. With the directory moved out while stopped, the
/// next start opens it.
#[test]
fn a_delete_that_fails_before_the_rename_leaves_the_repository_serving() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "kept");
    let root = dir.path().join("repositories");
    std::fs::create_dir_all(mark_path(&root, "kept").join("x")).unwrap();
    assert!(catalog.delete("kept").is_err(), "the premise: DELETE fails");
    assert!(
        catalog.get("kept").is_some() && has_statement(&catalog, "kept"),
        "not served after a DELETE that failed before its mark"
    );
    assert!(
        mark_path(&root, "kept").join("x").is_dir(),
        "the entry replaced"
    );
    drop(catalog);
    std::fs::rename(mark_path(&root, "kept"), dir.path().join("moved")).unwrap();
    let catalog = on_disk(dir.path());
    assert!(
        catalog.get("kept").is_some() && has_statement(&catalog, "kept"),
        "not opened by the next start"
    );
}

/// An earlier version's mark, empty or holding the word an earlier form wrote, beside a
/// repository holds it at the next start: neither opened nor deleted, listed with both ways
/// out. A DELETE then removes one; the other, its mark moved out of the folder while stopped,
/// serves its statement after the start.
#[test]
fn an_earlier_versions_mark_holds_its_repository() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "kept");
    with_statement(&catalog, "dropped");
    drop(catalog);
    let root = dir.path().join("repositories");
    std::fs::write(held_path(&root, "kept"), b"").unwrap();
    std::fs::write(held_path(&root, "dropped"), b"removed\n").unwrap();
    let catalog = on_disk(dir.path());
    for id in ["kept", "dropped"] {
        assert!(
            root.join(id).is_dir(),
            "{id} deleted on an earlier version's mark"
        );
        assert!(catalog.get(id).is_none(), "{id} opened beside a mark");
    }
    let why = catalog.unavailable("kept").expect("listed");
    assert!(
        why.contains("~removed-kept")
            && why.contains("If its removal was asked for, DELETE it again")
            && why.contains("To keep"),
        "{why}"
    );
    assert_eq!(catalog.delete("dropped").unwrap(), Removal::Reclaimed);
    assert!(!root.join("dropped").exists() && !held_path(&root, "dropped").exists());
    drop(catalog);
    std::fs::rename(held_path(&root, "kept"), dir.path().join("moved-mark")).unwrap();
    let catalog = on_disk(dir.path());
    assert!(
        has_statement(&catalog, "kept"),
        "the kept repository's data"
    );
}

/// A link at a mark's name is never written through, and refuses the DELETE: on Unix, with
/// `~deleted-a` a link to `~deleted-b` (which isn't there), a DELETE of `a` is an error, `a`
/// serves on, no `~deleted-b` is made, and `b` serves its statement after the next start.
#[cfg(unix)]
#[test]
fn a_link_at_the_marks_name_refuses_the_delete() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "a");
    with_statement(&catalog, "b");
    let root = dir.path().join("repositories");
    std::os::unix::fs::symlink(mark_path(&root, "b"), mark_path(&root, "a")).unwrap();
    assert!(catalog.delete("a").is_err(), "the premise: DELETE fails");
    assert!(catalog.get("a").is_some() && has_statement(&catalog, "a"));
    assert!(!mark_path(&root, "b").exists(), "written through the link");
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
    for name in ["~removed-", "~removed-..", "~deleted-", "~deleted-.."] {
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
    std::fs::write(held_path(&root, "kept"), b"").unwrap();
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
        !mark_path(&root, "kept").exists() && !held_path(&root, "kept").exists(),
        "the removal not finished"
    );
    catalog
        .create("kept", RepositorySettings::default())
        .unwrap();
}

/// A mark beside no directory is cleared by a start whose sync held: a removal's, and an
/// earlier version's whatever it holds and however long its id (an earlier version's mark of a
/// 64-character id's `.tmp` is one).
#[test]
fn a_mark_of_no_directory_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    drop(on_disk(dir.path()));
    let root = dir.path().join("repositories");
    std::fs::create_dir_all(&root).unwrap();
    let long = format!("{}.tmp", "a".repeat(64));
    std::fs::write(held_path(&root, &long), b"").unwrap();
    std::fs::write(held_path(&root, "gone"), b"removed\n").unwrap();
    std::fs::write(mark_path(&root, "made"), b"").unwrap();
    let catalog = on_disk(dir.path());
    assert!(names(&root).is_empty(), "left: {:?}", names(&root));
    assert!(catalog.unavailable_list().is_empty());
}

/// What the next start lists for repository `live` (one statement), held by an empty mark whose
/// time is `marked` of the time just after its commit.
fn held_message(marked: fn(SystemTime) -> SystemTime) -> String {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "live");
    let root = dir.path().join("repositories");
    let mark = std::fs::File::create(held_path(&root, "live")).unwrap();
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
    std::fs::write(held_path(&root, "live"), b"").unwrap();
    let marked = std::fs::metadata(held_path(&root, "live"))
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

/// The names in the repositories' folder but its lock file (`~lock`), sorted.
fn names(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "~lock")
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

/// A mark made although its open was refused (on Linux a file is made before it is opened, and
/// a file-access monitor can refuse the open) decides: the DELETE goes on, and the repository
/// is never served again, after a start too.
#[test]
fn a_mark_made_before_a_refused_open_decides() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "x");
    let refused = Arc::new(Mutex::new(false));
    let record = Arc::clone(&refused);
    crate::removal::tests::AT_MARK.set(Some(Box::new(move |made| {
        drop(made?);
        *record.lock().unwrap() = true;
        Err(std::io::ErrorKind::PermissionDenied.into())
    })));
    let removal = catalog.delete("x");
    crate::removal::tests::AT_MARK.set(None);
    assert!(catalog.get("x").is_none(), "served after its mark was made");
    assert!(
        *refused.lock().unwrap(),
        "the premise: a made mark's open refused"
    );
    assert_eq!(removal.unwrap(), Removal::Reclaimed);
    drop(catalog);
    assert!(
        on_disk(dir.path()).get("x").is_none(),
        "served after a start"
    );
}

/// A mark whose make was refused and whose presence then can't be read (on Unix: the folder
/// moved aside and a file put at its path) is taken as made: the DELETE is an error that says so
/// and to DELETE again, and the repository is out of service and listed. With the folder back,
/// the DELETE again finishes.
#[cfg(unix)]
#[test]
fn a_mark_that_cant_be_read_after_a_refused_make_takes_the_repository_out_of_service() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    with_statement(&catalog, "x");
    let root = dir.path().join("repositories");
    let aside = dir.path().join("aside");
    let (folder, moved) = (root.clone(), aside.clone());
    crate::removal::tests::AT_MARK.set(Some(Box::new(move |made| {
        drop(made?);
        std::fs::rename(&folder, &moved)?;
        std::fs::write(&folder, b"")?;
        Err(std::io::ErrorKind::PermissionDenied.into())
    })));
    let first = catalog.delete("x");
    crate::removal::tests::AT_MARK.set(None);
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&aside, &root).unwrap();
    assert!(
        catalog.get("x").is_none() && catalog.unavailable("x").is_some(),
        "served, or not listed, after a DELETE whose mark can't be read"
    );
    assert!(
        matches!(&first, Err(CatalogError::Store(why))
            if why.contains("isn't known to be there") && why.contains("DELETE it again")),
        "{first:?}"
    );
    assert_eq!(catalog.delete("x").unwrap(), Removal::Reclaimed);
    assert!(!root.join("x").exists());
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

/// Spec (`docs/ops/http-api.md`): a repository that was removed is gone, whatever still ran on it
/// as its DELETE was answered: no directory of its name is left, also after the next start, which
/// knows none. An image and an import fail and publish nothing; the planner's statistics aren't
/// kept. On Windows the open store keeps the directory until the next start removes it, so there
/// they may end as on a repository that stays.
#[test]
fn what_still_runs_on_a_removed_repository_makes_no_directory() {
    type Late = fn(&crate::StoreService, &Path) -> bool;
    /// Whether an import of a hundred statements and then `line` fails.
    fn import(store: &crate::StoreService, files: &Path, line: &str) -> bool {
        let file = files.join("late.nt");
        let statements = (0..100).map(|n| format!("<urn:s{n}> <urn:p> <urn:o{n}> .\n"));
        std::fs::write(&file, statements.collect::<String>() + line).unwrap();
        let request = crate::BulkLoadRequest {
            files: vec![file],
            replace: true,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: None,
        };
        store.bulk_load(&request).is_err()
    }
    // What each does, whether its load spills, and whether it fails.
    let late: [(&str, u64, Late); 4] = [
        ("an image", 0, |store, _| {
            let backups = store.config().data_dir.join("backups");
            store.backup_image(&backups.join("films-1")).is_err()
        }),
        ("an import with a bad statement", 0, |store, files| {
            import(store, files, "<urn:s> <urn:p> .\n")
        }),
        ("an import that spills", 384, |store, files| {
            import(store, files, "")
        }),
        ("the planner's statistics", 0, |store, _| {
            store.prepare_statistics();
            true
        }),
    ];
    let mut wrong = Vec::new();
    for (what, spills_from, run) in late {
        let [dir, files] = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let place = dir.path().join("repositories").join("films");
        {
            let store = crate::StoreService::new(crate::StoreConfig {
                bulk_load_memory_bytes: spills_from,
                ..crate::StoreConfig::on_disk(dir.path())
            })
            .unwrap();
            let reasoner = nrese_reasoner::ReasonerConfig::default();
            let reasoner = nrese_reasoner::ReasonerService::new(reasoner);
            let catalog = Catalog::open(store, reasoner).unwrap();
            with_statement(&catalog, "films");
            let films = Arc::clone(catalog.get("films").unwrap().pipeline.read().store());
            let revision = films.current_revision();
            catalog.delete("films").unwrap();
            let failed = run(&films, files.path());
            if !cfg!(windows) {
                if !failed || films.current_revision() != revision {
                    wrong.push(format!("{what}: ended as if the repository were there"));
                }
                if place.exists() {
                    wrong.push(format!("{what}: its directory is there"));
                }
            }
        }
        let catalog = on_disk(dir.path());
        if catalog.get("films").is_some() || catalog.unavailable("films").is_some() {
            wrong.push(format!("{what}: the next start knows it"));
        }
        if place.exists() {
            wrong.push(format!("{what}: its directory is there after the start"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`docs/ops/backups.md`): a restore into a repository's directory comes after the removal of
/// its name is finished: beside a mark of it, this version's, an earlier one's or an entry that is
/// none, either way of restoring is refused with the mark's path, and nothing is made. Only of this
/// version's does the refusal say that a start helps, which finishes that removal alone. Once the
/// mark is gone the restore goes through, and the next start serves what it holds.
#[test]
fn a_restore_comes_after_the_removal_of_its_name() {
    type Restore = fn(&Path, &Path) -> crate::StoreResult<()>;
    type Mark = fn(&Path, &str) -> std::path::PathBuf;
    let restores: [(&str, Restore); 2] = [
        ("an image", |backup, target| {
            crate::restore_image(backup, target).map(drop)
        }),
        ("an image and its log", |backup, target| {
            crate::restore_until(backup, target, &[], None, None).map(drop)
        }),
    ];
    let marks: [(Mark, &str); 3] = [(mark_path, ""), (mark_path, "not empty"), (held_path, "")];
    let backup = tempfile::tempdir().unwrap();
    {
        let source = tempfile::tempdir().unwrap();
        let catalog = on_disk(source.path());
        with_statement(&catalog, "films");
        let films = Arc::clone(catalog.get("films").unwrap().pipeline.read().store());
        films.backup_image(backup.path()).unwrap();
    }
    let mut wrong = Vec::new();
    for (what, restore) in restores {
        for (mark, held) in marks {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("repositories");
            drop(on_disk(dir.path()));
            std::fs::create_dir_all(&root).unwrap();
            let (mark, target) = (mark(&root, "films"), root.join("films"));
            std::fs::write(&mark, held).unwrap();
            let case = format!("{what} beside {} of {held:?}", mark.display());
            match restore(backup.path(), &target) {
                Ok(()) => {
                    wrong.push(format!("{case}: restored"));
                    continue;
                }
                Err(error) => {
                    let said = error.to_string();
                    let decided = held.is_empty() && mark == mark_path(&root, "films");
                    if !said.contains(&mark.display().to_string())
                        || said.contains("start the server once") != decided
                    {
                        wrong.push(format!("{case}: {said}"));
                    }
                }
            }
            let left: Vec<_> = (std::fs::read_dir(&root).unwrap())
                .map(|entry| entry.unwrap().path())
                .collect();
            if left != [mark.clone()] || std::fs::read_to_string(&mark).unwrap() != held {
                wrong.push(format!("{case}: changed: {left:?}"));
            }
            std::fs::remove_file(&mark).unwrap();
            restore(backup.path(), &target).unwrap_or_else(|error| panic!("{case}: {error}"));
            let catalog = on_disk(dir.path());
            let served = catalog.get("films").map(|films| {
                let store = Arc::clone(films.pipeline.read().store());
                store.engine().stats().quads
            });
            if served != Some(1) {
                wrong.push(format!("{case}: then served {served:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A start of the catalogue on the data directory `dir`, its error kept.
fn started(dir: &Path) -> Result<Catalog, CatalogError> {
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
    Catalog::open(
        store,
        nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
    )
}

/// Spec (`Catalog::open`): a folder of repositories that isn't there means no repositories; one
/// that can't be listed (here a file lies in its place) ends the start, its error naming the
/// folder, rather than serve none of the repositories without a word.
#[test]
fn a_start_that_cant_list_the_folder_of_repositories_stops_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    let none = started(dir.path()).expect("the guard: no folder, no repositories");
    assert!(none.list().is_empty(), "the guard");
    drop(none);
    std::fs::write(&root, b"not a folder").unwrap();
    let Err(error) = started(dir.path()) else {
        panic!("a start that can't list {} opened", root.display());
    };
    assert!(
        error.to_string().contains(&root.display().to_string()),
        "{error}"
    );
}

/// Spec (`Catalog::open`): a start whose listing of the folder of repositories yields an error
/// in place of an entry (a test's hook) ends, its error naming the folder, rather than leave
/// that entry's repository neither served nor listed unavailable.
#[test]
fn a_start_whose_listing_cant_read_an_entry_stops_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    with_statement(&on_disk(dir.path()), "live");
    crate::removal::tests::UNREADABLE.set(vec!["live".to_owned()]);
    let opened = started(dir.path());
    crate::removal::tests::UNREADABLE.set(Vec::new());
    let Err(error) = opened else {
        panic!(
            "a start whose listing of {} couldn't read an entry opened",
            root.display()
        );
    };
    assert!(
        error.to_string().contains(&root.display().to_string()),
        "{error}"
    );
}

/// Spec (`Catalog::open`): a folder of repositories that is a link whose target is missing (a
/// share not mounted) is not "no repositories": the start ends, its error naming the folder and
/// why (on Unix).
#[cfg(unix)]
#[test]
fn a_start_whose_folder_of_repositories_is_a_link_without_its_target_stops_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    std::os::unix::fs::symlink(dir.path().join("not-mounted"), &root).unwrap();
    let reason = std::fs::read_dir(&root).unwrap_err().to_string();
    let Err(error) = started(dir.path()) else {
        panic!("a start whose {} leads nowhere opened", root.display());
    };
    let told = error.to_string();
    assert!(
        told.contains(&root.display().to_string()) && told.contains(&reason),
        "{told}"
    );
}

/// Spec (`Catalog::open`): a repository that is a link whose target is missing is listed
/// unavailable, with its path and why, and the repository beside it is served (on Unix).
#[cfg(unix)]
#[test]
fn a_repository_that_is_a_link_without_its_target_is_listed_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    with_statement(&on_disk(dir.path()), "live");
    let link = root.join("gone");
    std::os::unix::fs::symlink(dir.path().join("not-mounted"), &link).unwrap();
    let reason = std::fs::metadata(&link).unwrap_err().to_string();
    let catalog = on_disk(dir.path());
    assert!(has_statement(&catalog, "live"), "the repository beside it");
    let Some(why) = catalog.unavailable("gone") else {
        panic!("a repository at a link without its target isn't listed unavailable");
    };
    assert!(
        why.contains(&link.display().to_string()) && why.contains(&reason),
        "{why}"
    );
}

/// Spec (`Catalog::open`): in a folder of repositories that can be listed but not searched,
/// every repository is listed unavailable, with the folder and why, none skipped without a word
/// (on Unix, by a user other than root, whom no mode stops).
#[cfg(unix)]
#[test]
fn a_repository_in_a_folder_that_cant_be_searched_is_listed_unavailable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    with_statement(&on_disk(dir.path()), "live");
    let mode = |bits| std::fs::set_permissions(&root, std::fs::Permissions::from_mode(bits));
    mode(0o644).unwrap();
    let reason = std::fs::metadata(root.join("live")).map_err(|e| e.to_string());
    let opened = started(dir.path());
    mode(0o755).unwrap();
    let Err(reason) = reason else {
        panic!("the set-up: the folder could be searched (run as root?)");
    };
    let catalog = opened.unwrap();
    let Some(why) = catalog.unavailable("live") else {
        panic!("a repository in a folder that can't be searched isn't listed unavailable");
    };
    assert!(
        why.contains(&root.display().to_string()) && why.contains(&reason),
        "{why}"
    );
}

/// Spec (`Catalog::open`): a removal that waits for a start (its mark there) finishes also for a
/// repository that is a link whose target is gone: the start doesn't list it, and the link is
/// out of the folder (on Unix).
#[cfg(unix)]
#[test]
fn a_waiting_removal_of_a_link_without_its_target_finishes_at_the_start() {
    let dir = tempfile::tempdir().unwrap();
    with_statement(&on_disk(dir.path()), "linked");
    let root = dir.path().join("repositories");
    let target = dir.path().join("elsewhere");
    std::fs::rename(root.join("linked"), &target).unwrap();
    std::os::unix::fs::symlink(&target, root.join("linked")).unwrap();
    std::fs::write(mark_path(&root, "linked"), b"").unwrap();
    std::fs::remove_dir_all(&target).unwrap();
    let catalog = on_disk(dir.path());
    assert!(
        catalog.get("linked").is_none() && catalog.unavailable("linked").is_none(),
        "listed: {:?}",
        catalog.unavailable("linked")
    );
    assert!(
        std::fs::symlink_metadata(root.join("linked")).is_err(),
        "the link left in the folder"
    );
}

/// Spec (`Catalog::open`; `docs/ops/server-setup.md`, what runs): a repository's folder that
/// holds nothing at all (a volume not mounted there, a creation cut off before its settings) is
/// no repository: listed unavailable with its path and why, nothing written into it, the
/// repository beside it served, and a DELETE of it works.
#[test]
fn an_empty_folder_is_listed_unavailable_and_nothing_is_written_into_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    with_statement(&on_disk(dir.path()), "live");
    let films = root.join("films");
    std::fs::create_dir(&films).unwrap();
    let catalog = on_disk(dir.path());
    assert!(has_statement(&catalog, "live"), "the repository beside it");
    let Some(why) = catalog.unavailable("films") else {
        panic!("an empty folder opened as a repository");
    };
    assert!(
        why.contains(&films.display().to_string()) && why.contains("empty"),
        "{why}"
    );
    assert_eq!(
        std::fs::read_dir(&films).unwrap().count(),
        0,
        "written into the empty folder"
    );
    catalog.delete("films").unwrap();
    assert!(
        catalog.unavailable("films").is_none(),
        "listed after its DELETE"
    );
    assert!(
        std::fs::symlink_metadata(&films).is_err(),
        "the folder left"
    );
}
