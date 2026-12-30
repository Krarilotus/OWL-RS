//! Segmented redo log (imperative shell over [`codec`](super::codec)).
//!
//! Segments live in `<dir>/wal/` and are named after the revision of their first record
//! (`00000000000000000042.wal`), so a segment's revision range ends where the next one
//! starts. Only the newest segment is appended to. A new one is named after every one there,
//! also where a log restored with revisions missing starts late: so it replaces none that holds
//! a record, and a segment's records all come before the next one's name, which is what every
//! reader of the names relies on.
//!
//! With archiving, the segments a checkpoint covers move to `<dir>/wal-archive/` instead of
//! being deleted: with an image backup they replay a store to any later revision
//! (point-in-time restore).
//!
//! Failure model: if an append fails midway, the file may end in a partial frame. The log
//! is then *poisoned*: every later append, rotation and bulk publication fails until the
//! engine is reopened, and recovery cuts the torn tail ([`super::tail`]). Appending after a
//! partial frame would turn a recoverable torn tail into mid-log corruption. A new segment
//! appears under its name only with its magic synced (written under a temporary name, then
//! renamed): a rotation that fails before the rename leaves the log as it was; one whose
//! outcome is unknown after it poisons the log. So does any exit between a bulk publication's
//! checkpoint and the install of its version ([`PendingInstall`]), or between an append's
//! write and the install of the version that names its record ([`Wal::installed`]).

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::SyncPolicy;
#[cfg(test)]
use super::codec::encode_record;
use super::codec::{CommitRecord, Frame, decode_frame, encode_record_at};
use crate::engine::{Outcome, say};
use crate::error::{EngineError, EngineResult};

/// Version 2 added the inferred stack to commit records (roadmap E6); version 3 inlines
/// `xsd:decimal`, `xsd:date` and `xsd:dateTime` (E1), which changes the ids of such terms;
/// version 4 made integer ids order-preserving and split literal kinds (XC1); version 5
/// inlines the integer-derived datatypes. A store created before keeps them in its
/// dictionary and keeps writing version 4 segments, which are otherwise the same.
/// Version 6 adds the commit time to every record. Version 7 is version 6 in a raised store
/// ([`super::StoreFormat`]), and has a number of its own for one that writes version 4 else.
const SEGMENT_MAGIC: &[u8; 8] = b"NRESEWL6";
const SEGMENT_MAGIC_RAISED: &[u8; 8] = b"NRESEWL7";
const SEGMENT_MAGIC_RAISED_V4: &[u8; 8] = b"NRESEWLD";
const SEGMENT_MAGIC_V5: &[u8; 8] = b"NRESEWL5";
const SEGMENT_MAGIC_V4: &[u8; 8] = b"NRESEWL4";
/// The bytes before a segment's first record.
pub(crate) const HEADER: u64 = SEGMENT_MAGIC.len() as u64;
/// Magic prefix shared by every WAL format version.
const SEGMENT_FAMILY: &[u8; 7] = b"NRESEWL";

/// The magic of new segments, by how the store encodes integer-derived literals and by its
/// format.
pub(crate) fn segment_magic(integers_in_dictionary: bool, raised: bool) -> &'static [u8; 8] {
    match (integers_in_dictionary, raised) {
        (false, false) => SEGMENT_MAGIC,
        (false, true) => SEGMENT_MAGIC_RAISED,
        (true, false) => SEGMENT_MAGIC_V4,
        (true, true) => SEGMENT_MAGIC_RAISED_V4,
    }
}

pub(crate) fn wal_dir(root: &Path) -> PathBuf {
    root.join("wal")
}

/// Where archived segments go.
pub(crate) fn archive_dir(root: &Path) -> PathBuf {
    root.join("wal-archive")
}

fn segment_path(dir: &Path, first_revision: u64) -> PathBuf {
    dir.join(format!("{first_revision:020}.wal"))
}

/// All segments, sorted by first revision; none where the log's directory isn't there yet.
pub(crate) fn list_segments(dir: &Path) -> EngineResult<Vec<(u64, PathBuf)>> {
    let mut segments = Vec::new();
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(segments),
        entries => entries?,
    };
    for entry in entries {
        let path = entry?.path();
        let revision = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".wal"))
            .and_then(|stem| stem.parse::<u64>().ok());
        if let Some(revision) = revision {
            segments.push((revision, path));
        }
    }
    segments.sort_unstable_by_key(|(revision, _)| *revision);
    Ok(segments)
}

