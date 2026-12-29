//! A repository's creation on disk ([`Catalog::create`]), under the lock on the folder of
//! repositories: made whole under a staging name, then given its name by one rename.

use std::path::{Path, PathBuf};

use super::{Catalog, CatalogError, Removal, RepositorySettings, SETTINGS_FILE, write_settings};
use crate::removal::{self, Mark, TRASH};

/// The file in `repositories/` that one server at a time holds locked, as each store holds its
/// `LOCK`: two data directories whose `repositories/` is one folder (a link) aren't served
/// twice. A leftover file means nothing; no repository's name holds a `~`.
pub(super) const FOLDER_LOCK: &str = "~lock";

/// The lock on the folder of repositories, as the catalogue holds it from its start.
#[derive(Default)]
pub(super) enum Folder {
    /// No folder at the start (or none on disk), so the start lists none: the first creation
    /// makes it and locks it.
    #[default]
    None,
    Locked {
        _lock: nrese_engine::StoreLock,
    },
    /// The start couldn't take the lock, with why: this catalogue never takes it later, for
    /// what it listed may be old by then. It creates nothing, and removes a repository only
    /// while no lock file is there, as on a full disk where none could be made.
    Unlocked(String),
}

impl Folder {
    /// The lock a start takes on the folder of repositories `root`, before it lists it: none
    /// where nothing is there; refused where another server holds it. Where it can't be told
    /// whether anything is there, as with a folder that is: the listing refuses what it can't
    /// read.
    pub(super) fn at_start(root: Option<&Path>) -> Result<Self, CatalogError> {
        let Some(root) = root.filter(|root| !matches!(removal::present(root), Ok(false))) else {
            return Ok(Self::None);
        };
        match lock_folder(root) {
            Ok(lock) => Ok(Self::Locked { _lock: lock }),
            Err(Unlocked { held: true, why }) => Err(CatalogError::Store(why)),
            Err(Unlocked { why, .. }) => {
                tracing::warn!(error = %why, "folder of repositories not locked: no old trash deleted, no removal finished and no removal mark beside no directory cleared at this start, and no repository created until a restart");
                Ok(Self::Unlocked(why))
            }
        }
    }
}

/// Why the folder of repositories isn't locked ([`lock_folder`]).
struct Unlocked {
    /// Another server holds it; else the lock couldn't be taken (a full disk, a folder this
    /// server may read but not write).
    held: bool,
    why: String,
}

/// Locks the folder of repositories `root` ([`FOLDER_LOCK`]), or says why not.
fn lock_folder(root: &std::path::Path) -> Result<nrese_engine::StoreLock, Unlocked> {
    #[cfg(test)]
    let fails = tests::folder_lock_fails();
    #[cfg(not(test))]
    let fails: Option<std::io::Error> = None;
    let taken = match fails {
        Some(error) => Err(error.into()),
        None => nrese_engine::StoreLock::acquire_file(root, FOLDER_LOCK),
    };
    taken.map_err(|error| match error {
        nrese_engine::EngineError::Locked(_) => Unlocked {
            held: true,
            why: format!(
                "{}: another server uses this folder of repositories, or this one does a second time (it holds {FOLDER_LOCK} there). Repair: give each server's data directory a folder of repositories of its own, or stop the other server",
                root.display()
            ),
        },
        error => Unlocked {
            held: false,
            why: format!(
                "{}: its {FOLDER_LOCK} can't be taken ({error}). Repair: let the server's user write that folder, or free space on its disk",
                root.display()
            ),
        },
    })
}

/// Where a creation of `id` makes its repository before it is renamed to `id`: a name in
/// [`TRASH`], which every start deletes (as earlier versions' starts do), and with a `~`, which
/// no repository's name holds, so no removal's trash is called so.
fn staging_dir(root: &std::path::Path, id: &str) -> PathBuf {
    root.join(format!("{TRASH}~{id}"))
}

