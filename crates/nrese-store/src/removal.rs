//! A repository's removal on disk: its mark beside the repositories, the reclaim of its
//! directory, and what a start or a creation decides from the mark.
//!
//! The mark is `~removed-<id>` holding [`WORD`], and only that word deletes: an empty mark (an
//! earlier version's) or any other content holds the repository, neither opened nor deleted.
//! It is staged at `~staging-removed-<id>`, a name no version reads (no repository has `~`, and
//! it is neither a mark nor trash): a staging name of the mark's own plus `.tmp` was another
//! id's mark, and a crash left it there.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::catalog::Removal;

const REMOVED: &str = "~removed-";
const STAGING: &str = "~staging-removed-";
/// What a repository's directory is renamed to while it is removed: a name no repository
/// can have, now or before (no `~`), so that the start never deletes one.
pub(crate) const TRASH: &str = "~trash-";
/// The mark's content: the removal is decided.
const WORD: &[u8] = b"removed\n";

/// Repository `id`'s mark.
pub(crate) fn mark_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{REMOVED}{id}"))
}

/// The id a directory entry marks, if it is a mark of a child of the folder: never empty, `.`
/// or `..` (the folder itself or its parent), before any path is joined, and without `~` (no
/// id has one: such a name is another mark's or trash). Over-long ids stay.
pub(crate) fn marked(name: &str) -> Option<&str> {
    name.strip_prefix(REMOVED)
        .filter(|id| !id.contains('~') && !matches!(*id, "" | "." | ".."))
}

/// What a probe of a mark found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    None,
    Word,
    /// A mark without the word: held.
    Other,
}

/// Reads `id`'s mark by its path, the entry itself first: a link (dangling too) or anything
/// else but a plain file is [`Mark::Other`]. An error is unknown, never absent.
pub(crate) fn mark(root: &Path, id: &str) -> std::io::Result<Mark> {
    let path = mark_path(root, id);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(Mark::Other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Mark::None),
        Err(error) => return Err(error),
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)?
        .take(WORD.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(if bytes == WORD {
        Mark::Word
    } else {
        Mark::Other
    })
}

/// Writes `id`'s mark: before the rename an error leaves everything as it was; after it
/// (`renamed`), the removal is decided but may not survive a crash.
pub(crate) fn write_mark(root: &Path, id: &str) -> Result<(), crate::metadata::WriteError> {
    crate::metadata::write_staged(&mark_path(root, id), &staging_path(root, id), WORD)
}

/// Where `id`'s mark is staged.
pub(crate) fn staging_path(root: &Path, id: &str) -> PathBuf {
    root.join(format!("{STAGING}{id}"))
}

/// Deletes marked repository `id`'s directory: moved aside, the move synced, the mark
/// unlinked and synced, then the trash deleted. A failure keeps what is left for the next
/// start, logged with why.
pub(crate) fn reclaim(root: &Path, id: &str) -> Removal {
    let dir = root.join(id);
    let mark = mark_path(root, id);
    let trash = (0..)
        .map(|n| root.join(format!("{TRASH}{id}-{n}")))
        // The entry itself (a link, dangling too, takes its name); one that can't be read is
        // met by the move, and whatever lies at a trash name is the server's to delete.
        .find(|path| !matches!(present(path), Ok(true)))
        .expect("a free name");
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
    let unmarked = moved.and_then(|moved| crate::metadata::remove(&mark).map(|()| moved));
    match unmarked {
        Ok(true) => match std::fs::remove_dir_all(&trash) {
            Ok(()) => Removal::Reclaimed,
            Err(error) => {
                tracing::warn!(dir = %trash.display(), %error, "removed repository's files not deleted yet; deleted at the next start");
                Removal::Pending
            }
        },
        Ok(false) => Removal::Reclaimed,
        // A creation of the id first syncs the folder, so a mark unlinked undurably can't
        // come back over a new repository.
        Err(error) => {
            tracing::warn!(repository = %id, %error, "removal not finished durably; finished at the next start");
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
        "being removed, but its directory {0} couldn't be moved aside; retried at each start. If it's a mount point: stop the server, take the mount out, also from the configuration that makes it, move what you need out of the directory that was below it (the start deletes {0}), and start the server. Otherwise, if it lies on another volume: stop the server, delete {0}, and start the server. Leave the mark {1}: the start needs it to finish",
        root.join(id).display(),
        mark_path(root, id).display()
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
    let made = std::fs::symlink_metadata(mark_path(root, id)).and_then(|meta| meta.modified());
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

/// Decides id `id` by probing its mark and directory by path: open it, nothing (gone), or
/// list it unavailable. `synced`: the start's sync of the folder held, so that clearing a
/// mark without a directory can be made durable.
pub(crate) fn decide(root: &Path, id: &str, synced: bool) -> Decision {
    let mark_file = mark_path(root, id);
    let probed = mark(root, id).and_then(|mark| Ok((mark, present(&root.join(id))?)));
    match probed {
        Err(error) => Decision::Unavailable(format!(
            "its removal mark {} or its directory can't be read ({error}); neither opened nor deleted until a start can read them",
            mark_file.display()
        )),
        Ok((Mark::None, true)) => Decision::Open,
        Ok((Mark::None, false)) => Decision::Gone,
        // Moved aside, its trash or mark left for later, it is gone; else it stays listed.
        Ok((Mark::Word, true)) => match reclaim(root, id) {
            Removal::Pending if present(&root.join(id)).unwrap_or(true) => {
                Decision::Unavailable(unmovable(root, id))
            }
            _ => Decision::Gone,
        },
        Ok((Mark::Other, true)) => Decision::Unavailable(format!(
            "held: {0} lies beside it without the word a removal writes (an earlier version's mark, or a failed write), so it is neither opened nor deleted. {1}. These are times only: a write can have ended during the removal, and clocks can differ. Check your own record of removals before you delete. To keep the repository, stop the server, move {0} out of the folder, and start the server. To remove it, DELETE it; if {0} is a directory, which a DELETE can't replace, move it out and start the server first",
            mark_file.display(),
            held_facts(root, id)
        )),
        // No directory: cleared once that is durable. After the start's good sync any move
        // is durable, and trash alone is never opened.
        Ok((_, false)) => {
            if synced && let Err(error) = crate::metadata::remove(&mark_file) {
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
    }
}