/// Decoded contents of one segment.
pub(crate) struct SegmentContents {
    pub records: Vec<CommitRecord>,
    /// Where each record ends in the file.
    pub ends: Vec<u64>,
    /// Length of the valid prefix (header plus complete records).
    pub valid_len: u64,
    /// True if bytes after `valid_len` could not be decoded.
    pub torn: bool,
    /// A version 4 segment: integer-derived literals are dictionary entries.
    pub integers_in_dictionary: bool,
    /// Whether it is a raised store's; `None` without a header, which says nothing.
    pub raised: Option<bool>,
}

pub(crate) fn read_segment(path: &Path) -> EngineResult<SegmentContents> {
    read_open_segment(&mut File::open(path)?, path)
}

/// [`read_segment`] of a segment already open (`path` names it in errors): what it holds
/// stays readable while the log releases or archives it.
pub(crate) fn read_open_segment(file: &mut File, path: &Path) -> EngineResult<SegmentContents> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(file, &mut bytes)?;
    if bytes.len() < SEGMENT_MAGIC.len() {
        // Crash while creating the segment: treat it as empty and torn.
        return Ok(SegmentContents {
            records: Vec::new(),
            ends: Vec::new(),
            valid_len: 0,
            torn: !bytes.is_empty(),
            integers_in_dictionary: false,
            raised: None,
        });
    }
    let magic = &bytes[..SEGMENT_MAGIC.len()];
    let integers_in_dictionary = magic == SEGMENT_MAGIC_V4 || magic == SEGMENT_MAGIC_RAISED_V4;
    let raised = magic == SEGMENT_MAGIC_RAISED || magic == SEGMENT_MAGIC_RAISED_V4;
    if magic != SEGMENT_MAGIC && magic != SEGMENT_MAGIC_V5 && !integers_in_dictionary && !raised {
        if bytes.starts_with(SEGMENT_FAMILY) {
            return Err(EngineError::UnsupportedFormat(path.to_path_buf()));
        }
        return Err(EngineError::Corruption(format!(
            "{} is not a WAL segment",
            path.display()
        )));
    }
    let mut pos = SEGMENT_MAGIC.len();
    let mut records = Vec::new();
    let mut ends = Vec::new();
    loop {
        match decode_frame(&bytes[pos..]) {
            Frame::Record(record, used) => {
                records.push(record);
                pos += used;
                ends.push(pos as u64);
            }
            Frame::End => break,
            Frame::Invalid => {
                return Ok(SegmentContents {
                    records,
                    ends,
                    valid_len: pos as u64,
                    torn: true,
                    integers_in_dictionary,
                    raised: Some(raised),
                });
            }
        }
    }
    Ok(SegmentContents {
        records,
        ends,
        valid_len: pos as u64,
        torn: false,
        integers_in_dictionary,
        raised: Some(raised),
    })
}

/// Cuts a torn tail off a segment and syncs the result. Whether the segment is still there: one
/// left without even its header is removed.
pub(crate) fn truncate_segment(path: &Path, valid_len: u64) -> EngineResult<bool> {
    let file = OpenOptions::new().write(true).open(path)?;
    if valid_len < SEGMENT_MAGIC.len() as u64 {
        file.set_len(0)?;
        drop(file);
        fs::remove_file(path)?;
        return Ok(false);
    }
    file.set_len(valid_len)?;
    file.sync_all()?;
    Ok(true)
}

pub(crate) struct Wal {
    dir: PathBuf,
    active: File,
    active_first_revision: u64,
    active_bytes: u64,
    /// Set by the store's open to what it replayed.
    pub(super) bytes_since_checkpoint: u64,
    segment_bytes: u64,
    sync: SyncPolicy,
    poisoned: bool,
    buffer: Vec<u8>,
    /// The magic of new segments (by the store's encoding).
    magic: &'static [u8; 8],
    /// Where released segments go instead of being deleted.
    archive: Option<PathBuf>,
    /// The names the store's open left to sync before the first durable write.
    pending_names: PendingNames,
}

