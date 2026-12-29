//! A repository's creation on disk, through the catalogue: after every stop and every failure
//! a start finds either no such repository or the whole one, with the settings asked for.

use std::path::Path;

use super::creation::Step;
use super::creation::tests::{arm, folder_lock_failing};
use crate::catalog::{Catalog, CatalogError, Removal, RepositorySettings};

/// The id the tests create.
const ID: &str = "made";
/// The title the settings ask for: a start that shows it shows the settings.
const TITLE: &str = "made by a test";

fn on_disk(dir: &Path) -> Catalog {
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
    Catalog::open(
        store,
        nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default()),
    )
    .unwrap()
}

fn settings() -> RepositorySettings {
    RepositorySettings {
        title: Some(TITLE.to_owned()),
        reasoning: Some("owl2-rl".to_owned()),
        ..RepositorySettings::default()
    }
}

/// What a start of the server in `dir` shows of repository `id`.
#[derive(Debug, PartialEq, Eq)]
enum Shown {
    None,
    /// The whole repository, with the title its settings ask for.
    Whole,
    /// Anything else, as told.
    Other(String),
}

fn after_a_start(dir: &Path, id: &str) -> Shown {
    let catalog = on_disk(dir);
    match (catalog.get(id), catalog.unavailable(id)) {
        (None, None) => Shown::None,
        (Some(repository), None) => match &*repository.settings.read() {
            served if *served == settings() => Shown::Whole,
            served => Shown::Other(format!("served with the settings {served:?}")),
        },
        (_, Some(why)) => Shown::Other(format!("unavailable: {why}")),
    }
}

/// Spec (`Catalog::create`): a creation whose settings can't be written fails, and the next
/// start finds no such repository: not one without its settings.
#[test]
fn a_creation_whose_settings_cant_be_written_leaves_none() {
    let dir = tempfile::tempdir().unwrap();
    {
        let catalog = on_disk(dir.path());
        crate::metadata::tests::at_write_of(crate::catalog::SETTINGS_FILE, || {
            Err(std::io::Error::other("the disk is full (a test's)"))
        });
        let created = catalog.create(ID, settings());
        assert!(
            created.is_err(),
            "the set-up: the creation fails: {created:?}"
        );
    }
    assert_eq!(after_a_start(dir.path(), ID), Shown::None);
}

/// The variable that makes [`a_stopped_creation`] act: the data directory and the step.
const STOP_CHILD: &str = "NRESE_CREATION_STOP_CHILD";
/// How the child ends where it stops.
const STOPPED: i32 = 7;

/// In the child of [`stopped_at`]: creates the repository in the data directory it is given
/// and stops, unwinding nothing, as by a crash, at the step it is given. Ends 4 where the step
/// isn't reached. In a test run (no variable) it does nothing.
#[test]
fn a_stopped_creation() {
    let Ok(spec) = std::env::var(STOP_CHILD) else {
        return;
    };
    let (dir, step) = spec.split_once('\t').unwrap();
    let catalog = on_disk(Path::new(dir));
    arm_stop(step);
    let created = catalog.create(ID, settings());
    eprintln!("the creation ended: {created:?}");
    std::process::exit(4);
}

/// Arms the stop named `step` on this thread.
fn arm_stop(step: &str) {
    match step {
        "settings" => crate::metadata::tests::at_write_of(crate::catalog::SETTINGS_FILE, || {
            std::process::exit(STOPPED)
        }),
        "renamed" => arm(Step::Renamed, || std::process::exit(STOPPED)),
        "synced" => arm(Step::Synced, || std::process::exit(STOPPED)),
        other => panic!("no stop {other}"),
    }
}

/// Runs a creation in the data directory `dir` in a child process of this test binary, which
/// stops at `step` ([`a_stopped_creation`]).
fn stopped_at(dir: &Path, step: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "catalog::creation_tests::a_stopped_creation",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(STOP_CHILD, format!("{}\t{step}", dir.display()))
        .status()
        .unwrap();
    assert_eq!(
        status.code(),
        Some(STOPPED),
        "the set-up: the creation stops at {step}: {status}"
    );
}

/// Spec (`Catalog::create`): a creation stopped, as by a crash, while its settings are written
/// leaves nothing the next start finds: not a repository without its settings.
#[test]
fn a_creation_stopped_while_its_settings_are_written_leaves_none() {
    let dir = tempfile::tempdir().unwrap();
    drop(on_disk(dir.path()));
    stopped_at(dir.path(), "settings");
    assert_eq!(after_a_start(dir.path(), ID), Shown::None);
}