/// Deletes `staged`, a creation's folder under its staging name; none there is as good.
fn cleared(staged: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(staged) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Nothing at `dir`, the repository's own name: a directory there, an empty one too, is no
/// repository of the catalogue. Asked, not left to the rename: on Linux a rename replaces an
/// empty directory without a word (Windows refuses it).
fn free(dir: &Path) -> Result<(), CatalogError> {
    match removal::present(dir) {
        Ok(false) => Ok(()),
        Ok(true) => Err(CatalogError::Conflict(format!(
            "{} exists already and is no repository of the catalogue",
            dir.display()
        ))),
        Err(error) => Err(CatalogError::Store(format!("{}: {error}", dir.display()))),
    }
}

/// An error before the rename, told as one that created nothing (a store's own text may say
/// "published"); a stop for the process's memory as it is.
fn not_created(id: &str, error: CatalogError) -> CatalogError {
    match error {
        stopped @ CatalogError::MemoryStopped { .. } => stopped,
        error => CatalogError::Store(format!("repository '{id}' was not created: {error}")),
    }
}

/// The moments of a creation on disk at which a test's step runs ([`at_creation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The repository is whole under its staging name; its error is the rename's.
    Rename,
    /// Just after the rename, before the sync after it.
    Renamed,
    /// Just after that sync; its error is the open's under its own name.
    Synced,
}

/// A test's step at the moment `step` (which a test arms); nothing outside tests.
#[cfg(not(test))]
fn at_creation(_: Step) -> Result<(), CatalogError> {
    Ok(())
}
#[cfg(test)]
use tests::at_creation;

impl Catalog {
    /// Holds the lock on the folder of repositories `root` for a creation of `id` in it: taken
    /// now where the start found no folder; refused where another server holds it, or where
    /// the start couldn't take it.
    fn hold_folder(&self, root: &Path, id: &str) -> Result<(), CatalogError> {
        let mut folder = self.folder.lock();
        match &*folder {
            Folder::Locked { .. } => Ok(()),
            Folder::Unlocked(why) => Err(CatalogError::Conflict(format!(
                "repository '{id}' isn't created: this server couldn't lock the folder of repositories at its start ({why}). Restart the server once that is mended"
            ))),
            Folder::None => {
                let lock = lock_folder(root).map_err(|unlocked| {
                    CatalogError::Conflict(format!(
                        "repository '{id}' isn't created: {}",
                        unlocked.why
                    ))
                })?;
                *folder = Folder::Locked { _lock: lock };
                Ok(())
            }
        }
    }

    /// Whether repository `id` may be removed from the folder of repositories `root`: always
    /// where the start locked the folder or found none; where it couldn't lock it, only while
    /// no lock file is there (a full disk, where none could be made). With one, who uses the
    /// folder can't be told.
    pub(super) fn may_remove(&self, root: &Path, id: &str) -> Result<(), CatalogError> {
        let folder = self.folder.lock();
        let Folder::Unlocked(why) = &*folder else {
            return Ok(());
        };
        let file = root.join(FOLDER_LOCK);
        let there = match removal::present(&file) {
            Ok(false) => return Ok(()),
            Ok(true) => "is there now".to_owned(),
            Err(error) => format!("may be there ({error})"),
        };
        Err(CatalogError::Conflict(format!(
            "repository '{id}' isn't removed: {} {there}, so who uses the folder of repositories can't be told (this server couldn't lock it at its start: {why}). Restart the server once that is mended",
            file.display()
        )))
    }