/// The names a store's open leaves to be synced before the first durable write that relies on
/// them (the deferred sync of 8 Nov): the directories holding the levels of the
/// store's path it found, then the WAL's directory and the store's own. Each is synced once;
/// a found level's holder this process may not open for its sync is left as it is, as
/// `place::create_dir_all` leaves it.
pub(crate) struct PendingNames {
    /// In the order synced (outermost first), each with whether `PermissionDenied` leaves it.
    dirs: Vec<(PathBuf, bool)>,
    /// What the store's open left to resolve (D16-548): resolved at the first use
    /// ([`Self::resolve`]), its directories then synced as these are.
    unresolved: Option<Box<super::NamesToResolve>>,
}

impl PendingNames {
    /// `holders` (found levels' holders, outermost first), then `own` (the store's
    /// directories), each once.
    /// Each directory once by its key: one spelled through a link (the store's root as opened)
    /// and physically (the holder of its WAL directory's entry) is the same
    /// directory. Both come with their keys, made alike (`place::Named::key`).
    pub(crate) fn new(holders: Vec<(PathBuf, PathBuf)>, own: Vec<(PathBuf, PathBuf)>) -> Self {
        let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
        let mut keys: Vec<PathBuf> = Vec::new();
        let named = holders
            .into_iter()
            .map(|(dir, key)| (dir, key, true))
            .chain(own.into_iter().map(|(dir, key)| (dir, key, false)));
        for (dir, key, found) in named {
            match keys.iter().position(|seen| *seen == key) {
                // Both a holder and the store's own (a relative root, a linked root): the
                // stricter.
                Some(at) => dirs[at].1 &= found,
                None => {
                    keys.push(key);
                    dirs.push((dir, found));
                }
            }
        }
        Self {
            dirs,
            unresolved: None,
        }
    }

    /// The names a found store's open, which changed nothing, leaves unresolved.
    pub(crate) fn deferred(names: super::NamesToResolve) -> Self {
        Self {
            dirs: Vec::new(),
            unresolved: Some(Box::new(names)),
        }
    }

    /// Resolves what the open left unresolved, all of it or nothing: a failure keeps it, for
    /// the next call to try again.
    pub(crate) fn resolve(&mut self) -> std::io::Result<()> {
        if let Some(names) = &self.unresolved {
            self.dirs = names.resolve()?.dirs;
            self.unresolved = None;
        }
        Ok(())
    }

    /// Resolves them ([`Self::resolve`]), then syncs each, removing it once synced; the first
    /// failure is returned, leaving it and the rest for the next call.
    pub(crate) fn settle(&mut self) -> std::io::Result<()> {
        use std::io::ErrorKind::PermissionDenied;
        self.resolve()?;
        while let Some((dir, tolerant)) = self.dirs.first() {
            match super::place::sync_dir(dir) {
                Ok(()) => {}
                Err(error) if *tolerant && error.kind() == PermissionDenied => {}
                Err(error) => return Err(error),
            }
            self.dirs.remove(0);
        }
        Ok(())
    }
}

