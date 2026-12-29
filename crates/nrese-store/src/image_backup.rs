//! Physical backups: an image of a snapshot (a checkpoint file: the dictionary and both
//! index stacks, inferred statements included) and a manifest, written while writers go
//! on; restored by placing the image in an empty data directory, where opening the store
//! recovers it as any checkpoint. Faster and smaller than the N-Quads export
//! (`crate::backup`), and nothing is derived again after a restore; the image needs an
//! engine that reads its checkpoint format.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub use nrese_engine::check_unfinished_restore;
use nrese_engine::{RESTORE_PENDING, RestoreReport, StoreLock, place};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{StoreError, StoreResult};
use crate::removal::{self, Mark};
use crate::store_role::{ROLE_FILE, StoreRole};

/// The manifest's file name in a backup directory.
pub const MANIFEST: &str = "manifest.json";

/// What a backup directory holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageManifest {
    /// `nrese-checkpoint`.
    pub format: String,
    /// The image's file name, in the backup directory.
    pub file: String,
    pub revision: u64,
    pub quads: u64,
    pub inferred: u64,
    pub bytes: u64,
    pub sha256: String,
    /// When it was written, seconds since 1970.
    pub created_unix: u64,
    /// The NRESE version that wrote it.
    pub nrese_version: String,
}

fn io(error: std::io::Error, what: &Path) -> StoreError {
    StoreError::Configuration(format!("{}: {error}", what.display()))
}

/// The SHA-256 of a file, read in pieces.
fn sha256(path: &Path) -> StoreResult<(String, u64)> {
    let mut file = fs::File::open(path).map_err(|e| io(e, path))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    loop {
        let n = file.read(&mut buffer).map_err(|e| io(e, path))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        bytes += n as u64;
    }
    let digest = hasher.finalize();
    Ok((digest.iter().map(|b| format!("{b:02x}")).collect(), bytes))
}

/// Writes an image of `store`'s latest snapshot and its manifest into `dir`, which must
/// not hold a backup yet, nor one being written: the folder is claimed first, by the
/// manifest's temporary file made new, until the manifest is placed through it (removed on
/// an error). `for_replica`: refused, the image removed, where the version written is stored
/// over representatives ([`StoreError::CompactPrimary`]).
pub(crate) fn backup_image(
    store: &crate::StoreService,
    dir: &Path,
    for_replica: bool,
) -> StoreResult<ImageManifest> {
    store.make_dir(dir).map_err(|e| io(e, dir))?;
    let claim = dir.join(MANIFEST).with_extension("tmp");
    #[cfg(test)]
    tests::before_claim();
    fs::File::create_new(&claim).map_err(|error| match error.kind() {
        std::io::ErrorKind::AlreadyExists => StoreError::Configuration(format!(
            "{}: another backup is being written into this folder, or one was cut off; once no backup into it runs, delete that file and back up again",
            claim.display()
        )),
        _ => io(error, &claim),
    })?;
    let (manifest, json) = match write_backup(store, dir, for_replica) {
        Ok(written) => written,
        Err(error) => {
            let _ = fs::remove_file(&claim);
            return Err(error);
        }
    };
    // The claim, written, synced, then placed and its directory synced (removed on an error):
    // a restore reads it, and a backup reported done must not lose it to a power loss.
    place_bytes(dir, MANIFEST, &json)?;
    Ok(manifest)
}

/// [`backup_image`] once the folder is claimed: the image, and its manifest with the bytes
/// to place.
fn write_backup(
    store: &crate::StoreService,
    dir: &Path,
    for_replica: bool,
) -> StoreResult<(ImageManifest, Vec<u8>)> {
    let manifest_path = dir.join(MANIFEST);
    if removal::present(&manifest_path).map_err(|e| io(e, &manifest_path))? {
        return Err(StoreError::Configuration(format!(
            "{} already holds a backup",
            dir.display()
        )));
    }
    let image = store.engine().write_image(dir)?;
    #[cfg(test)]
    tests::between_image_and_manifest();
    if for_replica && image.equality.is_some() {
        let _ = fs::remove_file(&image.path);
        return Err(StoreError::CompactPrimary);
    }
    let (sha256, bytes) = sha256(&image.path)?;
    let manifest = ImageManifest {
        format: "nrese-checkpoint".to_owned(),
        file: image
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned(),
        revision: image.revision,
        quads: image.quads,
        inferred: image.inferred,
        bytes,
        sha256,
        created_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs()),
        nrese_version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let json = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| StoreError::Configuration(error.to_string()))?;
    Ok((manifest, json))
}