    /// [`Catalog::create`] of `id` with `settings` in the folder of repositories `root`, from
    /// its checks on disk to the answer after the open under its own name.
    pub(super) fn create_on_disk(
        &self,
        root: &Path,
        id: &str,
        settings: RepositorySettings,
    ) -> Result<(), CatalogError> {
        let dir = root.join(id);
        // The directory is gone, its store not yet: the last request that holds it ends it.
        if matches!(removal::present(&dir), Ok(false)) && nrese_engine::StoreLock::held_here(&dir) {
            return Err(CatalogError::Conflict(format!(
                "repository '{id}' is still being removed (a request holds its store); try again later"
            )));
        }
        // An earlier removal of the id may have unlinked its tombstone without making that
        // durable, in this run or one before it (a restart doesn't make it durable): a crash
        // could bring it back, and the next start would reclaim the new repository. A sync
        // of the directory makes every such unlink durable, else nothing is created.
        // (A new directory holds no tombstone: its first sync is as good.)
        let synced =
            nrese_engine::place::create_dir_all(root).and_then(|()| crate::metadata::sync(root));
        if let Err(error) = synced {
            return Err(CatalogError::Store(format!(
                "{}: {error}; no repository is created until the directory can be synced (a removal's tombstone may not be durably gone)",
                root.display()
            )));
        }
        // A folder made now, which the start didn't find: locked before anything is made in it.
        self.hold_folder(root, id)?;
        // A removal whose files weren't deleted: done now, or the id stays taken. An earlier
        // version's mark beside no directory is cleared; what can't be read refuses.
        let conflict = |why: &str| Err(CatalogError::Conflict(format!("repository '{id}' {why}")));
        match removal::mark(root, id) {
            Ok(Mark::None) => {}
            Ok(Mark::Decided) if removal::reclaim(root, id) == Removal::Pending => {
                return conflict("is still being removed (its files are held); try again later");
            }
            Ok(Mark::Decided) => {}
            Ok(Mark::Foreign) => {
                return conflict(&format!(
                    "can't be created: {} is there and is no removal mark this version makes; stop the server, move it out of the folder, and start the server",
                    removal::mark_path(root, id).display()
                ));
            }
            Ok(Mark::Held) => {
                let mark = removal::held_path(root, id);
                let held = match removal::present(&dir) {
                    Ok(false) => crate::metadata::remove(&mark).err(),
                    Ok(true) => Some(std::io::Error::other("its directory is beside it")),
                    Err(error) => Some(error),
                };
                if let Some(error) = held {
                    return conflict(&format!(
                        "is held by {}, an earlier version's removal mark ({error}); stop the server, move it out of the folder, and start the server",
                        mark.display()
                    ));
                }
            }
            Err(error) => {
                return conflict(&format!(
                    "can't be created: its removal mark can't be read ({error})"
                ));
            }
        }
        // What an earlier try left under the staging name goes first; where it stays,
        // nothing has changed.
        let staged = staging_dir(root, id);
        if let Err(error) = cleared(&staged) {
            return conflict(&format!(
                "can't be created: {} is left of an earlier try and can't be deleted ({error}); try again later",
                staged.display()
            ));
        }
        free(&dir)?;
        // Nothing is visible before the rename: a failure is answered as it is, and what it
        // leaves under the staging name goes now, or with the next try or start. The name is
        // asked again just before: what came there meanwhile isn't renamed over.
        let renamed = (self.stage(&staged, &settings))
            .and_then(|()| at_creation(Step::Rename))
            .map_err(|error| not_created(id, error))
            .and_then(|()| free(&dir))
            .and_then(|()| {
                nrese_engine::place::rename(&staged, &dir).map_err(|error| {
                    let why = format!(
                        "{} couldn't be renamed to {}: {error}",
                        staged.display(),
                        dir.display()
                    );
                    not_created(id, CatalogError::Store(why))
                })
            });
        if let Err(error) = renamed {
            if let Err(left) = cleared(&staged) {
                tracing::warn!(dir = %staged.display(), error = %left, "a creation's staging folder not deleted; the next creation of the id or the next start deletes it");
            }
            return Err(error);
        }
        // From here the repository is there: nothing is deleted or renamed back. Listed as
        // unavailable where it can't be served, in memory: a start opens it if it can.
        let title = settings.title.clone();
        let unavailable = |why: String| {
            tracing::error!(repository = %id, error = %why, "repository unavailable");
            self.unavailable
                .write()
                .insert(id.to_owned(), (why, title.clone()));
        };
        let synced = at_creation(Step::Renamed)
            .map_err(|error| error.to_string())
            .and_then(|()| crate::metadata::sync(root).map_err(|e| e.to_string()));
        if let Err(error) = synced {
            let why = format!(
                "it isn't known whether repository '{id}' was created: {} couldn't be synced after its rename ({error}). The next start opens it if it is there",
                root.display()
            );
            unavailable(why.clone());
            return Err(CatalogError::Unsettled(why));
        }
        let opened = at_creation(Step::Synced).and_then(|()| self.start(id, settings));
        let repository = opened.map_err(|error| {
            let why = format!(
                "repository '{id}' is created, but it can't be opened now: {error}. The next start opens it if it can; DELETE removes it"
            );
            unavailable(why.clone());
            CatalogError::Store(why)
        })?;
        self.others.write().insert(id.to_owned(), repository);
        Ok(())
    }