impl Wal {
    /// Opens the log for appending after recovery. Appends to the newest segment, or starts
    /// one for `next_revision` if there is none. New segments are of the store's encoding
    /// (`magic`: [`segment_magic`]). `dir` and `archive` exist, named by the store's
    /// open (`place::create_store_dir`); `pending_names` are synced before the first record is
    /// acknowledged ([`Self::settle_names`]).
    pub(crate) fn open(
        dir: &Path,
        next_revision: u64,
        segment_bytes: u64,
        sync: SyncPolicy,
        magic: &'static [u8; 8],
        archive: Option<PathBuf>,
        pending_names: PendingNames,
    ) -> EngineResult<Self> {
        // A segment a crash left under its temporary name was never part of the log.
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(TEMPORARY_SUFFIX))
            {
                fs::remove_file(&path)?;
            }
        }
        // The newest segment is appended to if it is of the format written now; otherwise
        // (a store from before version 6) a new segment starts, after it, or in its place where
        // it holds no record.
        let newest = list_segments(dir)?.pop();
        let written_now = |path: &Path| {
            let mut head = [0u8; 8];
            File::open(path)
                .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut head))
                .is_ok_and(|()| &head == magic)
        };
        let (first_revision, active, active_bytes) = match newest {
            Some((first_revision, path)) if written_now(&path) => {
                let mut file = OpenOptions::new().append(true).open(&path)?;
                let len = file.seek(SeekFrom::End(0))?;
                (first_revision, file, len)
            }
            older => {
                let mut first = next_revision;
                if let Some((name, path)) = older {
                    let holds = fs::metadata(path)?.len() > SEGMENT_MAGIC.len() as u64;
                    first = first.max(name.saturating_add(u64::from(holds)));
                }
                let file = create_segment(dir, first, magic)?;
                (first, file, SEGMENT_MAGIC.len() as u64)
            }
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            active,
            active_first_revision: first_revision,
            active_bytes,
            bytes_since_checkpoint: 0,
            segment_bytes,
            sync,
            poisoned: false,
            buffer: Vec::new(),
            magic,
            archive,
            pending_names,
        })
    }

    /// Syncs the names the store's open left pending, before a durable write that relies on
    /// them and doesn't go through [`Self::append`] (a checkpoint, a bulk publication, the log
    /// served). A failure is only returned: nothing was written, and the next call tries again.
    pub(crate) fn settle_names(&mut self) -> EngineResult<()> {
        Ok(self.pending_names.settle()?)
    }

    pub(crate) fn bytes_since_checkpoint(&self) -> u64 {
        self.bytes_since_checkpoint
    }

    /// Appends one record and makes it durable according to the sync policy, and returns its
    /// commit time. The caller publishes the commit only after this returns `Ok`.
    ///
    /// From just before the record may reach the disk, the log is poisoned, and it stays so on
    /// `Ok`: the caller lifts it with [`Self::installed`] once the version that names the record
    /// is installed. So any exit in between (a panic in the note, the write, the sync, the
    /// names' settle or the caller's install) leaves no later commit to take the record's
    /// revision. A refusal that leaves the log as it was returns it unpoisoned.
    ///
    /// A local commit is stamped here, by `stamp`, once the record's preparation and any
    /// rotation are done and just before it is written and synced: the time is that of the
    /// commit, not of its build. Without `stamp` (a replicated record)
    /// the record's own time is kept.
    ///
    /// A local commit's `note` ([`crate::Transaction::note_commit`]) is called after the
    /// rotation, the stamp and the encoding, the steps whose failure leaves the log as it was,
    /// and before the record is written: so the time logged precedes the note's own I/O, as it
    /// precedes the record's sync. A note that panics, having perhaps written its journal, so
    /// leaves no later commit to take its revision; a refusal clears the poison, an unknown
    /// journal keeps it.
    pub(crate) fn append(
        &mut self,
        record: &CommitRecord,
        stamp: Option<&mut dyn FnMut() -> u64>,
        note: Option<crate::engine::CommitNote<'_>>,
        told: &crate::engine::Told,
    ) -> EngineResult<Option<u64>> {
        if self.poisoned {
            return Err(EngineError::WalPoisoned);
        }
        // The names the open left unresolved are resolved before anything of this commit is
        // done (D16-548): a failure refuses it with the log as it was, not poisoned. They are
        // synced after the record, as the names pending are (below).
        self.pending_names.resolve()?;
        if self.active_bytes >= self.segment_bytes {
            self.rotate(record.revision)?;
        }
        #[cfg(test)]
        if let Some(at) = super::fault::CLOCK_AT_APPEND.get() {
            super::fault::CLOCK.set(Some(at));
        }
        let committed = match stamp {
            Some(stamp) => Some(stamp()),
            None => record.committed_micros,
        };
        self.buffer.clear();
        // Version 4 segments (stores that keep integers in their dictionary) have no times.
        let timed = [SEGMENT_MAGIC, SEGMENT_MAGIC_RAISED].contains(&self.magic);
        let logged = committed.filter(|_| timed);
        encode_record_at(record, logged, &mut self.buffer)?; // nothing written yet on error
        // Lifted by the caller's install ([`Self::installed`]), or by a refusal below; what the
        // commit's cell says goes with it.
        self.poisoned = true;
        say(told, Outcome::Unknown);
        let unsettled = |error: std::io::Error| {
            let revision = record.revision;
            tracing::error!(%error, revision, "a commit's outcome is unknown until the engine is reopened");
            EngineError::CommitUnsettled { revision }
        };
        if let Some(note) = note {
            match note(record.revision) {
                Ok(()) => {}
                Err(crate::engine::NoteError::Refused(error)) => {
                    self.poisoned = false;
                    say(told, Outcome::NotApplied);
                    return Err(EngineError::CommitNoteRefused(error));
                }
                Err(crate::engine::NoteError::Unknown(error)) => return Err(unsettled(error)),
            }
        }
        #[cfg(test)]
        let written = super::fault::check(&super::fault::FAIL_RECORD_WRITE, "the record's write");
        #[cfg(not(test))]
        let written = Ok(());
        // The names the open left pending are synced after the record, before it is
        // acknowledged: the record's sync commits the journal and flushes the device, and the
        // directories' syncs after it find nothing left to flush (measured on the timing host:
        // in the other order the record's sync paid a second flush).
        // A failure there leaves the record written, its outcome unknown: the log stays poisoned.
        written
            .and_then(|()| self.active.write_all(&self.buffer))
            .and_then(|()| match self.sync {
                SyncPolicy::EveryCommit => self.active.sync_data(),
                SyncPolicy::OsBuffered => Ok(()),
            })
            .and_then(|()| self.pending_names.settle())
            .map_err(unsettled)?;
        self.active_bytes += self.buffer.len() as u64;
        self.bytes_since_checkpoint += self.buffer.len() as u64;
        Ok(committed)
    }

    /// Starts a new segment for the records from `next_revision` on (a lower bound: a bulk
    /// load rotates before it knows whether it commits), named after it, or after the active
    /// segment where that has the name or a later one. No-op if the active segment is still
    /// empty; refused once the log is poisoned.
    ///
    /// A failure that leaves the log as it was is only returned. One that leaves its state
    /// unknown poisons it: the active segment's sync (its records may not be on disk), or a
    /// new segment possibly in place under its name (records appended to the old one after
    /// it would sit behind a later-named segment, which replication and release read as
    /// covering them). The log is poisoned from the active segment's sync until the new
    /// segment is active, so that a panic there leaves it poisoned too, as `append` does
    /// around a note.
    pub(crate) fn rotate(&mut self, next_revision: u64) -> EngineResult<()> {
        if self.poisoned {
            return Err(EngineError::WalPoisoned);
        }
        if self.active_bytes <= SEGMENT_MAGIC.len() as u64 {
            return Ok(());
        }
        #[cfg(test)]
        super::fault::check(&super::fault::FAIL_ROTATE, "rotation")?;
        let first = next_revision.max(self.active_first_revision.saturating_add(1));
        self.poisoned = true;
        self.active.sync_all()?;
        match create_segment(&self.dir, first, self.magic) {
            Ok(file) => {
                self.active = file;
                self.active_first_revision = first;
                self.active_bytes = SEGMENT_MAGIC.len() as u64;
                self.poisoned = false;
                Ok(())
            }
            Err(error) => {
                self.poisoned = !matches!(segment_path(&self.dir, first).try_exists(), Ok(false));
                Err(error)
            }
        }
    }

    /// Whether the log takes no more writes ([`Self::poison`]).
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Takes no more appends, rotations or bulk publications until the engine is reopened:
    /// a revision may be on disk that the live state doesn't hold ([`crate::engine::bulk`]).
    /// Each is refused with [`EngineError::WalPoisoned`]. A reopen recovers what is on disk
    /// into memory and opens the log unpoisoned.
    pub(crate) fn poison(&mut self) {
        self.poisoned = true;
    }

    /// The version that names the record just appended is installed: lifts the poison
    /// [`Self::append`] left on its `Ok`, under the same guard. The log was taking writes
    /// when that append began, and nothing else wrote to it since.
    pub(crate) fn installed(&mut self) {
        self.poisoned = false;
    }
}

