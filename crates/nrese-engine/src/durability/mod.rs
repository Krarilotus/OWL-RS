//! Durability (E4): redo WAL, checkpoints and recovery for [`Engine::open`](crate::Engine::open).
//!
//! Directory layout:
//!
//! ```text
//! <dir>/LOCK                                   exclusive process lock
//! <dir>/checkpoint-<revision>.nck              newest full image (older ones are deleted)
//! <dir>/wal/<first revision>.wal               redo log segments
//! ```
//!
//! Commit protocol (in [`Transaction::commit`](crate::Transaction::commit)): build the run,
//! append the WAL record and sync it, then publish the new version. A commit is therefore
//! acknowledged only once it is durable, and nothing is visible that isn't in the log.
//!
//! Recovery = newest checkpoint + replay of all later WAL records in revision order. In the
//! newest segment, a torn tail (what a crash during an append leaves, [`tail`]) is cut, its
//! bytes kept in `<dir>/wal-cut/`. Other damage there refuses to open, the log left as it
//! is, unless [`WalDamage::KeepPrefix`] allows cutting it too. Invalid data in an earlier
//! segment always refuses to open; nothing is skipped.

pub(crate) mod checkpoint;
pub(crate) mod codec;
#[cfg(test)]
pub(crate) mod fault;
#[cfg(test)]
mod first_use_tests;
#[cfg(test)]
mod last_commit_tests;
#[cfg(test)]
mod late_log_tests;
#[cfg(test)]
mod link_tests;
mod lock;
#[cfg(test)]
mod note_tests;
#[cfg(test)]
mod outcome_tests;
pub mod place;
#[cfg(test)]
mod preparation_tests;
pub(crate) mod tail;
#[cfg(test)]
mod tests;
pub(crate) mod wal;

use std::fs;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;

pub use lock::StoreLock;

use crate::engine::{Stack, Version, VersionData, Watch};
use crate::error::{EngineError, EngineResult};
use crate::index::compaction::{Build, merge_runs_within};
use crate::index::{CompactionPolicy, IndexVersion, Layout};
use crate::term::Dictionary;
use codec::CommitRecord;
use wal::Wal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPolicy {
    /// `fsync` the WAL before acknowledging each commit. Survives power loss.
    EveryCommit,
    /// Hand WAL writes to the OS without waiting. Survives a process crash, but the last
    /// commits can be lost on power failure or an OS crash.
    OsBuffered,
}

/// What opening does with damage in the newest WAL segment that a crash during an append
/// doesn't leave (`tail`): a complete record failing its check, or invalid bytes with an
/// intact record after them. A torn tail is cut either way, its bytes kept. Neither choice
/// costs a healthy commit anything; they trade downtime after a damaged crash against the
/// silent loss of acknowledged commits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WalDamage {
    /// Refuse to open, leaving the log as it is, until an operator decides (the default):
    /// no acknowledged commit is dropped without someone's word.
    #[default]
    Refuse,
    /// Open with the log up to the damage. The rest is copied to `<dir>/wal-cut/` first and
    /// the cut logged as an error; commits acknowledged after the damage are then in that
    /// copy only.
    KeepPrefix,
}

impl WalDamage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::KeepPrefix => "keep-prefix",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "refuse" => Some(Self::Refuse),
            "keep-prefix" => Some(Self::KeepPrefix),
            _ => None,
        }
    }
}