fn place_bytes(dir: &Path, name: &str, bytes: &[u8]) -> StoreResult<()> {
    let path = dir.join(name);
    let temporary = path.with_extension("tmp");
    let placed = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        place::rename(&temporary, &path)
    })();
    if let Err(error) = placed {
        let _ = fs::remove_file(&temporary);
        return Err(io(error, &path));
    }
    // Once renamed, the temporary name may be another backup's claim: not removed any more.
    place::sync_dir(dir).map_err(|error| io(error, &path))
}

impl ImageManifest {
    /// The image's file name, checked: a checkpoint's (`checkpoint-<revision>.nck`), a
    /// plain name in the backup directory. A manifest naming anything else (a path out of
    /// it, from a tampered archive or primary) is refused before the name is used.
    pub fn image_name(&self) -> StoreResult<&str> {
        match nrese_engine::image_revision(&self.file) {
            Some(_) => Ok(&self.file),
            None => Err(StoreError::Configuration(format!(
                "the manifest names the image {:?}, not a checkpoint file name \
                 (checkpoint-<revision>.nck)",
                self.file
            ))),
        }
    }
}

/// The manifest of the backup in `dir`.
pub fn read_manifest(dir: &Path) -> StoreResult<ImageManifest> {
    let path = dir.join(MANIFEST);
    let bytes = fs::read(&path).map_err(|e| io(e, &path))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| StoreError::Configuration(format!("{}: {error}", path.display())))
}

/// Restores the backup in `backup` and the WAL segments in `logs` after it (an archive,
/// `wal-archive/` of a store with `wal_archive`, and the store's live `wal/` where it is
/// still there) into `data_dir`, which must be empty apart from `LOCK`, `store.role` and an
/// empty `wal/`, up to revision `until` and the commits made up to `until_micros` (microseconds
/// since 1970; else as far as the log goes). The image alone, without `logs` or a point to stop at,
/// needs only a `data_dir` that holds no store, as [`restore_image`] does: what else is there
/// stays. Returns the manifest, the revision restored, and
/// why recovery stopped with the time of the last commit kept. The replay's merges are not
/// limited ([`restore_until_within`] limits them).
pub fn restore_until(
    backup: &Path,
    data_dir: &Path,
    logs: &[PathBuf],
    until: Option<u64>,
    until_micros: Option<u64>,
) -> StoreResult<(ImageManifest, u64, RestoreReport)> {
    restore_until_within(backup, data_dir, logs, until, until_micros, None)
}