/// A durable change whose in-memory state isn't installed yet: armed before the change is
/// put in place, [`disarm`](Self::disarm)ed once the state that names it is installed (or the
/// change is proven absent). Dropped armed, by a returned error or a panic unwinding past it,
/// it poisons the log ([`Wal::poison`]): no later commit is then acknowledged against a
/// durable state the memory doesn't hold. A panic before the change is in place poisons too:
/// the fence can't tell, and a reopen settles it.
///
/// Its drop takes the log's lock: it is made before any guard of that lock its thread holds,
/// so an unwinding thread lets that guard go first.
#[must_use = "dropped, it poisons the log"]
pub(crate) struct PendingInstall<'a>(&'a parking_lot::Mutex<Wal>);

impl<'a> PendingInstall<'a> {
    pub(crate) fn arm(wal: &'a parking_lot::Mutex<Wal>) -> Self {
        Self(wal)
    }

    pub(crate) fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for PendingInstall<'_> {
    fn drop(&mut self) {
        self.0.lock().poison();
    }
}

impl Wal {
    /// Called after a checkpoint at `revision`: restarts the byte counter and deletes (or
    /// archives) every segment whose records are all covered by the checkpoint. The active
    /// segment stays.
    pub(crate) fn release_through(&mut self, revision: u64) -> EngineResult<()> {
        self.bytes_since_checkpoint = 0;
        #[cfg(test)]
        if tests::FAIL_RELEASE.get() {
            return Err(std::io::Error::other("segment release failed (a test's)").into());
        }
        let segments = list_segments(&self.dir)?;
        for pair in segments.windows(2) {
            let ((_, path), (next_first, _)) = (&pair[0], &pair[1]);
            if *next_first <= revision + 1 && *next_first <= self.active_first_revision {
                match &self.archive {
                    None => fs::remove_file(path)?,
                    Some(archive) => archive_segment(path, archive)?,
                }
            }
        }
        Ok(())
    }
}