/// Spec (`Catalog::create`, the process's memory limit): a creation stopped at the process's
/// memory limit is told as that stop, and the next start finds no such repository. Guard: the
/// earlier code cleaned up after itself here.
#[test]
fn a_creation_stopped_at_the_memory_limit_leaves_none() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    {
        let store = crate::StoreService::new(crate::StoreConfig {
            process_memory_bytes: crate::ProcessMemory::Bytes(1),
            ..crate::StoreConfig::on_disk(dir.path())
        })
        .unwrap();
        let reasoner = nrese_reasoner::ReasonerService::new(Default::default());
        let catalog = Catalog::open(store, reasoner).unwrap();
        let created = catalog.create(ID, settings());
        assert!(
            matches!(created, Err(CatalogError::MemoryStopped { .. })),
            "the set-up: stopped at the limit, and told so: {created:?}"
        );
    }
    assert_eq!(after_a_start(dir.path(), ID), Shown::None);
}

/// Spec (`Catalog::create`): a folder of the id, an empty one too, is no repository of the
/// catalogue: the creation is refused, and the folder stays as it was. Guard: so it was.
#[test]
fn an_empty_folder_of_the_id_refuses_the_creation() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    let folder = dir.path().join("repositories").join(ID);
    std::fs::create_dir_all(&folder).unwrap();
    let created = catalog.create(ID, settings());
    assert!(
        matches!(created, Err(CatalogError::Conflict(_))),
        "an empty folder of the id: {created:?}"
    );
    assert_eq!(
        std::fs::read_dir(&folder).unwrap().count(),
        0,
        "the folder changed"
    );
}

/// Spec (`Catalog::create`): a repository removed and created again under its id, `new` and `5`
/// alike, is whole after a start, with the new settings and without what the old one held.
/// Guard: the staging name of one creation is no removal's trash name.
#[test]
fn a_repository_removed_and_created_again_is_whole() {
    for id in ["new", "5"] {
        let dir = tempfile::tempdir().unwrap();
        {
            let catalog = on_disk(dir.path());
            let old = RepositorySettings {
                title: Some("the old one".to_owned()),
                ..RepositorySettings::default()
            };
            catalog.create(id, old).unwrap();
            let pipeline = std::sync::Arc::clone(&*catalog.get(id).unwrap().pipeline.read());
            pipeline
                .apply(
                    crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(
                        "INSERT DATA { <http://example.org/a> <http://example.org/p> <http://example.org/b> }",
                    )),
                    &crate::Requester::all(),
                    &crate::MutationTicket::new(),
                )
                .expect("acknowledged");
            drop(pipeline);
            assert_eq!(
                catalog.delete(id).unwrap(),
                Removal::Reclaimed,
                "{id}: removed"
            );
            catalog.create(id, settings()).unwrap();
        }
        assert_eq!(after_a_start(dir.path(), id), Shown::Whole, "{id}");
        let catalog = on_disk(dir.path());
        let store = std::sync::Arc::clone(catalog.get(id).unwrap().pipeline.read().store());
        let answer = store
            .execute_query_str("ASK { <http://example.org/a> ?p ?o }")
            .unwrap();
        let answer = String::from_utf8(answer.payload).unwrap();
        assert!(
            answer.contains("false"),
            "{id}: the old one's statement: {answer}"
        );
    }
}

/// Spec (`Catalog::open`): two data directories whose folder of repositories is one (a link)
/// aren't served twice: the second is refused, saying that another server uses the folder, and
/// what the first made there stays.
#[cfg(unix)]
#[test]
fn a_folder_of_repositories_shared_by_two_data_directories_is_served_once() {
    let [first, second] = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let catalog = on_disk(first.path());
    catalog.create(ID, settings()).unwrap();
    std::os::unix::fs::symlink(
        first.path().join("repositories"),
        second.path().join("repositories"),
    )
    .unwrap();
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(second.path())).unwrap();
    let reasoner = nrese_reasoner::ReasonerService::new(Default::default());
    let opened = Catalog::open(store, reasoner);
    match opened {
        Err(error) => assert!(
            error
                .to_string()
                .contains("another server uses this folder"),
            "refused, but not said why: {error}"
        ),
        Ok(_) => panic!("a second server serves the folder of repositories"),
    }
    let served = catalog
        .get(ID)
        .map(|repository| repository.settings.read().clone());
    assert_eq!(served, Some(settings()), "the first one's repository");
    drop(catalog);
    assert_eq!(after_a_start(first.path(), ID), Shown::Whole);
}