/// [`restore_until`], the replay's merges within `compaction_memory`
/// (`budgets.compaction_memory`; see [`crate::StoreConfig::compaction_memory`]).
pub fn restore_until_within(
    backup: &Path,
    data_dir: &Path,
    logs: &[PathBuf],
    until: Option<u64>,
    until_micros: Option<u64>,
    compaction_memory: Option<u64>,
) -> StoreResult<(ImageManifest, u64, RestoreReport)> {
    let manifest = read_manifest(backup)?;
    let name = manifest.image_name()?;
    let image = backup.join(name);
    check_image(&image, &manifest)?;
    check_marks(data_dir, true)?;
    // Segments are named by their first revision; one ends where the next begins. Chosen
    // before the target is created or locked: a refusal leaves it as it was.
    let mut segments: Vec<(u64, PathBuf)> = Vec::new();
    for dir in logs {
        for entry in fs::read_dir(dir).map_err(|e| io(e, dir))? {
            let path = entry.map_err(|e| io(e, dir))?.path();
            let first = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".wal"))
                .and_then(|stem| stem.parse::<u64>().ok());
            let Some(first) = first else { continue };
            // A segment is a regular file (or a link to one): anything else, a named pipe
            // above all, is refused before it is opened, which could wait forever.
            if !fs::metadata(&path).map_err(|e| io(e, &path))?.is_file() {
                return Err(StoreError::Configuration(format!(
                    "{}: a log segment must be a regular file",
                    path.display()
                )));
            }
            match segments.iter_mut().find(|(f, _)| *f == first) {
                Some(existing) => existing.1 = one_segment(&existing.1, &path)?,
                None => segments.push((first, path)),
            }
        }
    }
    segments.sort_unstable_by_key(|(first, _)| *first);
    place::create_dir_all(data_dir).map_err(|e| io(e, data_dir))?;
    let lock = StoreLock::acquire(data_dir)?;
    // The image alone: other files may stay, and the same restore again takes over its mark.
    let point_in_time = !logs.is_empty() || until.is_some() || until_micros.is_some();
    let pending = match point_in_time {
        true => format!(
            "image_revision={}\nuntil={until:?}\nuntil_micros={until_micros:?}\n",
            manifest.revision
        ),
        false => plain_mark(&manifest),
    };
    // A store that is there first: its files aren't a removed store's.
    let taken_over = unfinished(data_dir, (!point_in_time).then_some(&pending))?;
    if !taken_over {
        check_holds_no_store(data_dir)?;
    }
    check_target(data_dir)?;
    let wal = data_dir.join("wal");
    if point_in_time {
        check_empty(data_dir, &wal)?;
    }
    if !taken_over {
        place_bytes(data_dir, RESTORE_PENDING, pending.as_bytes())?;
    }
    forget_role(data_dir)?;
    // A stopped restore's image that has its name and is whole stays: no room nor minutes for
    // a second copy.
    let placed = data_dir.join(name);
    if !(taken_over && check_image(&placed, &manifest).is_ok()) {
        place::copy(&image, &placed).map_err(|e| io(e, &image))?;
    }
    place::create_dir_all(&wal).map_err(|e| io(e, &wal))?;
    // Those that can hold a revision after the image go along.
    for (i, (_, path)) in segments.iter().enumerate() {
        let after_image = segments
            .get(i + 1)
            .is_none_or(|(next, _)| *next > manifest.revision + 1);
        if after_image {
            let target = wal.join(path.file_name().expect("segment name"));
            // Synced and durably named before the store opens on it (F3).
            place::copy(path, &target).map_err(|e| io(e, path))?;
        }
    }
    let (_lock, revision, report) = lock.recover_restore(
        nrese_engine::DurabilityConfig {
            recover_until: until,
            recover_until_micros: until_micros,
            ..nrese_engine::DurabilityConfig::default()
        },
        compaction_memory,
    )?;
    // What else came into a taken-over folder (another store's checkpoint or log) shows here:
    // refused, the mark kept.
    if !point_in_time && revision != manifest.revision {
        return Err(StoreError::Configuration(format!(
            "{} opens at revision {revision}, not at the image's {}: it holds more than the image. To restore it there, move out first what you still need, then delete restore.pending, checkpoint-*.nck, checkpoint-*.nck.placing and wal/ in that directory, and nothing else, and restore again",
            data_dir.display(),
            manifest.revision
        )));
    }
    let marker = data_dir.join(RESTORE_PENDING);
    crate::metadata::remove(&marker).map_err(|e| io(e, &marker))?;
    Ok((manifest, revision, report))
}

/// What a restore of `manifest`'s image alone leaves in `restore.pending` until it is done: the
/// same restore again takes it over.
fn plain_mark(manifest: &ImageManifest) -> String {
    format!(
        "image alone\nfile={}\nsha256={}\n",
        manifest.file, manifest.sha256
    )
}

/// Refuses `data_dir` while it is marked as an unfinished restore, but for the mark `plain`, a
/// stopped restore of the same image alone left: then `true`, the restore taken over.
fn unfinished(data_dir: &Path, plain: Option<&String>) -> StoreResult<bool> {
    let marker = data_dir.join(RESTORE_PENDING);
    match fs::read(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io(error, &marker)),
        Ok(left) if plain.is_some_and(|plain| left == plain.as_bytes()) => Ok(true),
        Ok(_) => Err(nrese_engine::EngineError::UnfinishedRestore.into()),
    }
}

/// Refuses a target of a point-in-time restore that holds more than `LOCK`, a role and an empty
/// `wal`.
fn check_empty(data_dir: &Path, wal: &Path) -> StoreResult<()> {
    for entry in fs::read_dir(data_dir).map_err(|e| io(e, data_dir))? {
        let entry = entry.map_err(|e| io(e, data_dir))?;
        if entry.file_name() == "LOCK" || entry.file_name() == ROLE_FILE {
            continue;
        }
        if entry.file_name() != "wal"
            || !entry.file_type().map_err(|e| io(e, wal))?.is_dir()
            || fs::read_dir(wal).map_err(|e| io(e, wal))?.next().is_some()
        {
            return Err(StoreError::Configuration(format!(
                "{} must be empty for a point-in-time restore",
                data_dir.display()
            )));
        }
    }
    Ok(())
}