/// Moves a segment into `archive` (a copy where a rename can't cross file systems).
fn archive_segment(path: &Path, archive: &Path) -> EngineResult<()> {
    let target = archive.join(path.file_name().expect("segment file name"));
    if super::place::rename(path, &target).is_err() {
        // Synced through a writable handle (the read-only one this took before can't be
        // flushed on Windows), and in place before the original goes.
        super::place::copy(path, &target)?;
        fs::remove_file(path)?;
    }
    super::sync_dir(archive)?;
    Ok(())
}

impl Wal {}

/// What a segment is written under until its magic is synced.
const TEMPORARY_SUFFIX: &str = ".wal.tmp";

/// Places a new segment holding only its magic, under its name only once that is synced: a
/// failure before the rename leaves no segment behind (its temporary goes, here or at the
/// next open).
fn create_segment(dir: &Path, first_revision: u64, magic: &[u8; 8]) -> EngineResult<File> {
    let path = segment_path(dir, first_revision);
    let temporary = dir.join(format!("{first_revision:020}{TEMPORARY_SUFFIX}"));
    let written = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(magic)?;
            file.sync_all()
        });
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    super::place::rename(&temporary, &path)?;
    #[cfg(test)]
    super::fault::check(&super::fault::FAIL_SEGMENT_PLACED, "segment directory sync")?;
    super::sync_dir(dir)?;
    Ok(OpenOptions::new().append(true).open(&path)?)
}