/// A start of the catalogue in `dir` whose lock on the folder of repositories fails, as on a
/// full disk, where no `~lock` could be made.
fn unlocked(dir: &Path) -> Catalog {
    folder_lock_failing(true);
    let catalog = on_disk(dir);
    folder_lock_failing(false);
    catalog
}

/// Spec (`Catalog::open`): a folder of repositories whose lock can't be taken at the start (a
/// full disk, where no `~lock` could be made) doesn't stop the start: its repositories are
/// served as before and nothing in it is cleared. Until a restart a creation is refused, saying
/// why, even once the lock could be taken; a `DELETE` works, since no `~lock` is there. After a
/// restart the creation works.
#[test]
fn a_folder_of_repositories_that_cant_be_locked_is_served_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let made = on_disk(dir.path());
    for id in [ID, "gone"] {
        made.create(id, settings()).unwrap();
    }
    drop(made);
    let root = dir.path().join("repositories");
    std::fs::remove_file(root.join(super::creation::FOLDER_LOCK)).unwrap();
    let trash = root.join(format!("{}old-0", crate::removal::TRASH));
    std::fs::create_dir(&trash).unwrap();
    std::fs::write(trash.join("file"), "of a removed repository").unwrap();
    let catalog = unlocked(dir.path());
    let served = catalog
        .get(ID)
        .map(|repository| repository.settings.read().clone());
    assert_eq!(served, Some(settings()), "its repository served");
    assert!(trash.exists(), "a trash folder deleted without the lock");
    // The lock could be taken now: this catalogue doesn't take it.
    match catalog.create("other", settings()) {
        Err(CatalogError::Conflict(why)) => assert!(
            why.contains("~lock can't be taken")
                && why.contains("a test's")
                && why.contains("Restart"),
            "refused, but not said why: {why}"
        ),
        other => panic!("not refused: {other:?}"),
    }
    assert!(
        !root.join("other").exists(),
        "a refused creation left its folder"
    );
    assert_eq!(catalog.delete("gone").unwrap(), Removal::Reclaimed);
    assert!(
        !root.join("gone").exists(),
        "the removed one's folder stayed"
    );
    drop(catalog);
    on_disk(dir.path()).create("other", settings()).unwrap();
    assert_eq!(after_a_start(dir.path(), "other"), Shown::Whole);
}

/// Spec (`Catalog::delete`): where the start couldn't lock the folder of repositories and a
/// `~lock` is there, who uses the folder can't be told: a `DELETE` is refused, saying so, and
/// the repository's folder stays as it was.
#[test]
fn a_delete_beside_a_lock_the_start_couldnt_take_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    on_disk(dir.path()).create(ID, settings()).unwrap();
    let root = dir.path().join("repositories");
    assert!(
        root.join(super::creation::FOLDER_LOCK).exists(),
        "the set-up: a ~lock there"
    );
    let catalog = unlocked(dir.path());
    let removed = catalog.delete(ID);
    assert!(
        matches!(&removed, Err(CatalogError::Conflict(why)) if why.contains("can't be told")),
        "{removed:?}"
    );
    assert!(catalog.get(ID).is_some(), "taken out of service");
    assert!(
        !crate::removal::mark_path(&root, ID).exists(),
        "its removal decided"
    );
    drop(catalog);
    assert_eq!(after_a_start(dir.path(), ID), Shown::Whole);
}

/// Spec (`Catalog::create`): a folder that comes at the repository's name while it is made under
/// its staging name isn't renamed over: the creation is refused, the folder stays as it was,
/// and nothing of the creation is left.
#[test]
fn a_folder_made_at_its_name_before_the_rename_refuses_the_creation() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    let root = dir.path().join("repositories");
    let folder = root.join(ID);
    let made = folder.clone();
    arm(Step::Rename, move || {
        std::fs::create_dir(&made).unwrap();
        Ok(())
    });
    let created = catalog.create(ID, settings());
    assert!(
        matches!(&created, Err(CatalogError::Conflict(why)) if why.contains("exists already")),
        "{created:?}"
    );
    assert_eq!(
        std::fs::read_dir(&folder).unwrap().count(),
        0,
        "the folder changed"
    );
    let staged = root.join(format!("{}~{ID}", crate::removal::TRASH));
    assert!(!staged.exists(), "its staging folder stayed");
    assert!(
        catalog.get(ID).is_none() && catalog.unavailable(ID).is_none(),
        "listed"
    );
}