    /// Makes repository `id` whole in `staged`, under a name no start opens: its settings, its
    /// store, and its inferences brought in line with its reasoning (as a pipeline's open does
    /// first, so that the open under its own name finds them current and a stop for the
    /// process's memory comes here). Everything is synced as it is written; the store is closed
    /// before this returns, so that nothing holds a path in `staged`. No pipeline is opened: it
    /// starts a thread of its own.
    fn stage(
        &self,
        staged: &std::path::Path,
        settings: &RepositorySettings,
    ) -> Result<(), CatalogError> {
        nrese_engine::place::create_dir(staged)
            .map_err(|error| CatalogError::Store(format!("{}: {error}", staged.display())))?;
        write_settings(&staged.join(SETTINGS_FILE), settings)?;
        let (store, reasoner) = self.store_in(staged.to_path_buf(), settings)?;
        store
            .settle_inferences(reasoner.config())
            .map_err(|error| CatalogError::of_store(&error))?;
        drop(store);
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::Step;

    /// A test's step at a moment of a creation ([`at_creation`]): its error is that moment's.
    type CreationStep = Box<dyn FnOnce() -> Result<(), super::CatalogError>>;

    thread_local! {
        /// The step a test runs at the next creation's moment of this kind, on this thread.
        static AT_CREATION: std::cell::RefCell<Option<(Step, CreationStep)>> =
            const { std::cell::RefCell::new(None) };
        /// Whether every lock of a folder of repositories on this thread fails, as on a full
        /// disk ([`super::lock_folder`]).
        static FOLDER_LOCK_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Lets every lock of a folder of repositories on this thread fail, or no longer.
    pub(crate) fn folder_lock_failing(fails: bool) {
        FOLDER_LOCK_FAILS.set(fails);
    }

    /// The error of a lock of a folder of repositories, where [`folder_lock_failing`] set one.
    pub(super) fn folder_lock_fails() -> Option<std::io::Error> {
        FOLDER_LOCK_FAILS
            .get()
            .then(|| std::io::Error::other("no space left on the disk (a test's)"))
    }

    /// Runs `run` once, on this thread, at the next creation's moment `step`.
    pub(crate) fn arm(step: Step, run: impl FnOnce() -> Result<(), super::CatalogError> + 'static) {
        AT_CREATION.set(Some((step, Box::new(run))));
    }

    /// The step [`arm`] set for `step`, run.
    pub(super) fn at_creation(step: Step) -> Result<(), super::CatalogError> {
        let armed = AT_CREATION.with_borrow_mut(|armed| match armed {
            Some((at, _)) if *at == step => armed.take(),
            _ => None,
        });
        armed.map_or(Ok(()), |(_, run)| run())
    }
}
