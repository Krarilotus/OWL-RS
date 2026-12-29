//! The role of a store directory: a repository, or the server's own store. A directory opens only
//! as what it is ([`StoreError::OtherRole`]). Its file `store.role` says what that is; one from
//! before that file is judged by what it holds, before anything is written there, and gets the
//! file at its first open.

use std::io::ErrorKind;
use std::path::Path;

use nrese_engine::{
    EngineError, QuadPattern, ReadModel, Snapshot, StoreLock, check_unfinished_restore, place,
};
use nrese_rdf::NamedNodeRef;

use crate::access::{HISTORY_GRAPH, QUERIES_GRAPH, STATE_GRAPH};
use crate::error::{StoreError, StoreResult};

/// What a store directory holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreRole {
    /// A repository's statements.
    Repository,
    /// The server's own state ([`crate::SystemStore`]).
    System,
}

impl std::fmt::Display for StoreRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Repository => "a repository",
            Self::System => "the system store",
        })
    }
}

/// The directory reserved for the system store in a repository's data directory.
pub(crate) const SYSTEM_DIR: &str = "system";

/// The file that says a directory's role, in one line.
pub(crate) const ROLE_FILE: &str = "store.role";

/// The line of [`ROLE_FILE`] in a directory of `role`.
fn line(role: StoreRole) -> &'static str {
    match role {
        StoreRole::Repository => "role repository",
        StoreRole::System => "role system",
    }
}

/// What an operator writes to have `dir` opened as `role` all the same.
pub(crate) fn remedy(role: &StoreRole) -> String {
    let line = line(*role);
    format!("if it is {role}, write the line `{line}` into a plain text file `{ROLE_FILE}` in it")
}

/// Locks the store directory `dir` (made if it isn't there) for an open as `role`: with
/// whether its file says that role. One that says the other is refused. Nothing but the lock file is
/// written.
pub(crate) fn claim(dir: &Path, role: StoreRole) -> StoreResult<(StoreLock, bool)> {
    if !dir.is_dir() {
        place::create_dir_all(dir).map_err(EngineError::from)?;
    }
    let lock = StoreLock::acquire(dir)?;
    check_unfinished_restore(dir)?;
    // Not a store whose removal is decided, by the path given or where it lies: the next start
    // would delete what it takes. Other marks hold it, and a start deletes nothing there.
    for dir in std::iter::once(dir.to_path_buf()).chain(dir.canonicalize()) {
        crate::image_backup::check_marks(&dir, false)?;
    }
    // What a cut-off change renamed into the folder and this open shows (its settings, its
    // prefixes) is made durable before it is shown. The names above it wait, as before.
    if let Err(error) = crate::metadata::sync_dir(dir) {
        tracing::warn!(dir = %dir.display(), %error, "store folder not synced: what this open shows may not survive a power cut");
    }
    Ok((lock, says(dir, role)?))
}

/// Whether the file of `dir` says `role`; refused where it says the other, or nothing this version
/// knows. An open and a restore ask it.
pub(crate) fn says(dir: &Path, role: StoreRole) -> StoreResult<bool> {
    let held = recorded(dir)?;
    held.map_or(Ok(()), |held| only(dir, held, role))?;
    Ok(held.is_some())
}

fn only(dir: &Path, held: StoreRole, role: StoreRole) -> StoreResult<()> {
    match held == role {
        true => Ok(()),
        false => Err(StoreError::OtherRole {
            dir: dir.to_path_buf(),
            role: held,
            asked: role,
        }),
    }
}

/// The role the file of `dir` says; `None` without one.
pub(crate) fn recorded(dir: &Path) -> StoreResult<Option<StoreRole>> {
    let file = dir.join(ROLE_FILE);
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => {
            let why = format!("{}: {error}", file.display());
            return Err(StoreError::Configuration(why));
        }
    };
    [StoreRole::Repository, StoreRole::System]
        .into_iter()
        .find(|role| {
            let ends = ["", "\n", "\r\n"];
            ends.map(|end| [line(*role), end].concat().into_bytes())
                .contains(&bytes)
        })
        .map(Some)
        .ok_or_else(|| {
            StoreError::Configuration(format!(
                "{} says no role known here: it is a plain text file with one line, `{}` or `{}`",
                file.display(),
                line(StoreRole::Repository),
                line(StoreRole::System)
            ))
        })
}

/// Refuses `dir`, whose file says nothing, for an open as `role` by what it holds, `snapshot`.
/// - One without a commit is what it is opened as.
/// - One with a statement outside the server's own three graphs is a repository; so is an emptied
///   one that never knew the name of one of them.
/// - One with statements in those graphs alone, or emptied, may be either: it opens as the system
///   store, and not as a repository.
/// - A repository's settings keep any from being the system store, and make an emptied one a
///   repository. They don't speak for statements in those graphs alone: an image can have
///   been restored beside them.
pub(crate) fn judge(dir: &Path, role: StoreRole, snapshot: &Snapshot) -> StoreResult<()> {
    let settings = dir.join(crate::catalog::SETTINGS_FILE).is_file();
    if settings && role == StoreRole::System {
        return only(dir, StoreRole::Repository, role);
    }
    if snapshot.revision() == 0 {
        return Ok(());
    }
    let own = [STATE_GRAPH, HISTORY_GRAPH, QUERIES_GRAPH]
        .map(|graph| snapshot.lookup(NamedNodeRef::new_unchecked(graph).into()));
    let mut held = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| own.contains(&Some(quad.graph)))
        .peekable();
    let repository = match held.peek().is_none() {
        true => settings || own == [None; 3],
        false => held.any(|own| !own),
    };
    if repository {
        return only(dir, StoreRole::Repository, role);
    }
    match role {
        StoreRole::System => Ok(()),
        StoreRole::Repository => Err(StoreError::UnknownRole(dir.to_path_buf())),
    }
}

/// Writes the role of `dir`, durably.
pub(crate) fn record(dir: &Path, role: StoreRole) -> StoreResult<()> {
    let line = format!("{}\n", line(role));
    Ok(crate::metadata::write(
        &dir.join(ROLE_FILE),
        line.as_bytes(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec: the role is known before anything but the lock file is written. A record this
    /// version can't read (a later version's, or damaged) names no role, so the directory opens
    /// in neither, and stays as it is.
    #[test]
    fn a_role_that_cant_be_read_opens_in_no_role() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ROLE_FILE), b"another").unwrap();
        for role in [StoreRole::Repository, StoreRole::System] {
            assert!(claim(dir.path(), role).is_err(), "opened as {role}");
        }
        let mut left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort_unstable();
        assert_eq!(left, ["LOCK", ROLE_FILE]);
        assert_eq!(
            std::fs::read(dir.path().join(ROLE_FILE)).unwrap(),
            b"another"
        );
    }
}
