//! The role a store directory is made for, recorded in the directory and checked at every
//! open: a store directory opens only in its own role ([`StoreError::OtherRole`]).

use std::io::ErrorKind;
use std::path::Path;

use nrese_engine::{EngineError, StoreLock, check_unfinished_restore, place};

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

/// The file that records a directory's role. Its name and [`recorded_form`] are provisional:
/// the store format's next step names both, and only these two change then.
const ROLE_FILE: &str = "role.provisional";

/// The content of [`ROLE_FILE`] in a directory of `role`.
fn recorded_form(role: StoreRole) -> &'static [u8] {
    match role {
        StoreRole::Repository => b"provisional repository\n",
        StoreRole::System => b"provisional system\n",
    }
}

/// Locks the store directory `dir` (made if it isn't there) for an open as `role`, its role
/// recorded durably before anything but its lock file is written there. A directory of
/// another role is refused, and nothing is written.
pub(crate) fn claim(dir: &Path, role: StoreRole) -> StoreResult<StoreLock> {
    check(dir, role)?;
    if !dir.is_dir() {
        place::create_dir_all(dir).map_err(EngineError::from)?;
    }
    let lock = StoreLock::acquire(dir)?;
    check_unfinished_restore(dir)?;
    // Again under the lock: another open may have recorded one since.
    if !check(dir, role)? {
        crate::metadata::write(&dir.join(ROLE_FILE), recorded_form(role))?;
    }
    Ok(lock)
}

/// Refuses `dir` if its role isn't `role`; else whether the directory records it. Writes
/// nothing.
pub(crate) fn check(dir: &Path, role: StoreRole) -> StoreResult<bool> {
    let recorded = recorded(dir)?;
    let held = match recorded {
        Some(held) => held,
        None => unrecorded(dir, role)?,
    };
    if held != role {
        return Err(StoreError::OtherRole {
            dir: dir.to_path_buf(),
            role: held,
        });
    }
    Ok(recorded.is_some())
}

/// The role `dir` records; `None` if it records none (made before roles were recorded, or
/// not there yet).
fn recorded(dir: &Path) -> StoreResult<Option<StoreRole>> {
    let file = dir.join(ROLE_FILE);
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    [StoreRole::Repository, StoreRole::System]
        .into_iter()
        .find(|role| recorded_form(*role) == bytes)
        .map(Some)
        .ok_or_else(|| {
            StoreError::Configuration(format!("{} records no role known here", file.display()))
        })
}

/// The role of `dir`, which records none, on its open as `opened`: a repository's if it holds
/// a repository's settings, else what its location says. `system` in a store's directory is
/// the system store's; every other place is a repository's. The system store's own open is
/// at its location already ([`crate::SystemStore::beside`]).
fn unrecorded(dir: &Path, opened: StoreRole) -> StoreResult<StoreRole> {
    if dir.join(crate::catalog::SETTINGS_FILE).is_file() {
        return Ok(StoreRole::Repository);
    }
    if opened == StoreRole::System {
        return Ok(StoreRole::System);
    }
    let dir = std::path::absolute(dir)?;
    let reserved = dir
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(SYSTEM_DIR));
    let in_a_store = dir.parent().is_some_and(|data| data.join("wal").is_dir());
    Ok(match reserved && in_a_store {
        true => StoreRole::System,
        false => StoreRole::Repository,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec: the role is known before anything is written. A record this version can't read
    /// (a later version's, or damaged) names no role, so the directory opens in neither, and
    /// stays as it is.
    #[test]
    fn a_role_that_cant_be_read_opens_in_no_role() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ROLE_FILE), b"another").unwrap();
        for role in [StoreRole::Repository, StoreRole::System] {
            assert!(claim(dir.path(), role).is_err(), "opened as {role}");
        }
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [ROLE_FILE]);
        assert_eq!(
            std::fs::read(dir.path().join(ROLE_FILE)).unwrap(),
            b"another"
        );
    }
}