#[cfg(test)]
pub(crate) mod tests {
    thread_local! {
        /// Makes this thread's segment releases fail: a test's fault after a checkpoint.
        pub(crate) static FAIL_RELEASE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// A rematerialisation whose covered log segments can't be released (held, on Windows)
    /// has published its inferences: it succeeds, and the next checkpoint that writes (after
    /// a commit) releases them.
    /// Reported as failed, its caller would take the published inferences for the old ones.
    #[test]
    fn a_published_rematerialisation_survives_a_failed_segment_release() {
        use crate::{DurabilityConfig, Engine, EngineConfig, SyncPolicy};
        let dir = tempfile::tempdir().unwrap();
        let config = EngineConfig {
            background_maintenance: false,
            durability: DurabilityConfig {
                sync: SyncPolicy::EveryCommit,
                ..DurabilityConfig::default()
            },
            ..EngineConfig::default()
        };
        let engine = Engine::open(dir.path(), config).unwrap();
        let node = |n: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{n}"));
        let mut tx = engine.transaction();
        let quad = nrese_rdf::Quad::new(
            node("a"),
            node("p"),
            node("b"),
            nrese_rdf::GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
        tx.commit().unwrap();
        let segments = || {
            super::list_segments(&super::wal_dir(dir.path()))
                .unwrap()
                .len()
        };
        let rematerialisation = engine.rematerialisation();
        // One statement that isn't asserted (an asserted one isn't inferred: nothing would
        // change, and nothing be published).
        let id =
            |n: &str| rematerialisation.intern(nrese_rdf::TermRef::NamedNode(node(n).as_ref()));
        let inferred = vec![crate::EncodedTriple {
            subject: id("a"),
            predicate: id("q"),
            object: id("b"),
        }];
        FAIL_RELEASE.set(true);
        let finished = rematerialisation.finish(inferred);
        FAIL_RELEASE.set(false);
        assert!(finished.is_ok(), "{:?}", finished.err());
        assert_eq!(engine.stats().inferred, 1, "published");
        let kept = segments();
        assert!(kept >= 2, "the covered segment is still there ({kept})");
        // The next checkpoint that writes (after a commit; one with nothing new returns early).
        let mut tx = engine.transaction();
        let next = nrese_rdf::Quad::new(
            node("c"),
            node("p"),
            node("d"),
            nrese_rdf::GraphName::DefaultGraph,
        );
        tx.insert(next.as_ref());
        tx.commit().unwrap();
        engine.checkpoint().unwrap();
        assert!(segments() < kept, "the next checkpoint released it");
    }

    /// Point-in-time restore by time (`recover_until_micros`): the commits made up to the
    /// time, by the commit times in the log. Commit `r` here was made at `r` ms; at commit
    /// 5's own time, commit 5 is kept and commit 6 cut.
    #[test]
    fn the_log_restores_the_state_at_a_time() {
        use crate::{DurabilityConfig, Engine, EngineConfig, QuadPattern};
        let dir = tempfile::tempdir().unwrap();
        let config = |until| EngineConfig {
            background_maintenance: false,
            durability: DurabilityConfig {
                recover_until_micros: until,
                ..DurabilityConfig::default()
            },
            ..EngineConfig::default()
        };
        let node = |n: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{n}"));
        let quad = |r: u64| {
            nrese_rdf::Quad::new(
                node(&format!("s{r}")),
                node("p"),
                node("o"),
                nrese_rdf::GraphName::DefaultGraph,
            )
        };
        {
            let engine = Engine::open(dir.path(), config(None)).unwrap();
            for r in 1..=9 {
                let mut tx = engine.transaction();
                tx.insert(quad(r).as_ref());
                tx.commit().unwrap();
            }
        }
        // The log again, each record with its commit time: revision `r` at `r` ms. First,
        // that the transactions wrote theirs: a stamp on every commit, and not zero (PR #79: the rewrite below replaces them; their order is the wall clock's,
        // which may step back, so it isn't
        // asserted).
        let mut stamped = 0;
        for (_, path) in super::list_segments(&super::wal_dir(dir.path())).unwrap() {
            let contents = super::read_segment(&path).unwrap();
            assert!(!contents.torn && !contents.integers_in_dictionary);
            for record in &contents.records {
                let stamp = record.committed_micros;
                assert!(
                    stamp.is_some_and(|at| at > 0),
                    "revision {}: {stamp:?}",
                    record.revision
                );
                stamped += 1;
            }
            let mut bytes = super::SEGMENT_MAGIC.to_vec();
            for record in contents.records {
                let committed_micros = Some(record.revision * 1000);
                let record = super::CommitRecord {
                    committed_micros,
                    ..record
                };
                super::encode_record(&record, &mut bytes).unwrap();
            }
            std::fs::write(&path, bytes).unwrap();
        }
        assert_eq!(stamped, 9, "every commit in the log");
        let engine = Engine::open(dir.path(), config(Some(5_000))).unwrap();
        let snapshot = engine.snapshot();
        assert_eq!(snapshot.revision(), 5);
        let held: std::collections::HashSet<nrese_rdf::Quad> = snapshot
            .quads_for_pattern(&QuadPattern::all())
            .map(|q| snapshot.decode_quad(q).unwrap())
            .collect();
        assert_eq!(held, (1..=5).map(quad).collect());
    }
}
