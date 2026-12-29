//! A repository's removal on disk: its mark beside the repositories, the reclaim of its
//! directory, and what a start or a creation decides from the marks.
//!
//! The decision is an empty plain file `~deleted-<id>`, made at its own name (never through
//! what is there) and the folder synced: empty, it needs no data block a full volume lacks, and
//! it is never half written. An earlier version's mark `~removed-<id>`, of any content, holds the
//! repository, neither opened nor deleted. A repository's own directory may be a link, followed
//! as before; nothing is written or removed through it by a mark.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::catalog::Removal;
use crate::metadata::WriteError;

const DELETED: &str = "~deleted-";
const REMOVED: &str = "~removed-";
/// What a repository's directory is renamed to while it is removed: a name no repository
/// can have, now or before (no `~`), so that the start never deletes one.
pub(crate) const TRASH: &str = "~trash-";

/// Repository `id`'s mark, the decision.
pub(crate) fn mark_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{DELETED}{id}"))
}

/// An earlier version's mark of `id`, which holds it.
pub(crate) fn held_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{REMOVED}{id}"))
}

/// The id a directory entry marks, decided or held, if it is a mark of a child of the folder:
/// never empty, `.` or `..` (the folder itself or its parent), before any path is joined, and
/// without `~` (no id has one: such a name is another mark's or trash). Over-long ids stay.
pub(crate) fn marked(name: &str) -> Option<&str> {
    (name
        .strip_prefix(DELETED)
        .or_else(|| name.strip_prefix(REMOVED)))
    .filter(|id| !id.contains('~') && !matches!(*id, "" | "." | ".."))
}

/// What a probe of `id`'s marks found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    None,
    /// The decision: an empty plain file at the mark's name.
    Decided,
    /// Anything else at the mark's name: no mark this version makes.
    Foreign,
    /// No decision, an earlier version's mark: held.
    Held,
}

/// Reads `id`'s marks by their paths, the entries themselves (a link is foreign): the mark's
/// name decides alone, else an earlier version's mark holds. An error is unknown, never absent.
pub(crate) fn mark(root: &Path, id: &str) -> std::io::Result<Mark> {
    match std::fs::symlink_metadata(mark_path(root, id)) {
        Ok(meta) if meta.is_file() && meta.len() == 0 => Ok(Mark::Decided),
        Ok(_) => Ok(Mark::Foreign),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(match present(&held_path(root, id))? {
                true => Mark::Held,
                false => Mark::None,
            })
        }
        Err(error) => Err(error),
    }
}

/// Makes `id`'s mark, or takes one already there as made (an earlier DELETE's, whose sync
/// failed), and syncs the folder: before the mark is there an error leaves everything as it
/// was; after it, or where that can't be read (`renamed`), the removal is decided but may not
/// survive a crash.
pub(crate) fn write_mark(root: &Path, id: &str) -> Result<(), WriteError> {
    let unmade = |error| WriteError {
        error,
        renamed: false,
    };
    let made = |error| WriteError {
        error,
        renamed: true,
    };
    crate::metadata::name(root).map_err(unmade)?;
    let created = std::fs::File::create_new(mark_path(root, id));
    #[cfg(test)]
    let created = tests::at_mark(created);
    // A file can be made and its open still refused: what is there decides, not the error.
    if let Err(error) = created
        && mark(root, id).map_err(made)? != Mark::Decided
    {
        return Err(unmade(error));
    }
    crate::metadata::sync(root).map_err(made)
}