/// The failure a test's step stands for.
fn failed() -> Result<(), CatalogError> {
    Err(CatalogError::Store("failed (a test's)".to_owned()))
}

/// A creation of [`ID`] in `catalog` with a fault at `step`: after the rename the folder's
/// sync fails itself, at the open under its own name a test's step; syncs work again after it.
fn created_with_fault(catalog: &Catalog, step: Step) -> Result<(), CatalogError> {
    match step {
        Step::Renamed => arm(step, || {
            crate::metadata::tests::FAIL_DIR_SYNC.set(true);
            Ok(())
        }),
        step => arm(step, failed),
    }
    let created = catalog.create(ID, settings());
    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
    created
}

/// Spec (`Catalog::create`): a creation whose rename fails leaves nothing visible: it is told as
/// one that created nothing, nothing is left under its staging name, and the next start finds
/// no such repository.
#[test]
fn a_creation_whose_rename_fails_leaves_none() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repositories");
    {
        let catalog = on_disk(dir.path());
        arm(Step::Rename, failed);
        let created = catalog.create(ID, settings());
        let told = |why: &str| why.contains("'made' was not created") && why.contains("a test's");
        assert!(
            matches!(&created, Err(CatalogError::Store(why)) if told(why)),
            "the rename's failure told as one that created nothing: {created:?}"
        );
        assert!(catalog.unavailable(ID).is_none(), "listed");
    }
    assert!(!root.join(ID).exists(), "a folder of its name");
    let staged = root.join(format!("{}~{ID}", crate::removal::TRASH));
    assert!(!staged.exists(), "its staging folder stayed");
    assert_eq!(after_a_start(dir.path(), ID), Shown::None);
}