/// Of two copies of one log segment (regular files), the one to replay: one segment name is
/// one history. The longer, where the shorter is its beginning (a live segment that grew after
/// it was copied; `kept` where they are the same); copies that differ within the shorter's
/// length are refused. Read in pieces.
fn one_segment(kept: &Path, other: &Path) -> StoreResult<PathBuf> {
    fn fill(file: &mut fs::File, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        Ok(filled)
    }
    let open = |path: &Path| fs::File::open(path).map_err(|e| io(e, path));
    let (mut kept_file, mut other_file) = (open(kept)?, open(other)?);
    let (mut kept_bytes, mut other_bytes) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let k = fill(&mut kept_file, &mut kept_bytes).map_err(|e| io(e, kept))?;
        let o = fill(&mut other_file, &mut other_bytes).map_err(|e| io(e, other))?;
        let common = k.min(o);
        if kept_bytes[..common] != other_bytes[..common] {
            return Err(StoreError::Configuration(format!(
                "{} and {} are two histories under one segment name: neither is the beginning \
                 of the other. Supply the log of one history",
                kept.display(),
                other.display()
            )));
        }
        // Either copy ended: the other holds it as its beginning.
        if k < kept_bytes.len() || o < other_bytes.len() {
            return Ok(if o > k { other } else { kept }.to_path_buf());
        }
    }
}

/// What a store that was removed can leave in its directory, and would say of another's data.
const LEFT: [(&str, &str); 2] = [
    (crate::service::REASONING_MARKER, "reasoning certificate"),
    ("store.hold", "hold"),
];

/// Refuses `data_dir`, which holds no store, for a restore: where the next open would refuse it for
/// what its file says it is, and where something of a removed store is left. The image isn't
/// judged: one that holds only the server's own graphs is restored, though the next open refuses
/// it as a repository, since what that open will ask for isn't known here.
pub fn check_target(data_dir: &Path) -> StoreResult<()> {
    crate::store_role::says(data_dir, StoreRole::Repository)?;
    for (name, what) in LEFT {
        let left = data_dir.join(name);
        if left.exists() {
            return Err(StoreError::Configuration(format!(
                "{} is a removed store's {what}: remove it, or restore into an empty data directory",
                left.display()
            )));
        }
    }
    let left = crate::language_strings::settle_originals(data_dir, u64::MAX);
    if left.map_err(|e| io(e, data_dir))? {
        return Err(StoreError::Configuration(format!(
            "{} keeps the originals of a removed store's conversion (quarantine/converted-*): \
             move them away, or restore into an empty data directory",
            data_dir.display()
        )));
    }
    Ok(())
}

/// Removes the role an earlier store of `data_dir` had, or none did: the next open judges what is
/// restored.
fn forget_role(data_dir: &Path) -> StoreResult<()> {
    let file = data_dir.join(ROLE_FILE);
    crate::metadata::remove(&file).map_err(|e| io(e, &file))
}

/// Restores the backup in `backup` into `data_dir`, which must hold no store (no
/// checkpoint, no log), as `nrese-server restore` does: [`restore_until`] without logs.
pub fn restore_image(backup: &Path, data_dir: &Path) -> StoreResult<ImageManifest> {
    restore_until_within(backup, data_dir, &[], None, None, None).map(|(manifest, ..)| manifest)
}

/// Places the image in file `image` (any name: a download is staged under its own),
/// described by `manifest`, into `data_dir`, which must hold no store: checked against the
/// manifest, then copied there under the manifest's checked file name. `role` is what the
/// directory is from then on, where the caller knows it: a replica's image is a repository's.
/// Without it the next open judges what was placed.
pub fn place_image(
    image: &Path,
    manifest: ImageManifest,
    data_dir: &Path,
    role: Option<StoreRole>,
) -> StoreResult<ImageManifest> {
    let name = manifest.image_name()?;
    check_image(image, &manifest)?;
    check_marks(data_dir, true)?;
    // Every new level durably named, as the placement owns it. Locked to the end: no store
    // begins there meanwhile.
    place::create_dir_all(data_dir).map_err(|e| io(e, data_dir))?;
    let _lock = StoreLock::acquire(data_dir)?;
    check_unfinished_restore(data_dir)?;
    check_holds_no_store(data_dir)?;
    check_target(data_dir)?;
    match role {
        Some(role) => crate::store_role::record(data_dir, role)?,
        None => forget_role(data_dir)?,
    }
    let target = data_dir.join(name);
    // Synced and durably named (F3): a power loss after the restore returned must not
    // leave a short image, or one with regions that never landed, under the name.
    place::copy(image, &target).map_err(|e| io(e, image))?;
    Ok(manifest)
}

