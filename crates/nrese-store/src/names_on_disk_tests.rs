//! Names on disk, through the catalogue and the store's open: what a start shows stays, a mark
//! speaks only of its own spelling, a request's store is found by the path it was opened by,
//! nothing is moved that another program holds open, and the library opens no store whose
//! removal waits.

use std::path::Path;

use crate::catalog::{Catalog, RepositorySettings};

/// The id the tests make.
const ID: &str = "made";

fn on_disk(dir: &Path) -> Catalog {
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
    Catalog::open(
        store,
        nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
    )
    .unwrap()
}

/// A data directory with repository [`ID`] in it, no catalogue open.
fn with_a_repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    on_disk(dir.path())
        .create(ID, RepositorySettings::default())
        .unwrap();
    dir
}

/// Spec: a store's open syncs its own folder before anything is served from it, so
/// that a file renamed into it that the open reads (`namespaces.json`, `repository.json`) and a
/// cut-off change never made durable is durable before a start shows it. Here the open of a
/// store that changes nothing.
#[test]
fn an_open_syncs_the_stores_folder() {
    let dir = tempfile::tempdir().unwrap();
    drop(crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap());
    let synced = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = std::rc::Rc::clone(&synced);
    nrese_engine::fault_points::inspect_failed_dir_sync(dir.path(), 0, move || seen.set(true));
    let opened = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path()));
    assert!(
        opened.is_ok(),
        "a failed sync refused the open: {:?}",
        opened.err()
    );
    assert!(synced.get(), "the open didn't sync its store's folder");
}

/// Spec: a removal mark speaks only of the folder spelled exactly like it. `made`
/// beside a leftover mark of `Made`: where the volume tells the two apart, `made` is served and
/// the mark cleared, as before, and beside a folder `Made` of its own the mark finishes that one's
/// removal; where it folds case (`Made` is found by its path), the mark may
/// mean `made`: held and listed, nothing moved or cleared.
#[test]
fn a_mark_of_another_spelling_deletes_no_folder() {
    let dir = with_a_repository();
    let root = dir.path().join("repositories");
    let mark = crate::removal::mark_path(&root, "Made");
    std::fs::File::create(&mark).unwrap();
    let folds = crate::removal::present(&root.join("Made")).unwrap();
    let catalog = on_disk(dir.path());
    let settings = root.join(ID).join(crate::catalog::SETTINGS_FILE);
    match folds {
        true => {
            let listed = catalog.unavailable(ID).unwrap_or_default();
            assert!(
                catalog.get(ID).is_none(),
                "served beside a mark that may mean it"
            );
            assert!(listed.contains("another spelling"), "listed as {listed:?}");
            assert!(
                settings.exists() && mark.exists(),
                "something moved or cleared"
            );
        }
        false => {
            assert!(
                catalog.get(ID).is_some(),
                "not served: {:?}",
                catalog.unavailable(ID)
            );
            assert!(
                !mark.exists(),
                "the mark of a folder that isn't there stayed"
            );
            // Both spellings listed, each a folder: the mark is `Made`'s own, whose removal
            // finishes, and `made` is served.
            let dir = with_a_repository();
            let root = dir.path().join("repositories");
            on_disk(dir.path())
                .create("other", RepositorySettings::default())
                .unwrap();
            std::fs::rename(root.join("other"), root.join("Made")).unwrap();
            let mark = crate::removal::mark_path(&root, "Made");
            std::fs::File::create(&mark).unwrap();
            // `Made` held by another program: its removal waits, whichever folder is listed first.
            let mut other = held_by_another_process(&root.join("Made"));
            let catalog = on_disk(dir.path());
            assert!(
                catalog.get(ID).is_some(),
                "beside a folder of the mark's own spelling, not served: {:?}",
                catalog.unavailable(ID)
            );
            drop((catalog, other.stdin.take()));
            assert!(other.wait().unwrap().success(), "the other process");
            drop(on_disk(dir.path()));
            let finished = !root.join("Made").exists() && !mark.exists();
            assert!(finished, "the removal of Made not finished");
        }
    }
}

/// Spec: a repository whose folder is a link is asked for by the path it was opened
/// by, too: removed while a request holds its store, its id isn't created again until that
/// request lets go, so that no late write reaches the new one; in another case neither, as ids
/// are reserved without regard to case.
#[cfg(unix)]
#[test]
fn a_linked_repository_still_held_isnt_created_again() {
    use crate::catalog::{CatalogError, Removal};
    let dir = with_a_repository();
    let elsewhere = tempfile::tempdir().unwrap();
    let (folder, target) = (
        dir.path().join("repositories").join(ID),
        elsewhere.path().join(ID),
    );
    std::fs::rename(&folder, &target).unwrap();
    std::os::unix::fs::symlink(&target, &folder).unwrap();
    let catalog = on_disk(dir.path());
    let held = std::sync::Arc::clone(catalog.get(ID).unwrap().pipeline.read().store());
    let removed = catalog.delete(ID).unwrap();
    assert_eq!(removed, Removal::Reclaimed, "the set-up");
    let created = [ID, "MADE"].map(|id| catalog.create(id, RepositorySettings::default()));
    drop(held);
    for created in created {
        assert!(
            matches!(&created, Err(CatalogError::Conflict(why)) if why.contains("still being removed")),
            "created while a request holds the old store: {created:?}"
        );
    }
}