/// Deletes marked repository `id`'s directory: moved aside, the move synced, its marks unlinked
/// (an entry at the mark's name that is no mark stays) and synced, then the trash deleted. A
/// failure keeps what is left, retried at each start, logged with why.
pub(crate) fn reclaim(root: &Path, id: &str) -> Removal {
    let dir = root.join(id);
    let trash = (0..)
        .map(|n| root.join(format!("{TRASH}{id}-{n}")))
        // The entry itself (a link, dangling too, takes its name); one that can't be read is
        // met by the move, and whatever lies at a trash name is the server's to delete.
        .find(|path| !matches!(present(path), Ok(true)))
        .expect("a free name");
    // Nothing is moved that another program is seen to have open.
    if nrese_engine::StoreLock::held_elsewhere(&dir) {
        tracing::warn!(repository = %id, "{}", unmovable(root, id));
        return Removal::Pending;
    }
    #[cfg(test)]
    tests::BEFORE_MOVE.with_borrow(|hook| {
        if let Some(hook) = hook {
            hook();
        }
    });
    let moved = match nrese_engine::place::rename(&dir, &trash) {
        Ok(()) => crate::metadata::sync(root).map(|()| true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            tracing::warn!(repository = %id, %error, "{}", unmovable(root, id));
            return Removal::Pending;
        }
    };
    let unmarked = moved.and_then(|moved| {
        if mark(root, id)? != Mark::Foreign {
            crate::metadata::remove(&mark_path(root, id))?;
        }
        crate::metadata::remove(&held_path(root, id)).map(|()| moved)
    });
    match unmarked {
        Ok(true) => match std::fs::remove_dir_all(&trash) {
            Ok(()) => Removal::Reclaimed,
            Err(error) => {
                tracing::warn!(dir = %trash.display(), %error, "removed repository's files not deleted yet; retried at each start");
                Removal::Pending
            }
        },
        Ok(false) => Removal::Reclaimed,
        // A creation of the id first syncs the folder, so a mark unlinked undurably can't
        // come back over a new repository.
        Err(error) => {
            tracing::warn!(repository = %id, %error, "removal not finished durably; retried at each start");
            Removal::Pending
        }
    }
}