/// The format an open writes a store's log and checkpoints in from then on. The raised one says
/// that the store holds no language string without a language that could be made a plain one
/// ([`crate::Snapshot::untagged_language_strings`]), and that its ways of writing have refused
/// them since; versions up to 1.5.2 can't open it. The newest log file kept says whether a store
/// is raised, else its checkpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StoreFormat {
    /// The one the store has; a new store gets the earlier one.
    #[default]
    AsFound,
    /// The earlier one, also after files of the raised one: a replica's, whose primary may be of
    /// a version that still stores what a raised store doesn't hold.
    Earlier,
    /// The raised one for a new store, and for one that is raised or holds nothing to convert.
    /// One that does keeps the earlier until it is converted and opened again
    /// ([`crate::Engine::needs_conversion`]); so does one with a checkpoint of a format before 9,
    /// until it has written another.
    Raised,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurabilityConfig {
    pub format: StoreFormat,
    pub sync: SyncPolicy,
    /// A new WAL segment is started once the active one reaches this size.
    pub wal_segment_bytes: u64,
    /// A background checkpoint is requested once this many WAL bytes were written since the
    /// last one. Needs background maintenance; otherwise call `Engine::checkpoint`.
    pub checkpoint_after_wal_bytes: u64,
    /// Check the whole checkpoint when opening: its CRC, every index block and every
    /// dictionary key. Off by default: a checkpoint is used in place from a memory map, and
    /// opening then reads only its headers, so a restart costs milliseconds and memory
    /// grows with what queries touch. On, opening reads the whole file once (and a damaged
    /// one is refused at once rather than failing when a query reaches the damage).
    pub verify_on_open: bool,
    /// Serve the data from a checkpoint once it is written (after a bulk load, and by
    /// background or explicit checkpoints): the index runs and dictionary entries it covers
    /// are then used in place from the file, as after a restart, and their copies in memory
    /// are freed once no snapshot holds them. Memory then grows with what queries touch,
    /// and the OS can page the rest out. Off: the data stays in memory too.
    pub map_checkpoints: bool,
    /// Memory for a bulk load's quads, in bytes (`None`: no limit). A load into an empty
    /// store, or one replacing its data, whose quads outgrow it sorts them in chunks of a
    /// third of it (one filling, one being sorted, and its sorted copy) spilled to the
    /// store's directory, and merges them into each permutation
    /// (`crate::engine::bulk`): slower by a pass over the disk, but its quads then take
    /// this much plus one packed permutation, however large the data. The dictionary is
    /// apart: it grows with the distinct terms. Needs `map_checkpoints`.
    pub bulk_load_memory: Option<u64>,
    /// Keep the WAL segments checkpoints cover in `<root>/wal-archive/` instead of deleting
    /// them: with an image backup they replay the store to any later revision
    /// (point-in-time restore). The archive grows until it is pruned outside the engine.
    pub wal_archive: bool,
    /// Recover up to this revision only: the log after it is cut off (the segment holding
    /// the next record truncated before it, later segments removed), and new commits
    /// continue from it. For point-in-time restore on a copy of a store; opening fails if
    /// the checkpoint is newer or the log ends before it.
    pub recover_until: Option<u64>,
    /// Recover the commits made up to this time only (microseconds since 1970), cut as
    /// with `recover_until`. Opening fails if the checkpoint's last commit was made after
    /// it (restore from an older image), or if the checkpoint or a record after it has no
    /// commit time (restore by revision).
    pub recover_until_micros: Option<u64>,
    /// Damage in the newest WAL segment: refuse to open (the default), or keep the log up
    /// to it.
    pub wal_damage: WalDamage,
    /// A file in the store's directory the open removes, durably, before it cuts the log back
    /// (a torn or damaged tail, a point-in-time cut): what it says about the data may be about
    /// commits the cut takes.
    pub forget_on_cut: Option<&'static str>,
}

/// Present while a restore an operator started is placing (and cutting) a copy of a store.
pub const RESTORE_PENDING: &str = "restore.pending";

/// The last change of the store in `dir`, read from its files, the store not opened (no lock,
/// nothing written): the revision of its newest whole log record or of its newest checkpoint,
/// the higher, and that one's time where its formats keep it (µs since 1970); `None` where
/// there is neither. A revision is any commit: a write, a bulk load, a rebuild of the
/// inferences, a start's. A close makes none, and a checkpoint keeps its revision's time. A
/// log file is read whole into memory: for a one-off look, never per request.
pub fn last_commit(dir: &Path) -> EngineResult<Option<(u64, Option<u64>)>> {
    let segments = match wal::list_segments(&wal::wal_dir(dir)) {
        Err(EngineError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        listed => listed?,
    };
    // The newest file may hold no record yet: back file by file to one that does.
    let logged = segments
        .iter()
        .rev()
        .map(|(_, path)| wal::read_segment(path).map(|mut read| read.records.pop()))
        .find_map(Result::transpose)
        .transpose()?
        .map(|record| (record.revision, record.committed_micros));
    let image = checkpoint::newest_time(dir)?;
    let newest = logged.into_iter().chain(image);
    Ok(newest.max_by_key(|c| (c.0, c.1.is_some())))
}

/// Refuses a directory marked as an unfinished restore.
pub fn check_unfinished_restore(root: &Path) -> EngineResult<()> {
    if root.join(RESTORE_PENDING).try_exists()? {
        return Err(EngineError::UnfinishedRestore);
    }
    Ok(())
}

/// What ended recovery of a supplied log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreStop {
    EndOfLog,
    PastRevision,
    PastTime,
}

/// Where recovery stopped, and the latest commit time among the commits kept, if known: the
/// recovered version's time, which bounds every commit in it (a log an earlier binary wrote may
/// step back, so the last commit's own time can be earlier).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestoreReport {
    pub stop: RestoreStop,
    pub latest_commit_micros: Option<u64>,
}

impl Default for DurabilityConfig {
    fn default() -> Self {
        Self {
            format: StoreFormat::AsFound,
            sync: SyncPolicy::EveryCommit,
            wal_segment_bytes: 64 << 20,
            checkpoint_after_wal_bytes: 256 << 20,
            verify_on_open: false,
            map_checkpoints: true,
            bulk_load_memory: None,
            wal_archive: false,
            recover_until: None,
            recover_until_micros: None,
            wal_damage: WalDamage::Refuse,
            forget_on_cut: None,
        }
    }
}