/// The variable that makes [`a_store_held_elsewhere`] act: the store's folder and the file it
/// makes once it holds the store's lock.
const LOCK_CHILD: &str = "NRESE_STORE_LOCK_CHILD";

/// In the child of [`held_by_another_process`]: holds the lock of the store it
/// is given, as another program with the store open would, says so by a file, and lets go when
/// its input ends. In a test run (no variable) it does nothing.
#[test]
fn a_store_held_elsewhere() {
    let Ok(spec) = std::env::var(LOCK_CHILD) else {
        return;
    };
    let (store, held) = spec.split_once('\t').unwrap();
    let lock = nrese_engine::StoreLock::acquire(Path::new(store)).unwrap();
    std::fs::write(held, "").unwrap();
    let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
    drop(lock);
    std::process::exit(0);
}

/// Another process that holds the store in `folder` ([`a_store_held_elsewhere`]), once it does;
/// it lets go when its input is closed.
fn held_by_another_process(folder: &Path) -> std::process::Child {
    let signs = tempfile::tempdir().unwrap();
    let held = signs.path().join("held");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "names_on_disk_tests::a_store_held_elsewhere",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            LOCK_CHILD,
            format!("{}\t{}", folder.display(), held.display()),
        )
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !held.exists() {
        let ended = child.try_wait().unwrap();
        assert!(
            ended.is_none() && std::time::Instant::now() < until,
            "the set-up: the other process holds the store ({ended:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child
}

/// Spec: nothing is moved that another program is seen to have open. While
/// another process holds a repository's store, a `DELETE` and the start after it leave its folder
/// where it is and say why; once it lets go, the next start finishes the removal.
#[test]
fn a_store_another_process_holds_isnt_moved() {
    let dir = with_a_repository();
    let folder = dir.path().join("repositories").join(ID);
    let mut child = held_by_another_process(&folder);
    let mut wrong = Vec::new();
    let settings = folder.join(crate::catalog::SETTINGS_FILE);
    for when in ["the DELETE", "the start after it"] {
        let catalog = on_disk(dir.path());
        if when == "the DELETE" {
            let _ = catalog.delete(ID);
        }
        let listed = catalog.unavailable(ID).unwrap_or_default();
        if !settings.exists() || !listed.contains("another program") {
            wrong.push(format!(
                "{when}: its folder there {}, listed as {listed:?}",
                settings.exists()
            ));
        }
    }
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    let catalog = on_disk(dir.path());
    if folder.exists() || catalog.unavailable(ID).is_some() {
        wrong.push(format!("once it let go: {:?}", catalog.unavailable(ID)));
    }
    assert!(status.success(), "the other process: {status}");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the library doesn't open a store whose removal waits (its mark
/// beside its folder): it would take writes that the next start deletes; nor
/// by a link to it from another folder, nor is an image restored there. A
/// folder whose name is too long for a mark opens.
#[test]
fn a_store_whose_removal_waits_isnt_opened() {
    let (dir, backup) = (with_a_repository(), tempfile::tempdir().unwrap());
    let store = std::sync::Arc::clone(on_disk(dir.path()).get(ID).unwrap().pipeline.read().store());
    store.backup_image(backup.path()).unwrap();
    drop(store);
    let root = dir.path().join("repositories");
    std::fs::File::create(crate::removal::mark_path(&root, ID)).unwrap();
    #[cfg(unix)] // On Windows a store's path this long fails before any mark, as it did before.
    if let Err(error) =
        crate::StoreService::new(crate::StoreConfig::on_disk(root.join("a".repeat(250))))
    {
        panic!("a name too long for a mark: {error}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join(ID), dir.path().join("link")).unwrap();
    for path in [root.join(ID), dir.path().join("link")]
        .into_iter()
        .filter(|p| p.exists())
    {
        match crate::StoreService::new(crate::StoreConfig::on_disk(path.clone())) {
            Err(error) => assert!(error.to_string().contains("~deleted-made"), "{error}"),
            Ok(_) => panic!("opened beside its removal's mark by {}", path.display()),
        }
        let restored = crate::restore_image(backup.path(), &path).map_err(|e| e.to_string());
        assert!(
            restored.is_err_and(|e| e.contains("~deleted-made")),
            "{path:?}"
        );
    }
}