/// Whether `path` is there, by itself (a link not followed). An error is unknown, not absent.
pub(crate) fn present(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Why removed repository `id`'s directory stays, and the steps by hand: the mark stays.
pub(crate) fn unmovable(root: &Path, id: &str) -> String {
    format!(
        "being removed, but its directory {0} couldn't be moved aside; retried at each start. If another program has its store open, end that program. If it's a mount point: stop the server, take the mount out, also from the configuration that makes it, move what you need out of the directory that was below it (the start deletes {0}), and start the server. Otherwise, if it lies on another volume: stop the server, delete {0}, and start the server. Leave the mark {1}: the start needs it to finish",
        root.join(id).display(),
        mark_path(root, id).display()
    )
}

/// Why a folder beside the removal mark `mark`, of another spelling of its name on a volume that
/// folds case, is held: the mark may mean it.
pub(crate) fn other_spelling(mark: &Path) -> String {
    format!(
        "held: {} lies beside it, a removal mark of another spelling, which this volume can't tell from its own: neither opened nor deleted. To keep the repository, stop the server, move that mark out of the folder, and start the server",
        mark.display()
    )
}

/// A held repository's last change and its mark's time, its store not opened, and "the change is
/// later than the mark" where it is (by the commit's own time: a close makes none). Times only,
/// which never decide anything. Called once a held id at a start: it reads a log file whole.
fn held_facts(root: &Path, id: &str) -> String {
    let micros = |t: SystemTime| {
        t.duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
    };
    let now = micros(SystemTime::now());
    let ago = |at: u64| format!("{:.1} h ago", now.saturating_sub(at) as f64 / 3.6e9);
    let made = std::fs::symlink_metadata(held_path(root, id)).and_then(|meta| meta.modified());
    let (commit, at) = match nrese_engine::last_commit(&root.join(id)) {
        Ok(Some((revision, Some(at)))) => (format!("revision {revision}, {}", ago(at)), at),
        Ok(Some((revision, None))) => (format!("revision {revision}, its time not kept"), 0),
        Ok(None) => ("none in its files".to_owned(), 0),
        Err(error) => (format!("can't be read ({error})"), 0),
    };
    let mark = match &made {
        Ok(made) => format!("made {}", ago(micros(*made))),
        Err(error) => format!("its time can't be read ({error})"),
    };
    let flag = match made.is_ok_and(|made| at > micros(made)) {
        true => ": the change is later than the mark",
        false => "",
    };
    format!("Its last change: {commit}; its mark: {mark}{flag}")
}

/// What a start does with id `id` ([`decide`]).
pub(crate) enum Decision {
    Open,
    Gone,
    /// Neither opened nor deleted, with why and what to do.
    Unavailable(String),
}

/// Decides id `id` by probing its marks and directory by path: open it, nothing (gone), or
/// list it unavailable. `synced`: the start's sync of the folder held, so that clearing a
/// mark without a directory can be made durable. `locked`: the start holds the folder's lock,
/// so that no other server makes or removes anything there meanwhile; without it no removal is
/// finished.
pub(crate) fn decide(root: &Path, id: &str, synced: bool, locked: bool) -> Decision {
    let mark_file = mark_path(root, id);
    let probed = mark(root, id).and_then(|mark| Ok((mark, present(&root.join(id))?)));
    match probed {
        Err(error) => Decision::Unavailable(format!(
            "its removal marks {} and {} or its directory can't be read ({error}); neither opened nor deleted until a start can read them. Repair: let the server's user read and search the folder of repositories, then start again",
            mark_file.display(),
            held_path(root, id).display()
        )),
        Ok((Mark::None, true)) => Decision::Open,
        Ok((Mark::None, false)) => Decision::Gone,
        Ok((Mark::Decided, true)) if !locked => Decision::Unavailable(format!(
            "being removed; finished at a start that can lock the folder of repositories {}: nothing is moved until then",
            root.display()
        )),
        // Moved aside, its trash or mark left for later, it is gone; else it stays listed.
        Ok((Mark::Decided, true)) => match reclaim(root, id) {
            Removal::Pending if present(&root.join(id)).unwrap_or(true) => {
                Decision::Unavailable(unmovable(root, id))
            }
            _ => Decision::Gone,
        },
        Ok((Mark::Foreign, true)) => Decision::Unavailable(format!(
            "{} lies beside it and is no removal mark this version makes (an empty file): neither opened nor deleted. Stop the server, move it out of the folder, and start the server",
            mark_file.display()
        )),
        Ok((Mark::Held, true)) => Decision::Unavailable(format!(
            "held: {0} lies beside it, an earlier version's removal mark, which this version doesn't act on: neither opened nor deleted. {1}. These are times only: a write can have ended during the removal, and clocks can differ. Check your own record of removals before you delete. If its removal was asked for, DELETE it again. To keep the repository, stop the server, move {0} out of the folder, and start the server",
            held_path(root, id).display(),
            held_facts(root, id)
        )),
        Ok((Mark::Foreign, false)) => {
            tracing::warn!(mark = %mark_file.display(), "no removal mark this version makes, beside no directory: left as it is");
            Decision::Gone
        }
        // No directory: cleared once that is durable. After the start's good sync any move
        // is durable, and trash alone is never opened.
        Ok((_, false)) => {
            if synced
                && let Err(error) = crate::metadata::remove(&mark_file)
                    .and_then(|()| crate::metadata::remove(&held_path(root, id)))
            {
                tracing::warn!(mark = %mark_file.display(), %error, "a removal mark beside no directory not cleared; retried at each start");
            }
            Decision::Gone
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    thread_local! {
        /// Runs just before a removal moves the directory aside: a test's look at what is open.
        pub(crate) static BEFORE_MOVE: std::cell::RefCell<Option<Box<dyn Fn()>>> =
            const { std::cell::RefCell::new(None) };
        /// Given what making a removal's mark gave, gives what the removal sees: a test's
        /// refused open, or its entry at the mark's name.
        pub(crate) static AT_MARK: std::cell::RefCell<Option<Box<MarkHook>>> =
            const { std::cell::RefCell::new(None) };
        /// Names of entries that a start's listing of the repositories' folder reads as an
        /// error in their place.
        pub(crate) static UNREADABLE: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// An entry of a start's listing, or an error in its place where [`UNREADABLE`] names it.
    pub(crate) fn listed(
        entry: std::io::Result<std::fs::DirEntry>,
    ) -> std::io::Result<std::fs::DirEntry> {
        let entry = entry?;
        let name = entry.file_name();
        let unreadable = UNREADABLE.with_borrow(|names| {
            names
                .iter()
                .any(|unreadable| name.to_str() == Some(unreadable))
        });
        match unreadable {
            true => Err(std::io::Error::other("a test's unreadable entry")),
            false => Ok(entry),
        }
    }

    pub(crate) type MarkHook =
        dyn Fn(std::io::Result<std::fs::File>) -> std::io::Result<std::fs::File>;

    /// What making the mark gave, through [`AT_MARK`] where a test set it.
    pub(super) fn at_mark(made: std::io::Result<std::fs::File>) -> std::io::Result<std::fs::File> {
        AT_MARK.with_borrow(|hook| match hook {
            Some(hook) => hook(made),
            None => made,
        })
    }
}