/// Refuses a directory that holds a store: a checkpoint, or a `wal` with something in it. What
/// can't be read is refused with its error, as is a `wal` that is no directory.
fn check_holds_no_store(data_dir: &Path) -> StoreResult<()> {
    for entry in fs::read_dir(data_dir).map_err(|e| io(e, data_dir))? {
        let entry = entry.map_err(|e| io(e, data_dir))?;
        let (name, path) = (entry.file_name(), entry.path());
        if name.to_string_lossy().ends_with(".nck")
            || name == "wal"
                && fs::read_dir(&path)
                    .map_err(|e| io(e, &path))?
                    .next()
                    .is_some()
        {
            return Err(StoreError::Configuration(format!(
                "{} holds a store: restore into an empty data directory",
                data_dir.display()
            )));
        }
    }
    Ok(())
}

/// Refuses a restore or an offline load into `data_dir` before anything is made there, while a
/// removal's mark of its name lies beside it or can't be read: the removal comes first. Unless
/// `every`, only a mark whose removal is decided: the next start deletes what is written there.
/// Asked by the path given and, where the folder is, by where it lies (a link from elsewhere).
pub fn check_marks(data_dir: &Path, every: bool) -> StoreResult<()> {
    let given = std::path::absolute(data_dir).map_err(|e| io(e, data_dir))?;
    for dir in std::iter::once(given).chain(data_dir.canonicalize()) {
        let name = dir.file_name().and_then(|name| name.to_str());
        let (Some(root), Some(id)) = (dir.parent(), name) else {
            continue;
        };
        if !every && !matches!(removal::mark(root, id), Ok(Mark::Decided)) {
            continue;
        }
        // A start finishes only a removal of this version's.
        let (mark, once) =
            match removal::mark(root, id).map_err(|e| io(e, &removal::mark_path(root, id)))? {
                Mark::None => continue,
                Mark::Decided => (
                    removal::mark_path(root, id),
                    "start the server once and stop it again, so that it finishes the removal, or ",
                ),
                Mark::Foreign => (removal::mark_path(root, id), ""),
                Mark::Held => (removal::held_path(root, id), ""),
            };
        return Err(StoreError::Configuration(format!(
            "{} lies beside the directory to write to: first {once}move it out of the folder \
             with the server stopped",
            mark.display()
        )));
    }
    Ok(())
}

fn check_image(image: &Path, manifest: &ImageManifest) -> StoreResult<()> {
    if manifest.format != "nrese-checkpoint" {
        return Err(StoreError::Configuration(format!(
            "{}: not an image backup ({})",
            image.display(),
            manifest.format
        )));
    }
    let (sha256, bytes) = sha256(image)?;
    if sha256 != manifest.sha256 || bytes != manifest.bytes {
        return Err(StoreError::Configuration(format!(
            "{}: the image doesn't match its manifest",
            image.display()
        )));
    }
    // Refused now, not by the store's next start.
    Ok(nrese_engine::check_checkpoint_format(image)?)
}