/// What a store's open leaves to resolve of its names (D16-548): the root as opened, the
/// store's internal directories found in it, and its authoritative files. Resolved at the open
/// where the open changes the store; else at the first durable write that relies on them, or
/// the log served ([`wal::PendingNames::resolve`]). Not covered, as in DUR-4: a link or
/// directory renamed or replaced by someone else while the store is open.
pub(crate) struct NamesToResolve {
    root: PathBuf,
    /// Whether the open found the root (else it made every level of it, synced).
    found: bool,
    /// The internal directories (`wal`, an enabled `wal-archive`) found in a found root.
    found_inside: Vec<std::ffi::OsString>,
    wal_dir: PathBuf,
    /// The checkpoint loaded, each segment replayed, and the newest, each once.
    files: Vec<PathBuf>,
}

impl NamesToResolve {
    /// The names to sync, resolved now: a found root's holders (its chain walked once, each
    /// found internal directory resolved from where it ended), each file's
    /// link chain (DUR-5: a regular file adds nothing), and the store's own directories keyed
    /// as the holders are (one directory, one key).
    pub(crate) fn resolve(&self) -> std::io::Result<wal::PendingNames> {
        let (mut holders, own) = match self.found {
            true => {
                let mut named = place::Named::resolve(&self.root)?;
                for name in &self.found_inside {
                    named.beyond(name)?;
                }
                let own = vec![
                    (self.wal_dir.clone(), named.key(self.wal_dir.file_name())),
                    (self.root.clone(), named.key(None)),
                ];
                (named.into_holders(), own)
            }
            // A made root has no holders to meet.
            false => (
                Vec::new(),
                vec![
                    (self.wal_dir.clone(), self.wal_dir.clone()),
                    (self.root.clone(), self.root.clone()),
                ],
            ),
        };
        for file in &self.files {
            holders.extend(place::file_holders(file)?);
        }
        Ok(wal::PendingNames::new(holders, own))
    }
}

/// The durable side of an open engine.
pub(crate) struct Durable {
    root: PathBuf,
    pub(crate) wal: Mutex<Wal>,
    pub(crate) checkpoint_slot: Mutex<()>,
    pub(crate) config: DurabilityConfig,
    /// What kept the open from raising the store ([`StoreFormat::Raised`]).
    pub(crate) needs_conversion: bool,
    /// Set once the names a reopen left pending are synced ([`Self::settle_names`]): read
    /// without the WAL's lock, so the log is served without taking it after that.
    names_settled: std::sync::atomic::AtomicBool,
    _lock: StoreLock,
}

/// What an open asks before it writes: whether the store recovered is one it opens. It may write in
/// the directory itself, which is locked. The open fails where it keeps a clone of the snapshot.
pub type Judge<'a> = &'a mut dyn FnMut(&crate::Snapshot) -> bool;

/// State reconstructed by [`Durable::open`].
pub(crate) struct Recovered {
    pub durable: Durable,
    pub version: Version,
    /// The store's commit clock: the latest of the checkpoint's and every logged commit time.
    pub clock: u64,
    pub restore: RestoreReport,
}