/// Spec (`Catalog::create`): from its rename on, a creation is never taken back. Where the sync
/// after the rename fails, it isn't known whether it was created; where its open under its own
/// name fails, it is created and can't be opened now. Either way it is listed as unavailable,
/// saying what the next start does, and its id stays taken; the next start opens it whole. A
/// DELETE removes it, and a creation of the id after that is whole.
#[test]
fn a_creation_that_fails_after_its_rename_is_listed_and_whole_after_a_start() {
    let mut wrong = Vec::new();
    for (what, step, told) in [
        (
            "the sync after its rename",
            Step::Renamed,
            "isn't known whether",
        ),
        (
            "its open",
            Step::Synced,
            "is created, but it can't be opened now",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        {
            let catalog = on_disk(dir.path());
            let created = created_with_fault(&catalog, step);
            let kind = match (step, &created) {
                (Step::Renamed, Err(CatalogError::Unsettled(why))) => why.contains(told),
                (Step::Synced, Err(CatalogError::Store(why))) => why.contains(told),
                _ => false,
            };
            if !kind {
                wrong.push(format!("{what}: told {created:?}"));
            }
            let listed = catalog.unavailable(ID).unwrap_or_default();
            if !listed.contains(told) || !listed.contains("The next start opens it") {
                wrong.push(format!("{what}: listed as {listed:?}"));
            }
            let again = catalog.create(ID, settings());
            if !matches!(again, Err(CatalogError::Conflict(_))) {
                wrong.push(format!("{what}: created again: {again:?}"));
            }
        }
        let shown = after_a_start(dir.path(), ID);
        if shown != Shown::Whole {
            wrong.push(format!("{what}: after a start {shown:?}"));
        }
        let dir = tempfile::tempdir().unwrap();
        {
            let catalog = on_disk(dir.path());
            let _ = created_with_fault(&catalog, step);
            let removed = catalog.delete(ID);
            let made = catalog.create(ID, settings());
            if removed.is_err() || made.is_err() {
                wrong.push(format!("{what}: removed {removed:?}, made again {made:?}"));
            }
        }
        let shown = after_a_start(dir.path(), ID);
        if shown != Shown::Whole {
            wrong.push(format!(
                "{what}: removed, made again, after a start {shown:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (`Catalog::create`): a creation stopped, as by a crash, right after its rename or right
/// after the sync after it: the next start finds the whole repository.
#[test]
fn a_creation_stopped_after_its_rename_is_whole_after_a_start() {
    for step in ["renamed", "synced"] {
        let dir = tempfile::tempdir().unwrap();
        drop(on_disk(dir.path()));
        stopped_at(dir.path(), step);
        assert_eq!(after_a_start(dir.path(), ID), Shown::Whole, "{step}");
    }
}

/// Spec (`Catalog::create`): what an earlier try left under the staging name goes before a
/// creation of the id: the creation works, and the repository holds nothing of it.
#[test]
fn a_leftover_staging_folder_goes_before_the_creation() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = on_disk(dir.path());
    let root = dir.path().join("repositories");
    let staged = root.join(format!("{}~{ID}", crate::removal::TRASH));
    std::fs::create_dir_all(staged.join("wal")).unwrap();
    std::fs::write(staged.join("left.txt"), "of an earlier try").unwrap();
    let earlier = r#"{"title": "an earlier try"}"#;
    std::fs::write(staged.join(crate::catalog::SETTINGS_FILE), earlier).unwrap();
    catalog.create(ID, settings()).unwrap();
    assert!(!staged.exists(), "the leftover stayed");
    assert!(
        !root.join(ID).join("left.txt").exists(),
        "the leftover's file came along"
    );
    drop(catalog);
    assert_eq!(after_a_start(dir.path(), ID), Shown::Whole);
}

/// Spec (`Catalog::open`): a removal decided but not finished (its mark beside its folder) is
/// finished only by a start that holds the folder's lock: without it the folder stays and is
/// listed as unavailable, saying so; with it the repository is gone.
#[test]
fn a_removal_is_finished_only_under_the_folder_lock() {
    let dir = tempfile::tempdir().unwrap();
    on_disk(dir.path()).create(ID, settings()).unwrap();
    let root = dir.path().join("repositories");
    std::fs::File::create(crate::removal::mark_path(&root, ID)).unwrap();
    let catalog = unlocked(dir.path());
    let listed = catalog.unavailable(ID).unwrap_or_default();
    assert!(
        listed.contains("finished at a start that can lock the folder"),
        "listed as {listed:?}"
    );
    let settings_file = root.join(ID).join(crate::catalog::SETTINGS_FILE);
    assert!(settings_file.exists(), "its folder moved without the lock");
    drop(catalog);
    let catalog = on_disk(dir.path());
    assert!(catalog.get(ID).is_none() && catalog.unavailable(ID).is_none());
    assert!(!root.join(ID).exists(), "its folder stayed under the lock");
}

/// The variable that makes [`a_folder_lock_held_elsewhere`] act: the folder of repositories
/// and the file it makes once it holds the lock there.
const LOCK_CHILD: &str = "NRESE_FOLDER_LOCK_CHILD";

/// In the child of [`a_folder_of_repositories_locked_by_another_process_isnt_served`]: holds
/// the lock on the folder it is given, as another server would, says so by a file, and lets go
/// when its input ends. In a test run (no variable) it does nothing.
#[test]
fn a_folder_lock_held_elsewhere() {
    let Ok(spec) = std::env::var(LOCK_CHILD) else {
        return;
    };
    let (root, held) = spec.split_once('\t').unwrap();
    let lock = nrese_engine::StoreLock::acquire_file(Path::new(root), super::creation::FOLDER_LOCK);
    let lock = lock.unwrap();
    std::fs::write(held, "").unwrap();
    let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new());
    drop(lock);
    std::process::exit(0);
}

/// Spec (`Catalog::open`): the folder's lock holds between processes, not only within one: while
/// another process holds it, a start is refused, saying that another server uses the folder;
/// once it lets go, a start serves the folder.
#[test]
fn a_folder_of_repositories_locked_by_another_process_isnt_served() {
    let dir = tempfile::tempdir().unwrap();
    on_disk(dir.path()).create(ID, settings()).unwrap();
    let signs = tempfile::tempdir().unwrap();
    let held = signs.path().join("held");
    let root = dir.path().join("repositories");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "catalog::creation_tests::a_folder_lock_held_elsewhere",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            LOCK_CHILD,
            format!("{}\t{}", root.display(), held.display()),
        )
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !held.exists() {
        let ended = child.try_wait().unwrap();
        assert!(
            ended.is_none() && std::time::Instant::now() < until,
            "the set-up: the other process holds the lock ({ended:?})"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap();
    let reasoner = nrese_reasoner::ReasonerService::new(Default::default());
    let told = match Catalog::open(store, reasoner) {
        Err(error) => error.to_string(),
        Ok(_) => "served".to_owned(),
    };
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(told.contains("another server uses this folder"), "{told}");
    assert!(status.success(), "the other process: {status}");
    assert_eq!(after_a_start(dir.path(), ID), Shown::Whole);
}