/// Removes from `archive` (a store's `wal-archive/`) the segments whose records all come
/// before `revision`: what an image backup at `revision - 1` or later makes unneeded. The
/// newest segment stays. Safe while the store runs (it only adds to the archive). Returns
/// the number of segments removed.
pub fn prune_wal_archive(archive: &Path, revision: u64) -> StoreResult<usize> {
    let mut segments: Vec<(u64, PathBuf)> = Vec::new();
    for entry in fs::read_dir(archive).map_err(|e| io(e, archive))? {
        let path = entry.map_err(|e| io(e, archive))?.path();
        let first = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".wal"))
            .and_then(|stem| stem.parse::<u64>().ok());
        if let Some(first) = first {
            segments.push((first, path));
        }
    }
    segments.sort_unstable_by_key(|(first, _)| *first);
    let mut removed = 0;
    for pair in segments.windows(2) {
        // A segment's records end where the next segment's begin.
        let ((_, path), (next_first, _)) = (&pair[0], &pair[1]);
        if *next_first <= revision {
            fs::remove_file(path).map_err(|e| io(e, path))?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Runs once a backup's image is written, before its manifest is.
        static BETWEEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    thread_local! {
        /// Runs once a backup's folder is made, before the backup claims it.
        static BEFORE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The hook [`BETWEEN`] holds, if a test set one.
    pub(super) fn between_image_and_manifest() {
        if let Some(hook) = BETWEEN.with_borrow_mut(Option::take) {
            hook();
        }
    }

    /// The hook [`BEFORE`] holds, if a test set one.
    pub(super) fn before_claim() {
        if let Some(hook) = BEFORE.with_borrow_mut(Option::take) {
            hook();
        }
    }

    /// The claim's path in backup folder `dir`.
    fn claim(dir: &Path) -> PathBuf {
        dir.join("manifest.tmp")
    }

    /// The store restored from `backup` into `target`.
    fn restored(backup: &Path, target: &Path) -> Result<crate::StoreService, String> {
        restore_image(backup, target).map_err(|error| error.to_string())?;
        crate::StoreService::new(crate::StoreConfig::on_disk(target)).map_err(|e| e.to_string())
    }

    /// Whether `store` holds `<urn:{name}> <urn:p> <urn:o>`.
    fn holds(store: &crate::StoreService, name: &str) -> bool {
        let ask = format!("ASK {{ <urn:{name}> <urn:p> <urn:o> }}");
        let answer = store.execute_query_str(&ask).unwrap();
        String::from_utf8_lossy(&answer.payload).contains("true")
    }

    /// A store on disk in `dir` with the statements `<urn:{name}> <urn:p> <urn:o>`, one commit
    /// each.
    fn store_of(dir: &Path, names: &[&str]) -> crate::StoreService {
        let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir)).unwrap();
        for name in names {
            let mut tx = store.engine().transaction();
            let node = |name: &str| nrese_rdf::NamedNode::new_unchecked(format!("urn:{name}"));
            let quad = nrese_rdf::Quad::new(
                node(name),
                node("p"),
                node("o"),
                nrese_rdf::GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
            tx.commit().unwrap();
        }
        store
    }

    /// Spec (`docs/ops/backups.md`, image backups: a backup's image and manifest, which a
    /// restore checks against each other): a second backup into a folder while the first is
    /// written there is refused, and the first, reported done, restores its own store's
    /// statements. The second runs where the first's image is written and its manifest isn't
    /// (a test's hook). Rows: the two stores at one revision, and at two.
    #[test]
    fn a_second_backup_into_a_folder_being_written_is_refused() {
        let mut wrong = Vec::new();
        for (row, theirs) in [
            ("one revision", &["theirs"][..]),
            ("two revisions", &["theirs", "more"][..]),
        ] {
            let root = tempfile::tempdir().unwrap();
            let backup = root.path().join("backup");
            let ours = store_of(&root.path().join("ours"), &["ours"]);
            let other = store_of(&root.path().join("theirs"), theirs);
            let second = std::rc::Rc::new(std::cell::RefCell::new(None));
            let (record, folder) = (std::rc::Rc::clone(&second), backup.clone());
            BETWEEN.set(Some(Box::new(move || {
                let refused = other.backup_image(&folder);
                *record.borrow_mut() = Some((refused, claim(&folder).exists()));
            })));
            let first = ours.backup_image(&backup);
            BETWEEN.set(None);
            let Some((second, claimed)) = second.borrow_mut().take() else {
                panic!("{row}: the set-up: the second backup ran");
            };
            if second.is_ok() {
                wrong.push(format!("{row}: the second backup reported done"));
            }
            if !claimed {
                wrong.push(format!(
                    "{row}: the refused backup removed the first's claim"
                ));
            }
            if let Err(error) = first {
                wrong.push(format!("{row}: the first backup: {error}"));
                continue;
            }
            match restored(&backup, &root.path().join("restored")) {
                Ok(store) if holds(&store, "ours") && !holds(&store, "theirs") => {}
                Ok(store) => wrong.push(format!(
                    "{row}: the first backup restores ours {}, theirs {}",
                    holds(&store, "ours"),
                    holds(&store, "theirs")
                )),
                Err(error) => wrong.push(format!("{row}: the first backup's restore: {error}")),
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec (`docs/ops/backups.md`, image backups): a backup claims its folder before it looks
    /// for a backup there, so one that another completes into the folder just before the claim
    /// (a test's hook) refuses it, leaves no claim of its own, and the finished one restores
    /// its own store's statements.
    #[test]
    fn a_backup_into_a_folder_another_has_just_filled_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("backup");
        let ours = store_of(&root.path().join("ours"), &["ours"]);
        let other = store_of(&root.path().join("theirs"), &["theirs"]);
        let done = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (record, folder) = (std::rc::Rc::clone(&done), backup.clone());
        BEFORE.set(Some(Box::new(move || {
            *record.borrow_mut() = Some(other.backup_image(&folder).map(|_| ()));
        })));
        let refused = ours.backup_image(&backup);
        BEFORE.set(None);
        let done = done.borrow_mut().take();
        assert!(matches!(done, Some(Ok(()))), "the set-up: {done:?}");
        assert!(refused.is_err(), "the later backup reported done");
        assert!(
            !claim(&backup).exists(),
            "the refused backup left its claim"
        );
        let store = restored(&backup, &root.path().join("restored")).unwrap();
        assert!(holds(&store, "theirs") && !holds(&store, "ours"));
    }

    /// Spec (`docs/ops/backups.md`, image backups): a folder whose manifest's name holds a link
    /// that leads nowhere is not "no backup there": the backup is refused and leaves no claim
    /// (on Unix).
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_manifests_name_refuses_the_backup() {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("backup");
        fs::create_dir(&backup).unwrap();
        std::os::unix::fs::symlink(root.path().join("nowhere"), backup.join(MANIFEST)).unwrap();
        let ours = store_of(&root.path().join("ours"), &["ours"]);
        assert!(
            ours.backup_image(&backup).is_err(),
            "the backup reported done"
        );
        assert!(
            !claim(&backup).exists(),
            "the refused backup left its claim"
        );
    }

    /// Spec (`docs/ops/backups.md`, image backups): a backup that fails once it claimed its
    /// folder (its image gone before it is read, a test's hook) leaves no claim, so the next
    /// backup into the folder isn't refused for it.
    #[test]
    fn a_failed_backup_leaves_no_claim() {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("backup");
        let ours = store_of(&root.path().join("ours"), &["ours"]);
        let folder = backup.clone();
        BETWEEN.set(Some(Box::new(move || {
            for entry in fs::read_dir(&folder).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().is_some_and(|e| e == "nck") {
                    fs::remove_file(path).unwrap();
                }
            }
        })));
        let failed = ours.backup_image(&backup);
        BETWEEN.set(None);
        assert!(failed.is_err(), "the set-up: the backup failed");
        assert!(!claim(&backup).exists(), "the failed backup left its claim");
        ours.backup_image(&backup).unwrap();
    }

    /// A manifest naming its image by a path out of the backup (a tampered archive or
    /// primary) is refused before the name is used: nothing outside is read or written.
    #[test]
    fn an_image_name_that_isnt_a_plain_checkpoint_name_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let (backup, data_dir) = (root.path().join("backup"), root.path().join("data"));
        fs::create_dir_all(&backup).unwrap();
        // A file outside the backup that matches the manifest: followed, it would be
        // copied to `data/../escape.nck`.
        let outside = root.path().join("escape.nck");
        fs::write(&outside, b"not an image").unwrap();
        let (sha256, bytes) = sha256(&outside).unwrap();
        let absolute = outside.display().to_string();
        for name in [
            "../escape.nck",
            absolute.as_str(),
            "checkpoint-1.nck:stream",
            "checkpoint-+1.nck",
            "escape.nck",
        ] {
            let manifest = ImageManifest {
                format: "nrese-checkpoint".to_owned(),
                file: name.to_owned(),
                revision: 1,
                quads: 0,
                inferred: 0,
                bytes,
                sha256: sha256.clone(),
                created_unix: 0,
                nrese_version: String::new(),
            };
            fs::write(
                backup.join(MANIFEST),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            assert!(restore_image(&backup, &data_dir).is_err(), "{name}");
            assert_eq!(fs::read(&outside).unwrap(), b"not an image", "{name}");
            assert!(!data_dir.exists(), "{name}: nothing placed");
        }
        assert_eq!(
            nrese_engine::image_revision("checkpoint-00000000000000000042.nck"),
            Some(42)
        );
    }
}