impl Durable {
    /// Locks `root`, recovers checkpoint + WAL into `dictionary`, and opens the WAL for
    /// appending. The replay merges runs per `policy` within `compaction_memory`. Under `lock`,
    /// the caller has locked `root` and checked it; the judge it may give is asked with what was
    /// recovered before anything but the lock file is written, and its `false` ends the open
    /// ([`EngineError::Refused`]). `restoring`: a restore's replay, which refuses a log with
    /// revisions missing.
    pub(crate) fn open(
        root: &Path,
        dictionary: &std::sync::Arc<Dictionary>,
        policy: &CompactionPolicy,
        compaction_memory: Option<u64>,
        config: DurabilityConfig,
        lock: Option<(StoreLock, Option<Judge<'_>>)>,
        restoring: bool,
    ) -> EngineResult<Recovered> {
        // Durably named, every level of it: commits acknowledged in it must
        // not lose the directory that holds them. A root found: its holders' syncs are left to
        // the first durable write that relies on them (`Wal::settle_names`), as the first sync
        // an open does costs it a journal commit and a device flush, and so is their
        // resolution where the open changes nothing
        // (D16-548: an open that never writes reads none of its names). A root made: every
        // level now, as a new store pays once.
        let found = root.is_dir();
        if !found {
            place::create_dir_all(root)?;
        }
        // Whether the open changes the store on disk: then what it changed, and the names
        // with it, are synced before it returns, as before.
        let mut changed = !found;
        let (lock, judge) = match lock {
            Some(locked) => locked,
            None => {
                let lock = StoreLock::acquire(root)?;
                check_unfinished_restore(root)?;
                (lock, None)
            }
        };
        let clock = std::time::Instant::now();
        let loaded = checkpoint::load_latest(root, dictionary, config.verify_on_open)?;
        let checkpoint_path = loaded.as_ref().map(|loaded| loaded.path.clone());
        tracing::debug!(
            seconds = clock.elapsed().as_secs_f64(),
            "recovery: checkpoint read"
        );
        let clock = std::time::Instant::now();
        // The store's encoding of integer-derived literals: its checkpoint's, else its
        // first WAL segment's, else (a new store) inline.
        let mut integers_in_dictionary = loaded.as_ref().map(|l| l.integers_in_dictionary);
        // Whether the store is raised: what its checkpoint says, then each segment kept.
        let mut raised = loaded.as_ref().map(|l| l.raised);
        let before_9 = loaded.as_ref().is_some_and(|l| l.before_9);
        // The store's commit clock: the checkpoint's, then every logged time, covered or not.
        let mut store_clock = loaded.as_ref().map_or(0, |l| l.clock_micros);
        let mut version = match loaded {
            Some(loaded) => {
                let (asserted, inferred) = match loaded.stacks {
                    checkpoint::Stacks::Packed([asserted, inferred]) => {
                        let index = |stack: Stack, packed| {
                            checkpoint::stack_index(stack, packed).map_err(|error| {
                                EngineError::Corruption(format!("checkpoint: {error}"))
                            })
                        };
                        (
                            index(Stack::Asserted, asserted)?,
                            index(Stack::Inferred, inferred)?,
                        )
                    }
                    checkpoint::Stacks::Quads { quads, inferred } => (
                        IndexVersion::from_quads(Layout::holding(&quads), quads),
                        IndexVersion::from_quads(
                            Layout::DefaultGraph,
                            inferred
                                .into_iter()
                                .map(|triple| triple.in_default_graph())
                                .collect(),
                        ),
                    ),
                };
                let data = VersionData {
                    content: crate::engine::Content::fresh(),
                    // A recovery: replay below changes this version's asserted stack in place.
                    asserted_content: crate::engine::AssertedIdentity::fresh(),
                    asserted,
                    inferred,
                    revision: loaded.revision,
                    // Revision 0 holds no commit: every later one is after it.
                    committed_micros: match loaded.revision {
                        0 => Some(0),
                        _ => loaded.committed_micros,
                    },
                    dictionary_len: 0,
                    equality: Default::default(),
                    // No reading is on disk: the store's open installs its own
                    // (`Transaction::install`) before anyone reads.
                    reading: None,
                    certificate: None,
                    canonical: Default::default(),
                    own: Default::default(),
                };
                Version::new(Watch::unwatched(), data)
            }
            None => Version::empty(),
        };
        tracing::debug!(
            seconds = clock.elapsed().as_secs_f64(),
            "recovery: indexes built"
        );

        let wal_dir = wal::wal_dir(root);
        let segments = wal::list_segments(&wal_dir)?;
        let last = segments.len().checked_sub(1);
        if let Some(until) = config.recover_until
            && until < version.revision
        {
            return Err(EngineError::Configuration(format!(
                "the checkpoint is at revision {}, after the requested revision {until}",
                version.revision
            )));
        }
        // A time restore starts from the checkpoint only if every commit in it was made by
        // then: its last commit's time (commit times never go back, `commit_time`) is known
        // and not later (EEV-06).
        if let Some(until) = config.recover_until_micros
            && version.revision > 0
        {
            match version.committed_micros {
                None => {
                    return Err(EngineError::Configuration(format!(
                        "the checkpoint at revision {} has no commit time (format 11 or older, or \
                         a store with commits of unknown time): restore by revision; for restore \
                         by time, export the store as N-Quads and load it into a new data \
                         directory",
                        version.revision
                    )));
                }
                Some(committed) if committed > until => {
                    return Err(EngineError::Configuration(format!(
                        "the checkpoint at revision {} was committed at {committed}, after the \
                         requested time {until} (microseconds since 1970): restore from an \
                         image taken before it",
                        version.revision
                    )));
                }
                Some(_) => {}
            }
        }
        let mut stop = RestoreStop::EndOfLog;
        // What the checkpoint holds, and the segments records were replayed from.
        let covered_through = version.revision;
        let (mut replayed, mut replayed_bytes) = (Vec::new(), 0);
        // The newest segment left in place, which `Wal::open` appends to (known here, not by listing the log again):
        // one covered by the checkpoint included,
        // one the replay removed (a point-in-time cut, a tail without even a header) not.
        let mut newest = None;
        // The newest segment's tail to cut, with its bytes and where it starts.
        let mut tail = None;
        // The newest segment's name where it says that revisions are missing: it holds no record
        // and starts after the next revision, and not only because the segment before it does
        // (`Wal::rotate` names it after `follows`, that one's name).
        let (mut late, mut follows) = (None, 0);
        for (position, (first, path)) in segments.iter().enumerate() {
            if stop != RestoreStop::EndOfLog {
                #[cfg(feature = "fault-points")]
                crate::fault_points::cut_step()?;
                fs::remove_file(path)?;
                continue;
            }
            let mut kept = true;
            // Wholly covered by the checkpoint (F7): its records all come before the next
            // segment's first, which the checkpoint holds, so none is replayed. A release that
            // failed or crashed left it, and damage in it can't cost a record: it never
            // refuses the open. Its intact records' times still raise the store's clock.
            if segments
                .get(position + 1)
                .is_some_and(|(next, _)| *next <= covered_through.saturating_add(1))
            {
                tracing::debug!(segment = %path.display(), "skipped a WAL segment the checkpoint covers");
                let damaged = match wal::read_segment(path) {
                    Ok(contents) => {
                        raised = contents.raised.or(raised);
                        let mut damaged = contents.torn;
                        // A time past what a store keeps is damage here too: not taken.
                        for record in &contents.records {
                            match check_commit_time(record) {
                                Ok(()) => {
                                    store_clock =
                                        store_clock.max(record.committed_micros.unwrap_or(0));
                                }
                                Err(_) => damaged = true,
                            }
                        }
                        damaged
                    }
                    Err(_) => true,
                };
                if damaged {
                    tracing::warn!(segment = %path.display(), "damage in a WAL segment the checkpoint covers: its records are all in the checkpoint, nothing is lost");
                }
                newest = Some(path);
                continue;
            }
            let contents = wal::read_segment(path)?;
            if contents.valid_len > 0 {
                match integers_in_dictionary {
                    None => integers_in_dictionary = Some(contents.integers_in_dictionary),
                    Some(store) if store != contents.integers_in_dictionary => {
                        return Err(EngineError::Corruption(format!(
                            "{} encodes integer-derived literals unlike the rest of the store",
                            path.display()
                        )));
                    }
                    Some(_) => {}
                }
            }
            dictionary.set_integers_in_dictionary(integers_in_dictionary.unwrap_or(false));
            for (index, record) in contents.records.iter().enumerate() {
                if record.revision <= version.revision {
                    check_commit_time(record)?;
                    store_clock = store_clock.max(record.committed_micros.unwrap_or(0));
                    continue; // covered by the checkpoint
                }
                // Past a requested revision, the log ends here whatever follows: the revisions
                // up to it are contiguous, so a gap after them hides none of them.
                let after_revision = config
                    .recover_until
                    .is_some_and(|until| record.revision > until);
                if !after_revision && record.revision != version.revision + 1 {
                    return Err(EngineError::Corruption(format!(
                        "WAL gap: expected revision {}, found {} in {}",
                        version.revision + 1,
                        record.revision,
                        path.display()
                    )));
                }
                // A time cut only after the gap check: a missing record could be one made by then.
                let after_time = match config.recover_until_micros {
                    Some(until) if !after_revision => record.committed_micros.ok_or_else(|| {
                        EngineError::Configuration(format!(
                            "the WAL record at revision {} has no commit time: restore by revision",
                            record.revision
                        ))
                    })? > until,
                    _ => false,
                };
                if after_revision || after_time {
                    stop = if after_revision {
                        RestoreStop::PastRevision
                    } else {
                        // The next revision itself, made later: none before it is missing.
                        late = None;
                        RestoreStop::PastTime
                    };
                    #[cfg(feature = "fault-points")]
                    crate::fault_points::cut_step()?;
                    forget_before_cut(root, &config)?;
                    // Point-in-time restore: the log ends before this record.
                    kept = match index {
                        0 => {
                            fs::remove_file(path)?;
                            false
                        }
                        _ => wal::truncate_segment(path, contents.ends[index - 1])?,
                    };
                    break;
                }
                // Only a kept record's time is checked and raises the clock: one past a cutoff
                // is removed with the rest of the log after it.
                check_commit_time(record)?;
                store_clock = store_clock.max(record.committed_micros.unwrap_or(0));
                replay(
                    &mut version,
                    dictionary,
                    (policy, compaction_memory),
                    record,
                )?;
                let start = index
                    .checked_sub(1)
                    .map_or(wal::HEADER, |i| contents.ends[i]);
                replayed_bytes += contents.ends[index] - start;
                if replayed.last() != Some(&path) {
                    replayed.push(path);
                }
            }
            if contents.torn
                && stop == RestoreStop::EndOfLog
                && config.recover_until == Some(version.revision)
            {
                // The requested revision is reached: the bytes after it, torn or damaged, are
                // past it and cut with the rest of the log after them.
                stop = RestoreStop::PastRevision;
                #[cfg(feature = "fault-points")]
                crate::fault_points::cut_step()?;
                forget_before_cut(root, &config)?;
                kept = wal::truncate_segment(path, contents.valid_len)?;
            } else if contents.torn && stop == RestoreStop::EndOfLog {
                if Some(position) != last {
                    return Err(EngineError::Corruption(format!(
                        "invalid record in {} (not the last segment)",
                        path.display()
                    )));
                }
                let bytes = fs::read(path)?;
                let at = contents.valid_len;
                // Every record that could be lost is past what is recovered.
                let next = version.revision.saturating_add(1);
                let found = tail::classify(&bytes, at as usize, next);
                if let (tail::Tail::Damaged { intact_after }, WalDamage::Refuse) =
                    (&found, config.wal_damage)
                {
                    let after = intact_after.map_or(String::new(), |(offset, revision)| {
                        format!(
                            "; an intact record of revision {revision} follows at byte {offset}"
                        )
                    });
                    return Err(EngineError::Corruption(format!(
                        "damaged WAL record in {} at byte {at}, after revision {}{after}. \
                             The log is left as it is. To open with the log up to revision {} \
                             (the rest copied to {}/), set the WAL damage policy to keep the \
                             prefix (server: store.wal_damage = \"keep-prefix\")",
                        path.display(),
                        version.revision,
                        version.revision,
                        tail::CUT_DIR,
                    )));
                }
                kept = at >= wal::HEADER; // what the cut below leaves
                tail = Some((path, bytes, at, found));
            }
            if kept {
                newest = Some(path);
                let empty = contents.records.is_empty();
                raised = contents.raised.or(raised);
                let next = version.revision.max(follows).saturating_add(1);
                late = (empty && *first > next).then_some(*first);
                follows = if empty { 0 } else { *first };
            }
        }
        // A point-in-time cut removed or truncated segments.
        changed |= stop != RestoreStop::EndOfLog;

        if let Some(until) = config.recover_until
            && version.revision < until
        {
            return Err(EngineError::Configuration(format!(
                "the log ends at revision {}, before the requested revision {until}",
                version.revision
            )));
        }
        // A restore refuses a log with revisions missing, unless it was asked to end at the
        // revision reached; an open goes on from that and says so, until the next commit.
        if let Some(first) = late {
            let reached = version.revision;
            let missing = match (reached + 1, first - 1) {
                (next, last) if next == last => format!("revision {next}"),
                (next, last) => format!("revisions {next} to {last}"),
            };
            let why = format!(
                "{missing} may be missing: the log goes on from revision {reached} in a segment \
                 that starts at {first} and holds no record"
            );
            if restoring && config.recover_until != Some(reached) {
                return Err(EngineError::Configuration(format!(
                    "{why}. Give the log segments between, or accept that with \
                     --until-revision {reached}"
                )));
            }
            if !restoring {
                tracing::warn!("{why}");
            }
        }
        version.dictionary_len = dictionary.len();
        // Nothing is written in the directory before this, but its lock file.
        if let Some(judge) = judge {
            let recovered = std::sync::Arc::new(version);
            let accepted = judge(&crate::engine::recovered_snapshot(&recovered, dictionary));
            if !accepted {
                return Err(EngineError::Refused(root.to_path_buf()));
            }
            version = std::sync::Arc::into_inner(recovered).ok_or_else(|| {
                EngineError::Configuration(
                    "an open's judge kept the snapshot it was asked with".to_owned(),
                )
            })?;
        }
        checkpoint::remove_temporaries(root)?;
        crate::engine::spill::remove_leftovers(root)?;
        // Named in the root: the root's sync after replay (or before the first durable write)
        // names them. One found may itself be a link to a directory elsewhere:
        // the names its resolution reads (the link's holder, its target's chain) join
        // the holders, under the same found-level rule, as the store's records live there.
        // Resolved from where the root's resolution ended (one walk of their common chain).
        let mut found_inside = Vec::new();
        let mut internal = |dir: &Path| -> EngineResult<bool> {
            let made = place::create_store_dir(dir)?;
            if !made && found {
                let name = dir
                    .file_name()
                    .expect("a store's internal directory has a name");
                found_inside.push(name.to_owned());
            }
            Ok(made)
        };
        changed |= internal(&wal_dir)?;
        let archive = config.wal_archive.then(|| wal::archive_dir(root));
        if let Some(archive) = &archive {
            changed |= internal(archive)?;
        }
        if let Some((path, bytes, at, found)) = tail {
            let cut_bytes = (bytes.len() as u64).saturating_sub(at);
            let kept = tail::keep(root, path, &bytes, at)?;
            match found {
                tail::Tail::Torn => {
                    tracing::warn!(segment = %path.display(), offset = at, bytes = cut_bytes, kept = %kept.display(), "cut a torn WAL tail (an append a crash interrupted)");
                }
                tail::Tail::Damaged { intact_after } => tracing::error!(
                    segment = %path.display(),
                    offset = at,
                    bytes = cut_bytes,
                    kept_through_revision = version.revision,
                    intact_after = ?intact_after,
                    kept = %kept.display(),
                    "cut a damaged WAL tail: commits acknowledged after the damage are only in the copy"
                ),
            }
            forget_before_cut(root, &config)?;
            wal::truncate_segment(path, at)?;
            changed = true;
        }
        // The format from here on, chosen before a commit or a checkpoint is written.
        let mut needs_conversion = false;
        let raise = match (config.format, raised) {
            (StoreFormat::Earlier, _) | (StoreFormat::AsFound, None | Some(false)) => false,
            // A restore always looks: its log may be another copy's, or a replica's.
            (_, None | Some(true)) if !restoring => true,
            _ if before_9 => {
                tracing::warn!(dir = %root.display(), "the store has a checkpoint of a format before 9: it is opened as it is, and brought to the new format by the first open after its next checkpoint");
                false
            }
            _ => {
                (version, needs_conversion) = holds_convertible(version, dictionary)?;
                !needs_conversion
            }
        };
        dictionary.set_raised(raise);
        // What was recovered is durable before a new commit is acknowledged (F5): replayed
        // records may be in the page cache only (written under `OsBuffered`, or not synced yet
        // when the process died), and new commits may go to a segment after them. A
        // checkpoint renamed just before the crash, and segments removed or cut, likewise. The
        // root's sync also names the WAL's directory and the archive, found in it above.
        // - What was replayed is synced now: no reader sees content a power loss could undo.
        // - The names (the root's holders, the WAL's directory, the root) are resolved and
        //   synced now if the open changed the store; otherwise before the first durable write
        //   that relies on
        //   them: a commit's record, a checkpoint, a bulk publication, the log served to a
        //   follower (`Wal::settle_names`). Nothing is acknowledged before they are durable.
        for path in &replayed {
            place::sync_file(path)?;
        }
        // The authoritative files reached through links:
        // the checkpoint loaded, each segment replayed, and the newest segment, which
        // `Wal::open` appends to (a covered one included), once: it is often the last replayed.
        let newest = newest.filter(|path| replayed.last() != Some(path));
        let files = checkpoint_path
            .iter()
            .chain(replayed.iter().copied())
            .chain(newest)
            .cloned()
            .collect();
        let names = NamesToResolve {
            root: root.to_path_buf(),
            found,
            found_inside,
            wal_dir: wal_dir.clone(),
            files,
        };
        // Where the open changed the store, they are resolved and synced now, as before; where
        // it found the store and changed nothing, both wait for their first use (D16-548).
        let pending = match changed {
            true => {
                let mut pending = names.resolve()?;
                pending.settle()?;
                pending
            }
            false => wal::PendingNames::deferred(names),
        };
        let integers_in_dictionary = integers_in_dictionary.unwrap_or(false);
        dictionary.set_integers_in_dictionary(integers_in_dictionary);
        let mut wal = Wal::open(
            &wal_dir,
            version.revision + 1,
            config.wal_segment_bytes,
            config.sync,
            wal::segment_magic(integers_in_dictionary, raise),
            archive,
            pending,
        )?;
        wal.bytes_since_checkpoint = replayed_bytes;
        if raise && raised == Some(false) {
            tracing::warn!(
                "The store in {} is now in a new format. Versions up to 1.5.2 can't open it. The way back is a copy of its directory or a backup from before.",
                root.display()
            );
        }
        Ok(Recovered {
            durable: Self {
                root: root.to_path_buf(),
                wal: Mutex::new(wal),
                checkpoint_slot: Mutex::new(()),
                config,
                needs_conversion,
                names_settled: std::sync::atomic::AtomicBool::new(false),
                _lock: lock,
            },
            clock: store_clock.max(version.committed_micros.unwrap_or(0)),
            restore: RestoreReport {
                stop,
                // Revision 0 holds no commit, so it has no commit time to report.
                latest_commit_micros: version.committed_micros.filter(|_| version.revision > 0),
            },
            version,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Syncs the names the open left pending (`Wal::settle_names`), for what relies on them
    /// without appending: the log served to a follower. Takes the WAL's lock only until they
    /// are settled; holds no other lock (call it before taking any).
    pub(crate) fn settle_names(&self) -> EngineResult<()> {
        use std::sync::atomic::Ordering;
        if self.names_settled.load(Ordering::Acquire) {
            return Ok(());
        }
        self.wal.lock().settle_names()?;
        self.names_settled.store(true, Ordering::Release);
        Ok(())
    }
}

/// Whether the recovered `version`, given back, holds a language string without a language that
/// can be made a plain string. One in a triple term nested too deep to be written again can't:
/// it stays, and is told here.
fn holds_convertible(
    version: Version,
    dictionary: &std::sync::Arc<Dictionary>,
) -> EngineResult<(Version, bool)> {
    let version = std::sync::Arc::new(version);
    let snapshot = crate::engine::recovered_snapshot(&version, dictionary);
    let (mut convertible, mut too_deep) = (false, 0);
    for id in snapshot.untagged_language_strings() {
        match snapshot.decode_as_written(id) {
            Err(EngineError::TermTooDeep(_)) => too_deep += 1,
            term => convertible = term?.is_some(),
        }
        if convertible {
            break;
        }
    }
    if !convertible && too_deep > 0 {
        tracing::warn!(
            too_deep,
            "language strings without a language stay in triple terms nested too deep to be written again"
        );
    }
    drop(snapshot);
    let version = std::sync::Arc::into_inner(version).expect("its one snapshot is gone");
    Ok((version, convertible))
}

/// Applies one logged commit to both stacks. Compacts per policy as it goes, within
/// `compaction_memory`, so replaying a long log keeps the run count logarithmic.
fn replay(
    version: &mut Version,
    dictionary: &Dictionary,
    (policy, compaction_memory): (&CompactionPolicy, Option<u64>),
    record: &CommitRecord,
) -> EngineResult<()> {
    // Refuses only what the runs below couldn't count. A right log of any version passes: a
    // commit logs as deleted only statements its stack held.
    let held = [version.asserted.len(), version.inferred.len()];
    if record.counts_after(held).is_none() {
        let (at, before) = (record.revision, version.revision);
        return Err(EngineError::Corruption(format!(
            "log record {at} deletes more statements than there are. A read replica starts again \
             from an empty data directory; restore another store with --until-revision {before}"
        )));
    }
    for (offset, key) in record.keys.iter().enumerate() {
        dictionary.restore_key(record.dictionary_start + offset as u64, key)?;
    }
    let asserted = match record.names_a_graph() {
        true => version.asserted.with_quads_layout_alone(),
        false => version.asserted.clone(),
    };
    let runs = record.runs(asserted.layout());
    version.asserted = asserted;
    for (stack, run) in Stack::ALL.into_iter().zip(runs) {
        let mut index = version.stack(stack).with_run(run);
        while let Some(plan) = policy.plan(index.runs()) {
            let (merged, build) =
                merge_runs_within(&index.runs()[plan.window.clone()], compaction_memory);
            if let (Build::BelowFloor { floor }, Some(memory)) = (build, compaction_memory) {
                warn_below_floor(floor, memory);
            }
            index = index.with_compacted(plan.window, merged);
        }
        *version.stack_mut(stack) = index;
    }
    version.revision = record.revision;
    // The latest of all its commits: a log an earlier binary wrote may step back. A record
    // logged without a time (a version 4 or 5 segment) makes it unknown.
    version.committed_micros = later(version.committed_micros, record.committed_micros);
    Ok(())
}

/// The one warning line of a merge during reopen or restore that found `memory`
/// (`budgets.compaction_memory`) below its floor (`None`: too large to state): such merges
/// run before the engine's counters exist.
fn warn_below_floor(floor: Option<u64>, memory: u64) {
    let floor = floor.map_or_else(|| "more than can be stated".to_owned(), |f| f.to_string());
    tracing::warn!(
        floor = %floor,
        memory,
        "a compaction while the store was reopened or restored was below the floor: one order \
         needs {floor} bytes by a conservative planning bound; budgets.compaction_memory is \
         {memory} bytes. It built one order at a time."
    );
}

/// The latest commit time a store keeps, microseconds since 1970: a checkpoint holds it in 63
/// bits, the 64th marking a version of unknown time. A wall clock reaches it in the year
/// 292,277; only a replicated record or a damaged log can say otherwise.
pub(crate) const MAX_COMMIT_TIME: u64 = (1 << 63) - 1;

/// Refuses a logged record whose commit time is past [`MAX_COMMIT_TIME`]:
/// its time couldn't be kept, and kept short it would read as earlier than it was.
pub(crate) fn check_commit_time(record: &CommitRecord) -> EngineResult<()> {
    match record.committed_micros {
        Some(time) if time > MAX_COMMIT_TIME => Err(EngineError::Corruption(format!(
            "log record {} has a commit time past what a store keeps ({time})",
            record.revision
        ))),
        _ => Ok(()),
    }
}

/// The time of a version that adds a commit made at `commit` to one at `previous`: the later
/// of the two, so it bounds every commit in it; unknown (`None`) if either is.
pub(crate) fn later(previous: Option<u64>, commit: Option<u64>) -> Option<u64> {
    previous
        .zip(commit)
        .map(|(previous, commit)| previous.max(commit))
}

/// The commit time of a revision after one committed at `previous`: the wall clock, in
/// microseconds since 1970, but never before `previous` and never 0 (a checkpoint's
/// "unknown"). So a store's commit times never go back, whatever its clock does, and a
/// version's time is that of its latest commit: one made by a time has every commit before
/// it made by then too (a time restore's cut, EEV-06).
pub(crate) fn commit_time(previous: Option<u64>) -> u64 {
    now_micros().max(previous.unwrap_or(0)).max(1)
}

/// The wall clock, microseconds since 1970 (0 before it).
fn now_micros() -> u64 {
    #[cfg(test)]
    if let Some(at) = fault::CLOCK.get() {
        return at;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_micros() as u64)
}

/// Removes [`DurabilityConfig::forget_on_cut`] from `root`, durably; gone already is fine.
fn forget_before_cut(root: &Path, config: &DurabilityConfig) -> EngineResult<()> {
    let Some(name) = config.forget_on_cut else {
        return Ok(());
    };
    match fs::remove_file(root.join(name)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => sync_dir(root),
    }
}

/// Makes a rename, creation or removal in `dir` durable, on every platform ([`place`]).
pub(crate) fn sync_dir(dir: &Path) -> EngineResult<()> {
    Ok(place::sync_dir(dir)?)
}
