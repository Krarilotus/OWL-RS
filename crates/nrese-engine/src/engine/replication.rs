//! Read replicas (hardware plan H6, step 1): a primary ships its write-ahead log, a replica
//! applies it, commit by commit, and answers queries.
//!
//! - **The primary** serves [`Engine::log_since`]: the committed records after a revision,
//!   read from its log segments (and their archive), as encoded frames. Records leave the
//!   log when a checkpoint covers them, and bulk loads and rematerialisations write a
//!   checkpoint instead of records: a replica asking for what the log no longer holds gets
//!   [`EngineError::LogTruncated`] and starts again from an image
//!   ([`Engine::write_image`]).
//! - **A replica** starts from the primary's image and applies its records in order
//!   ([`Engine::apply_log`]): each becomes a commit here with the primary's revision and
//!   term ids, in its own log too when the replica is durable, so it restarts where it
//!   stopped. It must intern no term of its own (it takes no writes): a record whose
//!   dictionary doesn't continue the replica's is refused, and the replica starts again.
//!
//! Inferred statements come with the records: a replica doesn't reason.

use super::Engine;
use crate::durability::codec::{CommitRecord, Frame, decode_frame, encode_record};
use crate::durability::wal;
use crate::error::{EngineError, EngineResult};

/// How often [`open_segments`] lists the segments again when one moved (archived) or went
/// (released) between listing and opening.
const OPEN_ATTEMPTS: usize = 3;

/// The log segments of the store at `root` that may hold `after + 1` or later, in order, each
/// open. The log is listed before the archive: a segment moves only from the one to the other,
/// so it is seen in at least one; of two copies the log's is read, the only one that grows.
/// Segments are named after their first revision. `None` when they kept moving through every
/// attempt: the log is being cut faster than it is read.
fn open_segments(
    root: &std::path::Path,
    after: u64,
) -> EngineResult<Option<Vec<(std::path::PathBuf, std::fs::File)>>> {
    let mut attempt = 0;
    'list: loop {
        attempt += 1;
        let mut segments = Vec::new();
        for dir in [wal::wal_dir(root), wal::archive_dir(root)] {
            #[cfg(test)]
            if !segments.is_empty() {
                tests::between_the_listings();
            }
            if dir.is_dir() {
                segments.extend(wal::list_segments(&dir)?);
            }
        }
        segments.sort_by_key(|(first, _)| *first);
        segments.dedup_by_key(|(first, _)| *first);
        let start = segments
            .iter()
            .rposition(|(first, _)| *first <= after + 1)
            .unwrap_or(0);
        #[cfg(test)]
        tests::between_listing_and_opening();
        let mut open = Vec::with_capacity(segments.len() - start);
        for (_, path) in segments.drain(start..) {
            match std::fs::File::open(&path) {
                Ok(file) => open.push((path, file)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match attempt < OPEN_ATTEMPTS {
                        true => continue 'list,
                        false => return Ok(None),
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        return Ok(Some(open));
    }
}

/// Records of a primary's log ([`Engine::log_since`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogBatch {
    /// The records' frames, back to back (what [`Engine::apply_log`] takes).
    pub frames: Vec<u8>,
    /// How many records.
    pub records: usize,
    /// The revision of the last record (the asked-for revision if there is none).
    pub last: u64,
    /// The primary's latest revision when the batch was read.
    pub latest: u64,
    /// That version's reading ([`Engine::equality`]): `Some` where its rows are stored over
    /// representatives. For the server to read; no frame or header carries it.
    pub equality: Option<crate::TermId>,
    /// What the version at `latest` holds: a replica that has applied up to `latest` checks
    /// its own against it ([`Engine::log_counts`]).
    pub counts: LogCounts,
}

/// What a version holds, counted: its asserted and inferred statements and the dictionary
/// entries it covers. A replica checks its own against its primary's at the same revision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogCounts {
    /// Asserted statements.
    pub quads: u64,
    /// Inferred statements.
    pub inferred: u64,
    /// Dictionary entries the version covers.
    pub terms: u64,
}

impl LogCounts {
    fn of(version: &super::Version) -> Self {
        Self {
            quads: version.asserted.len(),
            inferred: version.inferred.len(),
            terms: version.dictionary_len,
        }
    }
}

impl LogBatch {
    /// What this batch, the records after `after`, says it carries.
    pub fn expectation(&self, after: u64) -> LogExpectation {
        LogExpectation {
            after,
            records: self.records as u64,
            last: self.last,
            terms: (self.last == self.latest).then_some(self.counts.terms),
        }
    }
}

/// What a log answer says it carries ([`Engine::apply_log`]): the records after revision
/// `after`, `records` of them, the last at revision `last` (`after` without records); and,
/// where the answer reaches its primary's latest revision and says so, `terms`: the
/// dictionary entries that version covers ([`LogCounts::terms`]), where its last record's
/// end. `None` where it says nothing of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogExpectation {
    pub after: u64,
    pub records: u64,
    pub last: u64,
    pub terms: Option<u64>,
}

/// What [`Engine::apply_log`] did: the revision it reached, and whether it stopped before
/// the answer's last record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Applied {
    pub revision: u64,
    pub stopped: bool,
}

impl Engine {
    /// The latest revision and what that version holds, from one version: a replica's side
    /// of [`LogBatch::counts`].
    pub fn log_counts(&self) -> (u64, LogCounts) {
        let version = self.inner.shared.versions.load();
        (version.revision, LogCounts::of(&version))
    }

    /// The committed records after revision `after`, from the write-ahead log and its
    /// archive, as encoded frames: at least one record if there is any, then more while
    /// they fit in `max_bytes`. Empty when `after` is the latest revision.
    /// [`EngineError::LogTruncated`] if the log no longer holds the record after `after`
    /// (a checkpoint covered it, or a bulk load or rematerialisation wrote none); an
    /// in-memory engine has no log at all.
    ///
    /// Only published records go: the batch stops at the revision published when it was
    /// asked for, though the log may already hold a later complete record whose commit
    /// is still syncing (or failed to). The segments are opened before they are read, so
    /// that the log releasing or archiving one meanwhile doesn't take it away.
    pub fn log_since(&self, after: u64, max_bytes: usize) -> EngineResult<LogBatch> {
        let shared = &self.inner.shared;
        // The reading from the same load: the version the batch stops at.
        let version = shared.versions.load();
        let latest = version.revision;
        let mut batch = LogBatch {
            last: after,
            latest,
            equality: version.reading,
            counts: LogCounts::of(&version),
            ..LogBatch::default()
        };
        if after >= latest {
            return Ok(batch);
        }
        let Some(durable) = &shared.durable else {
            return Err(EngineError::LogTruncated { oldest: latest });
        };
        // Nothing leaves the process before the store's names are durable (the deferred
        // sync of 8 Nov): a follower must never hold what a power loss here could undo.
        durable.settle_names()?;
        // Segments that kept moving: the follower starts again from an image, as for a log a
        // checkpoint has covered.
        let Some(segments) = open_segments(durable.root(), after)? else {
            return Err(EngineError::LogTruncated { oldest: latest });
        };
        let mut expected = after + 1;
        let mut oldest = None;
        'segments: for (path, mut file) in segments {
            // The active segment may grow while it is read: its complete records count,
            // up to `latest`.
            let contents = wal::read_open_segment(&mut file, &path)?;
            // A raised store's log from before it was raised isn't served: a replica could stop
            // within a conversion. It starts again from an image.
            if shared.dictionary.raised() && contents.raised != Some(true) {
                continue;
            }
            for record in contents.records {
                oldest.get_or_insert(record.revision);
                if record.revision < expected {
                    continue;
                }
                if record.revision != expected || record.revision > latest {
                    break 'segments;
                }
                let before = batch.frames.len();
                encode_record(&record, &mut batch.frames)?;
                if batch.records > 0 && batch.frames.len() > max_bytes {
                    batch.frames.truncate(before);
                    break 'segments;
                }
                batch.records += 1;
                batch.last = record.revision;
                expected += 1;
            }
        }
        if batch.records == 0 {
            return Err(EngineError::LogTruncated {
                oldest: oldest.map_or(latest, |o| o.saturating_sub(1)),
            });
        }
        Ok(batch)
    }

    /// Applies a primary's log answer ([`Engine::log_since`]) that says it carries
    /// `expected`: its records in order, each as one commit with the primary's revision and
    /// term ids.
    ///
    /// The whole answer is checked first, under the writer slot, with nothing published:
    /// it follows a revision this engine has reached (its records up to this engine's
    /// revision are skipped, as an answer applied twice); the frames are complete records,
    /// nothing else; their revisions are exactly `after + 1 ..= last`, `records` of them;
    /// their dictionary entries follow on from each other; each record's statements name no
    /// dictionary entry at or past its own end; their commit times are ones a
    /// store keeps (`crate::durability::check_commit_time`); where it says what the version
    /// it reaches covers, its last record ends the dictionary there; its dictionary keys pass
    /// every check that doesn't depend on this engine (valid, none twice, each triple term's
    /// references an entry's own, nesting no deeper than any term a store holds). An answer
    /// that isn't what it says is refused ([`EngineError::Corruption`]) with the engine as it
    /// was. Then the first record this engine doesn't have must start the dictionary where
    /// its published version ends: an answer that doesn't is refused
    /// ([`EngineError::LogMismatch`]) with the engine as it was, and the replica starts again
    /// from an image. Then no record this engine doesn't have may delete more statements than
    /// its stack then holds (refused as corruption, the engine as it was). Then the batch's
    /// dictionary entries are restored at once, all or none,
    /// each checked as `Dictionary::restore_key` takes one (an entry this dictionary holds
    /// must be the same key; refused as corruption, the engine as it was). Then the records
    /// are published one by one. `stop` is checked before each:
    /// once it stops, no further record is published ([`Applied::stopped`]). A local
    /// failure on a record (the log's write) leaves the records before it published. On a
    /// poisoned log every answer is refused ([`EngineError::WalPoisoned`]), an empty one too.
    ///
    /// On a Rayon pool thread while the writer slot is held: [`EngineError::SlotBusy`]
    /// (the contract of [`Engine::transaction`]).
    pub fn apply_log(
        &self,
        frames: &[u8],
        expected: &LogExpectation,
        stop: &nrese_exec::stop::StopSource,
    ) -> EngineResult<Applied> {
        self.apply_log_with_certificate(frames, expected, stop, || None)
    }

    /// Like [`Self::apply_log`], attaching a certificate to each new publication. The
    /// factory runs once per record under the writer slot, after the stop check.
    pub fn apply_log_with_certificate(
        &self,
        frames: &[u8],
        expected: &LogExpectation,
        stop: &nrese_exec::stop::StopSource,
        mut certificate: impl FnMut() -> Option<super::Certificate>,
    ) -> EngineResult<Applied> {
        let _slot = self.admit_writer()?;
        let shared = &self.inner.shared;
        if shared.dictionary.raised() {
            // Nothing checks what a log brings against what a raised store promises.
            return Err(EngineError::Configuration(
                "a store in the new format takes no primary's log: open it as a replica".to_owned(),
            ));
        }
        let records = self.checked_batch(frames, expected)?;
        let keys: Vec<&[u8]> = records
            .iter()
            .flat_map(|record| record.keys.iter().map(Vec::as_slice))
            .collect();
        let mut applied = Applied {
            revision: shared.versions.load().revision,
            stopped: false,
        };
        let Some(first) = records.first() else {
            return Ok(applied);
        };
        // Every check of the keys that doesn't depend on this engine, before the boundary: an
        // answer that isn't what it says is never a mismatch.
        crate::term::dictionary::check_logged_keys(first.dictionary_start, &keys)?;
        // What the published version covers: entries past it (a stopped batch's tail) are in
        // memory but not published, and stay so until a record that holds them is.
        let mut published = shared.versions.load().dictionary_len;
        // Records this engine already has (an answer applied again) are skipped; the first
        // it hasn't starts the dictionary where its published version ends, or the answer
        // doesn't continue this engine: its mismatch with its primary.
        let reached = applied.revision;
        if let Some(next) = records.iter().find(|record| record.revision > reached)
            && next.dictionary_start != published
        {
            return Err(EngineError::LogMismatch(format!(
                "record {} starts the dictionary at {}, this engine's published dictionary \
                 ends at {published}",
                next.revision, next.dictionary_start
            )));
        }
        // A primary's record deletes only what is there: checked before anything is logged.
        let counts = LogCounts::of(&shared.versions.load());
        let mut held = [counts.quads, counts.inferred];
        for record in records.iter().filter(|record| record.revision > reached) {
            held = record.counts_after(held).ok_or_else(|| {
                EngineError::Corruption(format!(
                    "a replicated batch has record {} deleting more statements than there are",
                    record.revision
                ))
            })?;
        }
        shared
            .dictionary
            .restore_keys_checked(first.dictionary_start, &keys)?;
        for record in records.iter().filter(|record| record.revision > reached) {
            #[cfg(test)]
            tests::before_record(record.revision);
            if stop.check().is_err() {
                applied.stopped = true;
                break;
            }
            // Within u64: `checked_batch` refused any range that isn't.
            published = published.max(record.dictionary_start + record.keys.len() as u64);
            self.apply_record(record, published, certificate())?;
            applied.revision = record.revision;
        }
        Ok(applied)
    }

    /// The records of `frames` once they are what `expected` says, in order; nothing
    /// changed (the writer slot held).
    fn checked_batch(
        &self,
        frames: &[u8],
        expected: &LogExpectation,
    ) -> EngineResult<Vec<CommitRecord>> {
        let shared = &self.inner.shared;
        let refuse =
            |why: String| Err(EngineError::Corruption(format!("a replicated batch {why}")));
        let revision = shared.versions.load().revision;
        // An answer from before this engine's revision may come again (its records up to
        // here are skipped); one after it would leave a gap.
        if expected.after > revision {
            return refuse(format!(
                "follows revision {}, this engine is at {revision}",
                expected.after
            ));
        }
        let mut records = Vec::new();
        let mut pos = 0;
        loop {
            match decode_frame(&frames[pos..]) {
                Frame::Record(record, used) => {
                    pos += used;
                    records.push(record);
                }
                Frame::End => break,
                Frame::Invalid => {
                    return refuse(format!("holds an invalid log record at byte {pos}"));
                }
            }
        }
        if records.len() as u64 != expected.records {
            return refuse(format!(
                "holds {} records, its answer says {}",
                records.len(),
                expected.records
            ));
        }
        for (offset, record) in records.iter().enumerate() {
            // Revisions from the wire are compared, not added up past u64.
            let Some(at) = expected.after.checked_add(1 + offset as u64) else {
                return refuse(format!(
                    "has record {} past the last revision there is",
                    record.revision
                ));
            };
            if record.revision != at {
                return refuse(format!(
                    "has record {} where revision {at} goes",
                    record.revision
                ));
            }
        }
        let last = records
            .last()
            .map_or(expected.after, |record| record.revision);
        if last != expected.last {
            return refuse(format!(
                "ends at revision {last}, its answer says {}",
                expected.last
            ));
        }
        // Each record's dictionary range ends within u64 (a range from the wire is refused,
        // not added up): checked before anything below adds to it. Its commit time is one a
        // store keeps: refused here, a later record's never leaves an earlier one applied.
        for record in &records {
            crate::durability::check_commit_time(record)?;
            if record
                .dictionary_start
                .checked_add(record.keys.len() as u64)
                .is_none()
            {
                return refuse(format!(
                    "has record {} whose dictionary entries end past u64",
                    record.revision
                ));
            }
        }
        // A record's statements name only entries before its dictionary end: an id at or past
        // it names no entry the record or the dictionary before it holds. Ids that aren't
        // dictionary entries (inline values, the default graph) aren't compared.
        for record in &records {
            let end = record.dictionary_start + record.keys.len() as u64;
            if let Some(id) = entry_at_or_past(record, end) {
                return refuse(format!(
                    "has record {} naming entry {} at or past its dictionary end {end}",
                    record.revision,
                    id.payload()
                ));
            }
        }
        // A primary's records continue each other's dictionary entries.
        for pair in records.windows(2) {
            let ends = pair[0].dictionary_start + pair[0].keys.len() as u64;
            if pair[1].dictionary_start != ends {
                return refuse(format!(
                    "record {} starts the dictionary at {}, the record before ends at {ends}",
                    pair[1].revision, pair[1].dictionary_start
                ));
            }
        }
        // Where the answer says what its primary's latest version covers, its last record
        // ends the dictionary there.
        if let (Some(terms), Some(record)) = (expected.terms, records.last()) {
            let ends = record.dictionary_start + record.keys.len() as u64;
            if ends != terms {
                return refuse(format!(
                    "ends the dictionary at {ends}, its answer says the version it reaches \
                     covers {terms} entries"
                ));
            }
        }
        Ok(records)
    }

    /// One record as a commit, its dictionary entries already restored and the dictionary
    /// published at `dictionary_len` entries (the writer slot held).
    fn apply_record(
        &self,
        record: &CommitRecord,
        dictionary_len: u64,
        certificate: Option<super::Certificate>,
    ) -> EngineResult<()> {
        let shared = &self.inner.shared;
        // Equality classes are found again where `sameAs` statements changed. The record is
        // read as the replica's installed stack is: the records don't carry the primary's
        // reading.
        let same_as = shared.versions.load().reading;
        let regroup = same_as.is_some_and(|same_as| {
            record
                .inserts
                .iter()
                .chain(&record.deletes)
                .any(|q| q.predicate == same_as)
                || record
                    .inferred_inserts
                    .iter()
                    .chain(&record.inferred_deletes)
                    .any(|t| t.predicate == same_as)
        });
        self.inner
            .publish_record(
                record,
                false,
                None,
                dictionary_len,
                regroup,
                same_as,
                certificate,
                None,
                None,
                &None,
            )
            .map(|_| ())
    }
}

/// The first id `record`'s statements name that is a dictionary entry at or past `end`.
fn entry_at_or_past(record: &CommitRecord, end: u64) -> Option<crate::TermId> {
    let quads = record
        .inserts
        .iter()
        .chain(&record.deletes)
        .flat_map(|quad| [quad.subject, quad.predicate, quad.object, quad.graph]);
    let triples = record
        .inferred_inserts
        .iter()
        .chain(&record.inferred_deletes)
        .flat_map(|triple| [triple.subject, triple.predicate, triple.object]);
    quads
        .chain(triples)
        .find(|id| id.kind().is_dictionary() && id.payload() >= end)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use crate::{DurabilityConfig, Engine, EngineConfig, EngineError, SyncPolicy};

    thread_local! {
        /// What a test does between the feed's listing of the segments and its opening them.
        static BETWEEN: RefCell<Option<Box<dyn FnMut()>>> = RefCell::new(None);
    }

    thread_local! {
        /// What a test does before a replicated record is published (its revision).
        static BEFORE_RECORD: RefCell<Option<BeforeRecord>> = RefCell::new(None);
    }

    /// What a test does before a record is published, given its revision.
    type BeforeRecord = Box<dyn FnMut(u64)>;

    pub(super) fn before_record(revision: u64) {
        BEFORE_RECORD.with(|before| {
            if let Some(act) = before.borrow_mut().as_mut() {
                act(revision);
            }
        });
    }

    thread_local! {
        /// What a test does once the feed has listed segments in the first of its two
        /// directories, before it lists the second.
        static BETWEEN_LISTINGS: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    pub(super) fn between_the_listings() {
        if let Some(act) = BETWEEN_LISTINGS.take() {
            act();
        }
    }

    pub(super) fn between_listing_and_opening() {
        BETWEEN.with(|between| {
            if let Some(act) = between.borrow_mut().as_mut() {
                act();
            }
        });
    }

    /// A durable engine with three commits (each in the active segment).
    fn three_commits(dir: &std::path::Path) -> Engine {
        let config = EngineConfig {
            background_maintenance: false,
            durability: DurabilityConfig {
                sync: SyncPolicy::EveryCommit,
                ..DurabilityConfig::default()
            },
            ..EngineConfig::default()
        };
        let engine = Engine::open(dir, config).unwrap();
        for n in 0..3 {
            let mut tx = engine.transaction();
            let quad = nrese_rdf::Quad::new(
                nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/s{n}")),
                nrese_rdf::NamedNode::new_unchecked("http://example.com/p"),
                nrese_rdf::NamedNode::new_unchecked("http://example.com/o"),
                nrese_rdf::GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
            tx.commit().unwrap();
        }
        engine
    }

    /// Segments that move between every listing and opening (the log cut faster than the
    /// feed reads it) send the follower back to an image, as a truncated log does: not an
    /// error of the server's.
    #[test]
    fn segments_that_keep_moving_are_a_truncated_log() {
        let dir = tempfile::tempdir().unwrap();
        let engine = three_commits(dir.path());
        let (wal, archive) = (
            super::wal::wal_dir(dir.path()),
            super::wal::archive_dir(dir.path()),
        );
        std::fs::create_dir_all(&archive).unwrap();
        BETWEEN.with(|between| {
            *between.borrow_mut() = Some(Box::new(move || {
                // Whatever was listed moves: from the log to the archive, or back.
                for (from, to) in [(&wal, &archive), (&archive, &wal)] {
                    let listed = super::wal::list_segments(from).unwrap();
                    if !listed.is_empty() {
                        for (_, path) in listed {
                            std::fs::rename(&path, to.join(path.file_name().unwrap())).unwrap();
                        }
                        return;
                    }
                }
            }));
        });
        let result = engine.log_since(0, 1 << 20);
        BETWEEN.with(|between| *between.borrow_mut() = None);
        assert!(
            matches!(result, Err(EngineError::LogTruncated { .. })),
            "{result:?}"
        );
    }

    /// A segment archived after the feed listed it and before it opened it is found in
    /// the archive.
    #[test]
    fn a_segment_archived_while_the_feed_lists_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let engine = three_commits(dir.path());
        let (wal, archive) = (
            super::wal::wal_dir(dir.path()),
            super::wal::archive_dir(dir.path()),
        );
        let mut once = true;
        BETWEEN.with(|between| {
            *between.borrow_mut() = Some(Box::new(move || {
                if std::mem::take(&mut once) {
                    std::fs::create_dir_all(&archive).unwrap();
                    for (_, path) in super::wal::list_segments(&wal).unwrap() {
                        std::fs::rename(&path, archive.join(path.file_name().unwrap())).unwrap();
                    }
                }
            }));
        });
        let batch = engine.log_since(0, 1 << 20).unwrap();
        BETWEEN.with(|between| *between.borrow_mut() = None);
        assert_eq!((batch.records, batch.last), (3, 3));
    }

    /// Spec (docs/ops/replication.md): a primary that archives its log has every record since
    /// its archive began, also while a checkpoint moves a segment to the archive: one that
    /// moves between the feed's two listings is found. The log is `1[1]`, archived, `2[2]`,
    /// which moves, and `3[3]`.
    #[test]
    fn a_segment_archived_between_the_two_listings_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let small = EngineConfig {
            durability: DurabilityConfig {
                wal_segment_bytes: 1,
                ..durable().durability
            },
            ..durable()
        };
        let engine = Engine::open(dir.path(), small).unwrap();
        for n in 0..3 {
            commit(&engine, n);
        }
        let (wal, archive) = (
            super::wal::wal_dir(dir.path()),
            super::wal::archive_dir(dir.path()),
        );
        std::fs::create_dir_all(&archive).unwrap();
        let moved = move |name: u64| {
            let name = format!("{name:020}.wal");
            std::fs::rename(wal.join(&name), archive.join(&name)).unwrap();
        };
        moved(1);
        BETWEEN_LISTINGS.set(Some(Box::new(move || moved(2))));
        let batch = engine.log_since(1, 1 << 20).unwrap();
        assert!(BETWEEN_LISTINGS.take().is_none(), "the segment moved");
        assert_eq!((batch.records, batch.last), (2, 3));
    }

    /// Spec: where a segment is both in the log and in the archive, the feed reads the log's,
    /// which alone can have grown since the other was copied: here the archive's holds
    /// revisions 1 to 3, the log's 4 too.
    #[test]
    fn of_two_copies_of_a_segment_the_feed_reads_the_logs() {
        let dir = tempfile::tempdir().unwrap();
        let engine = three_commits(dir.path());
        let archive = super::wal::archive_dir(dir.path());
        copy_dir(&super::wal::wal_dir(dir.path()), &archive);
        commit(&engine, 3);
        let batch = engine.log_since(3, 1 << 20).unwrap();
        assert_eq!((batch.records, batch.last), (1, 4));
    }

    fn durable() -> EngineConfig {
        EngineConfig {
            background_maintenance: false,
            durability: DurabilityConfig {
                sync: SyncPolicy::EveryCommit,
                ..DurabilityConfig::default()
            },
            ..EngineConfig::default()
        }
    }

    /// Commit `n`: one statement with a subject of its own (a new dictionary entry).
    fn commit(engine: &Engine, n: u64) {
        let mut tx = engine.transaction();
        let quad = nrese_rdf::Quad::new(
            nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/s{n}")),
            nrese_rdf::NamedNode::new_unchecked("http://example.com/p"),
            nrese_rdf::NamedNode::new_unchecked("http://example.com/o"),
            nrese_rdf::GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
        tx.commit().unwrap();
    }

    /// A primary at revision 4 and an image of it at revision 1 in `image`; the primary's
    /// log after revision 1.
    fn primary_and_image(primary: &std::path::Path, image: &std::path::Path) -> super::LogBatch {
        let engine = Engine::open(primary, durable()).unwrap();
        commit(&engine, 0);
        engine.write_image(image).unwrap();
        for n in 1..4 {
            commit(&engine, n);
        }
        let batch = engine.log_since(1, 1 << 20).unwrap();
        assert_eq!((batch.records, batch.last), (3, 4));
        batch
    }

    fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            match entry.file_type().unwrap().is_dir() {
                true => copy_dir(&entry.path(), &target),
                false => drop(std::fs::copy(entry.path(), &target).unwrap()),
            }
        }
    }

    fn decoded(frames: &[u8]) -> Vec<super::CommitRecord> {
        let mut records = Vec::new();
        let mut pos = 0;
        while let super::Frame::Record(record, used) = super::decode_frame(&frames[pos..]) {
            pos += used;
            records.push(record);
        }
        records
    }

    fn encoded(records: &[super::CommitRecord]) -> Vec<u8> {
        let mut frames = Vec::new();
        for record in records {
            super::encode_record(record, &mut frames).unwrap();
        }
        frames
    }

    /// A stop raised before record 3 of an answer of 2 to 4: record 2 is published, 3 and 4
    /// aren't, now or after a reopen (stop at whole records).
    #[test]
    fn a_stop_before_a_record_publishes_no_further_record() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let replica = Engine::open(image.path(), durable()).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let stop = nrese_exec::stop::StopSource::new(Some(Arc::clone(&flag)), None);
        let raise = Arc::clone(&flag);
        BEFORE_RECORD.with(|before| {
            *before.borrow_mut() = Some(Box::new(move |revision| {
                if revision == 3 {
                    raise.store(true, Ordering::Release);
                }
            }));
        });
        let applied = replica.apply_log(&batch.frames, &batch.expectation(1), &stop);
        BEFORE_RECORD.with(|before| *before.borrow_mut() = None);
        let expected = super::Applied {
            revision: 2,
            stopped: true,
        };
        assert_eq!(applied.unwrap(), expected);
        assert_eq!(replica.stats().revision, 2);
        drop(replica);
        let reopened = Engine::open(image.path(), durable()).unwrap();
        assert_eq!(reopened.stats().revision, 2);
    }

    /// An answer that isn't what it says is refused as such (`EngineError::Corruption`, not
    /// a mismatch with the replica) before anything is published: the replica keeps its
    /// revision and dictionary, also after a reopen. Its keys too: a malformed key, a key
    /// twice, a triple term naming a later entry (its object, a triple term or not), one
    /// naming an entry the answer holds as another kind than that entry's key (its object
    /// or its subject), or a language-tagged key without its separator.
    /// Guard (passes before the check too): an answer that is what it says applies.
    /// Every row is checked.
    #[test]
    fn an_answer_that_is_not_what_it_says_changes_nothing() {
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let all = decoded(&batch.frames);
        assert_eq!(all.len(), 3);
        let expect = |records, last| super::LogExpectation {
            after: 1,
            records,
            last,
            terms: None,
        };
        let mut discontinuous = decoded(&batch.frames);
        discontinuous[1].dictionary_start += 1;
        // A range whose end is past u64 (start u64::MAX, one key), then a
        // keyless record starting at 0.
        let mut past_u64 = decoded(&batch.frames);
        past_u64.truncate(2);
        past_u64[0].dictionary_start = u64::MAX;
        past_u64[0].keys.truncate(1);
        past_u64[1].dictionary_start = 0;
        past_u64[1].keys.clear();
        let mut invalid_suffix = encoded(&all[..1]);
        invalid_suffix.extend_from_slice(b"not a record at all");
        // A valid record, then one whose commit time no store keeps
        // (`durability::MAX_COMMIT_TIME`).
        let mut past_time = decoded(&batch.frames);
        past_time.truncate(2);
        past_time[1].committed_micros = Some(1 << 63);
        let later = super::LogExpectation {
            after: 2,
            records: 2,
            last: 4,
            terms: None,
        };
        // The answer's keys as no log writes them: each record holds one new key.
        let keyed = |edit: &dyn Fn(&mut [super::CommitRecord])| {
            let mut records = decoded(&batch.frames);
            edit(&mut records);
            encoded(&records)
        };
        use crate::{TermId, TermKind};
        let triple_of = |ids: [TermId; 3]| {
            let mut key = Vec::new();
            crate::term::dictionary::triple_key(ids, &mut key);
            key
        };
        let iri = TermId::new(TermKind::Iri, 0);
        let triple = |object: u64| triple_of([iri, iri, TermId::new(TermKind::Triple, object)]);
        // Each record's key is an IRI's.
        let start = all[0].dictionary_start;
        let rows: [(&str, Vec<u8>, super::LogExpectation); 15] = [
            (
                "a term count its last record contradicts",
                batch.frames.clone(),
                super::LogExpectation {
                    terms: Some(all[2].dictionary_start + all[2].keys.len() as u64 + 1),
                    ..expect(3, 4)
                },
            ),
            (
                "a malformed key",
                keyed(&|records| records[1].keys[0] = vec![0xff]),
                expect(3, 4),
            ),
            (
                "a key twice in the answer",
                keyed(&|records| records[1].keys[0] = records[0].keys[0].clone()),
                expect(3, 4),
            ),
            (
                "a triple term naming a later entry",
                keyed(&|records| records[0].keys[0] = triple(start + 2)),
                expect(3, 4),
            ),
            (
                "a triple term whose object in the answer isn't one",
                keyed(&|records| records[1].keys[0] = triple(start)),
                expect(3, 4),
            ),
            (
                "a triple term whose subject in the answer is another kind's",
                keyed(&|records| {
                    records[1].keys[0] =
                        triple_of([TermId::new(TermKind::BlankNode, start), iri, iri]);
                }),
                expect(3, 4),
            ),
            (
                "a triple term whose object, not a triple term, names a later entry",
                keyed(&|records| {
                    records[0].keys[0] =
                        triple_of([iri, iri, TermId::new(TermKind::Iri, start + 2)]);
                }),
                expect(3, 4),
            ),
            (
                "a language-tagged key without its separator",
                keyed(&|records| records[1].keys[0] = b"Len".to_vec()),
                expect(3, 4),
            ),
            (
                "a commit time past its range after a valid record",
                encoded(&past_time),
                expect(2, 3),
            ),
            (
                "a dictionary range ending past u64",
                encoded(&past_u64),
                expect(2, 3),
            ),
            (
                "more records than it says",
                batch.frames.clone(),
                expect(2, 3),
            ),
            (
                "fewer records than it says",
                encoded(&all[..2]),
                expect(3, 4),
            ),
            (
                "an invalid record after a valid one",
                invalid_suffix,
                expect(2, 3),
            ),
            (
                "a record not continuing the dictionary",
                encoded(&discontinuous),
                expect(3, 4),
            ),
            (
                "records after a revision not reached",
                encoded(&all[1..]),
                later,
            ),
        ];
        let stop = nrese_exec::stop::StopSource::none();
        let mut wrong = Vec::new();
        for (index, (row, frames, expected)) in rows.into_iter().enumerate() {
            let dir = primary.path().join(format!("replica-{index}"));
            copy_dir(image.path(), &dir);
            let replica = Engine::open(&dir, durable()).unwrap();
            let before = (replica.stats().revision, replica.stats().dictionary.terms);
            // A panic is this row's failure, not the whole table's.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                replica.apply_log(&frames, &expected, &stop)
            }))
            .unwrap_or_else(|_| Err(EngineError::Configuration("panicked".to_owned())));
            if !matches!(result, Err(EngineError::Corruption(_))) {
                wrong.push(format!("{row}: {result:?}"));
            }
            let after = (replica.stats().revision, replica.stats().dictionary.terms);
            if after != before {
                wrong.push(format!(
                    "{row}: (revision, terms) {before:?} became {after:?}"
                ));
            }
            drop(replica);
            let reopened = Engine::open(&dir, durable()).unwrap();
            let again = (reopened.stats().revision, reopened.stats().dictionary.terms);
            if again != before {
                wrong.push(format!("{row}: after a reopen {again:?}, not {before:?}"));
            }
        }
        let dir = primary.path().join("replica-guard");
        copy_dir(image.path(), &dir);
        let replica = Engine::open(&dir, durable()).unwrap();
        let applied = replica.apply_log(&batch.frames, &batch.expectation(1), &stop);
        if !matches!(
            applied,
            Ok(super::Applied {
                revision: 4,
                stopped: false
            })
        ) {
            wrong.push(format!("an answer that is what it says: {applied:?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec: a batch that is what its answer says, but whose dictionary entries don't
    /// continue the replica's (a range starting past its dictionary's end or before its
    /// published end, keyless or not), is refused as a mismatch (`EngineError::LogMismatch`),
    /// the replica's revision and dictionary as they were.
    #[test]
    fn a_batch_not_continuing_the_replicas_dictionary_is_a_mismatch() {
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let first = |edit: fn(&mut super::CommitRecord)| {
            let mut records = decoded(&batch.frames);
            records.truncate(1);
            edit(&mut records[0]);
            // Its one statement names only an entry before every row's end (the image's
            // predicate): the batch is what it says, and only doesn't continue the replica.
            let p = records[0].inserts[0].predicate;
            records[0].inserts = vec![crate::EncodedQuad::new(
                p,
                p,
                p,
                crate::TermId::DEFAULT_GRAPH,
            )];
            encoded(&records)
        };
        let rows: [(&str, Vec<u8>); 3] = [
            (
                "a keyless record past the dictionary's end",
                first(|record| {
                    record.keys.clear();
                    record.dictionary_start += 1;
                }),
            ),
            (
                "a keyless record before the published end",
                first(|record| {
                    record.keys.clear();
                    record.dictionary_start -= 1;
                }),
            ),
            (
                "a record over an entry held",
                first(|record| record.dictionary_start -= 1),
            ),
        ];
        let expected = super::LogExpectation {
            after: 1,
            records: 1,
            last: 2,
            terms: None,
        };
        let stop = nrese_exec::stop::StopSource::none();
        let mut wrong = Vec::new();
        for (index, (row, frames)) in rows.into_iter().enumerate() {
            let dir = primary.path().join(format!("replica-{index}"));
            copy_dir(image.path(), &dir);
            let replica = Engine::open(&dir, durable()).unwrap();
            let before = (replica.stats().revision, replica.stats().dictionary.terms);
            let result = replica.apply_log(&frames, &expected, &stop);
            if !matches!(result, Err(EngineError::LogMismatch(_))) {
                wrong.push(format!("{row}: {result:?}"));
            }
            let after = (replica.stats().revision, replica.stats().dictionary.terms);
            if after != before {
                wrong.push(format!("{row}: {before:?} became {after:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec: a batch whose keys aren't what a log holds is refused as such
    /// (`EngineError::Corruption`, an error retried) also where its first record starts the
    /// dictionary somewhere other than the replica's published end: every check of a key that
    /// doesn't depend on the replica comes before that comparison. A malformed key, a key
    /// twice, a triple term naming a later entry or one of another kind, a key without its
    /// separator, a chain of triple terms within the batch nesting past the ceiling
    /// (`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`). The replica's revision and dictionary stay as
    /// they were. Guard (passes before the change too): the same batch with its keys as the
    /// log has them is a mismatch. Every row is checked.
    #[test]
    fn a_batch_with_a_malformed_key_is_corruption_where_its_boundary_differs_too() {
        use crate::{TermId, TermKind};
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        // Every record one entry further on: the first starts past the replica's end.
        let shifted = |edit: &dyn Fn(&mut Vec<super::CommitRecord>)| {
            let mut records = decoded(&batch.frames);
            for record in &mut records {
                record.dictionary_start += 1;
            }
            edit(&mut records);
            encoded(&records)
        };
        let start = decoded(&batch.frames)[0].dictionary_start + 1;
        let triple_of = |ids: [TermId; 3]| {
            let mut key = Vec::new();
            crate::term::dictionary::triple_key(ids, &mut key);
            key
        };
        let iri = TermId::new(TermKind::Iri, 0);
        let triple = |object: u64| triple_of([iri, iri, TermId::new(TermKind::Triple, object)]);
        // One record holding a chain of triple terms, each the next one's object: the last
        // one deeper than the ceiling by one.
        let deep = shifted(&|records| {
            records.truncate(1);
            records[0].keys = (0..=nrese_rdf::MAX_TRIPLE_TERM_DEPTH as u64)
                .map(|at| match at {
                    0 => triple_of([iri, iri, iri]),
                    _ => triple(start + at - 1),
                })
                .collect();
        });
        let three = super::LogExpectation {
            after: 1,
            records: 3,
            last: 4,
            terms: None,
        };
        let one = super::LogExpectation {
            records: 1,
            last: 2,
            ..three
        };
        let rows: [(&str, Vec<u8>, &super::LogExpectation); 8] = [
            (
                "a malformed key",
                shifted(&|records| records[1].keys[0] = vec![0xff]),
                &three,
            ),
            (
                "a key twice in the answer",
                shifted(&|records| records[1].keys[0] = records[0].keys[0].clone()),
                &three,
            ),
            (
                "a triple term naming a later entry",
                shifted(&|records| records[0].keys[0] = triple(start + 2)),
                &three,
            ),
            (
                "a triple term whose object in the answer isn't one",
                shifted(&|records| records[1].keys[0] = triple(start)),
                &three,
            ),
            (
                "a triple term whose subject in the answer is another kind's",
                shifted(&|records| {
                    records[1].keys[0] =
                        triple_of([TermId::new(TermKind::BlankNode, start), iri, iri]);
                }),
                &three,
            ),
            (
                "a triple term whose object, not a triple term, names a later entry",
                shifted(&|records| {
                    records[0].keys[0] =
                        triple_of([iri, iri, TermId::new(TermKind::Iri, start + 2)]);
                }),
                &three,
            ),
            (
                "a language-tagged key without its separator",
                shifted(&|records| records[1].keys[0] = b"Len".to_vec()),
                &three,
            ),
            (
                "a chain of triple terms nesting past the ceiling",
                deep,
                &one,
            ),
        ];
        let stop = nrese_exec::stop::StopSource::none();
        // The answer applied to a copy of the image in `dir`: its result, and how the
        // replica's revision and dictionary changed if they did.
        let apply = |dir: &str, frames: &[u8], expected: &super::LogExpectation| {
            let dir = primary.path().join(dir);
            copy_dir(image.path(), &dir);
            let replica = Engine::open(&dir, durable()).unwrap();
            let before = (replica.stats().revision, replica.stats().dictionary.terms);
            let result = replica.apply_log(frames, expected, &stop);
            let after = (replica.stats().revision, replica.stats().dictionary.terms);
            let changed = (after != before).then(|| format!("{before:?} became {after:?}"));
            (result, changed)
        };
        let mut wrong = Vec::new();
        for (index, (row, frames, expected)) in rows.iter().enumerate() {
            let (result, changed) = apply(&format!("replica-{index}"), frames, expected);
            if !matches!(result, Err(EngineError::Corruption(_))) {
                wrong.push(format!("{row}: {result:?}"));
            }
            wrong.extend(changed.map(|changed| format!("{row}: {changed}")));
        }
        let (guard, changed) = apply("replica-guard", &shifted(&|_| {}), &three);
        if !matches!(guard, Err(EngineError::LogMismatch(_))) {
            wrong.push(format!("the boundary alone: {guard:?}"));
        }
        wrong.extend(changed.map(|changed| format!("the boundary alone: {changed}")));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec: a record whose statements name a dictionary entry at or past its own dictionary
    /// end (its start plus its keys) is refused as such (`EngineError::Corruption`, an error
    /// retried), the replica's revision and dictionary as they were: an asserted statement's
    /// object or graph, a deleted statement's subject, an inferred statement's subject, an
    /// inferred deletion's object, a triple term's id; such a statement in the answer's second
    /// record (its first record then unpublished too); and such a statement in an answer whose
    /// dictionary entries also don't continue the replica's (corruption, not the mismatch that
    /// stops a replica following its primary). Guards (pass before the check too): an inline
    /// value, an entry before the record's start, and the answer as the log has it apply, the
    /// replica then holding exactly the image's statements and those the answer's records
    /// insert, each decoding. Every row is checked.
    #[test]
    fn a_record_naming_an_entry_at_or_past_its_dictionary_end_is_corruption() {
        use std::collections::BTreeSet;

        use crate::{EncodedQuad, EncodedTriple, QuadPattern, TermId, TermKind};
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let all = decoded(&batch.frames);
        let first_end = all[0].dictionary_start + all[0].keys.len() as u64;
        let second_end = all[1].dictionary_start + all[1].keys.len() as u64;
        let last_end = all[2].dictionary_start + all[2].keys.len() as u64;
        let edited = |edit: &dyn Fn(&mut Vec<super::CommitRecord>)| {
            let mut records = decoded(&batch.frames);
            edit(&mut records);
            encoded(&records)
        };
        let iri = |entry: u64| TermId::new(TermKind::Iri, entry);
        let answer = batch.expectation(1);
        // The answer with every record's dictionary range one entry later: what it says, but
        // not continuing the replica (the primary's entry count not said: it no longer holds).
        let later = super::LogExpectation {
            terms: None,
            ..answer
        };
        let refused: [(&str, Vec<u8>, &super::LogExpectation); 8] = [
            (
                "an object at its record's dictionary end",
                edited(&|records| records[0].inserts[0].object = iri(first_end)),
                &answer,
            ),
            (
                "a graph past the answer's last entry",
                edited(&|records| records[0].inserts[0].graph = iri(last_end + 5)),
                &answer,
            ),
            (
                "a deleted statement's subject at its record's end",
                edited(&|records| {
                    let mut quad = records[0].inserts[0];
                    quad.subject = iri(first_end);
                    records[0].deletes.push(quad);
                }),
                &answer,
            ),
            (
                "an inferred statement's subject past its record's end",
                edited(&|records| {
                    let quad = records[0].inserts[0];
                    records[0].inferred_inserts.push(EncodedTriple::new(
                        iri(first_end + 1),
                        quad.predicate,
                        quad.object,
                    ));
                }),
                &answer,
            ),
            (
                "an inferred deletion's object past its record's end",
                edited(&|records| {
                    let quad = records[0].inserts[0];
                    records[0].inferred_deletes.push(EncodedTriple::new(
                        quad.subject,
                        quad.predicate,
                        iri(first_end + 1),
                    ));
                }),
                &answer,
            ),
            (
                "a triple term's id at its record's end",
                edited(&|records| {
                    records[0].inserts[0].object = TermId::new(TermKind::Triple, first_end);
                }),
                &answer,
            ),
            (
                "an object at the second record's dictionary end",
                edited(&|records| records[1].inserts[0].object = iri(second_end)),
                &answer,
            ),
            (
                "an object at its record's end, the entries not continuing the replica's",
                edited(&|records| {
                    for record in records.iter_mut() {
                        record.dictionary_start += 1;
                    }
                    records[0].inserts[0].object = iri(first_end + 1);
                }),
                &later,
            ),
        ];
        let applies: [(&str, Vec<u8>); 3] = [
            (
                "an inline value",
                edited(&|records| {
                    records[0].inserts[0].object = TermId::inline_integer(7).unwrap();
                }),
            ),
            (
                "an entry before the record's start",
                edited(&|records| {
                    records[0].inserts[0].object = records[0].inserts[0].predicate;
                }),
            ),
            ("the answer as the log has it", batch.frames.clone()),
        ];
        let stop = nrese_exec::stop::StopSource::none();
        // Every statement `engine` reads, each with its decoding (`None`: not decoded); `None`
        // where the read panics.
        let read = |engine: &Engine| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let snapshot = engine.snapshot();
                snapshot
                    .quads_for_pattern(&QuadPattern::all())
                    .map(|quad| {
                        (
                            quad,
                            snapshot.decode_quad(quad).map(|quad| quad.to_string()),
                        )
                    })
                    .collect::<Vec<_>>()
            }))
            .ok()
        };
        // The answer `frames`, which `expected` describes, applied to a copy of the image in
        // `dir`: its result, how the replica's revision and dictionary changed if they did,
        // the statements it held before, and what it reads after.
        let apply = |dir: &str, frames: &[u8], expected: &super::LogExpectation| {
            let dir = primary.path().join(dir);
            copy_dir(image.path(), &dir);
            let config = EngineConfig {
                replica: true,
                ..durable()
            };
            let replica = Engine::open(&dir, config).unwrap();
            let before = (replica.stats().revision, replica.stats().dictionary.terms);
            let held: BTreeSet<EncodedQuad> = read(&replica)
                .expect("the image reads")
                .into_iter()
                .map(|(quad, _)| quad)
                .collect();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                replica.apply_log(frames, expected, &stop)
            }))
            .unwrap_or_else(|_| Err(EngineError::Configuration("panicked".to_owned())));
            let after = (replica.stats().revision, replica.stats().dictionary.terms);
            let changed = (after != before).then(|| format!("{before:?} became {after:?}"));
            (result, changed, held, read(&replica))
        };
        let mut wrong = Vec::new();
        for (index, (row, frames, expected)) in refused.iter().enumerate() {
            let (result, changed, _, reads) = apply(&format!("replica-{index}"), frames, expected);
            if !matches!(result, Err(EngineError::Corruption(_))) {
                wrong.push(format!("{row}: {result:?}; then {reads:#?}"));
            }
            wrong.extend(changed.map(|changed| format!("{row}: {changed}")));
        }
        for (index, (row, frames)) in applies.iter().enumerate() {
            let (result, _, held, reads) = apply(&format!("guard-{index}"), frames, &answer);
            if !matches!(
                result,
                Ok(super::Applied {
                    revision: 4,
                    stopped: false
                })
            ) {
                wrong.push(format!("{row}: {result:?}; then {reads:#?}"));
            }
            // It holds the image's statements and those the answer's records insert, no other.
            let mut expected = held;
            expected.extend(
                decoded(frames)
                    .iter()
                    .flat_map(|record| record.inserts.iter().copied()),
            );
            let reads = reads.unwrap_or_default();
            let holds: BTreeSet<EncodedQuad> = reads.iter().map(|(quad, _)| *quad).collect();
            if holds != expected {
                wrong.push(format!("{row}: holds {holds:?}, not {expected:?}"));
            }
            wrong.extend(
                reads
                    .iter()
                    .filter(|(_, decoded)| decoded.is_none())
                    .map(|(quad, _)| format!("{row}: {quad:?} doesn't decode")),
            );
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Spec: an answer in which a record deletes more statements than its stack then holds is
    /// refused as such (`EngineError::Corruption`, an error retried), before anything is applied:
    /// the replica's revision, statements and dictionary are as they were, it opens again, and
    /// it then takes the answer as the log has it. Each stack counts by itself: an inferred
    /// deletion with no inference held; three stated deletions with two statements; an inferred
    /// deletion in the answer's second record. Every id is one the record may name. Guards (pass
    /// before the check too): a record deletes what the record before it inserted, stated and
    /// inferred; and an answer that deletes the replica's only statement, taken twice, the
    /// second time skipped. Every row is checked.
    #[test]
    fn a_record_deleting_more_than_there_is_is_corruption() {
        use crate::{EncodedQuad, EncodedTriple};
        type Answer = (Vec<u8>, super::LogExpectation);
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        // The answer after revision 1, its records edited.
        let answer = |edit: &dyn Fn(&mut Vec<super::CommitRecord>)| -> Answer {
            let mut records = decoded(&batch.frames);
            edit(&mut records);
            let expected = super::LogExpectation {
                records: records.len() as u64,
                last: 1 + records.len() as u64,
                terms: None,
                ..batch.expectation(1)
            };
            (encoded(&records), expected)
        };
        let first = decoded(&batch.frames)[0].inserts[0];
        let triple = EncodedTriple::from(first);
        // Three more statements of the first record's terms, none of them held.
        let [s, p, o] = [first.subject, first.predicate, first.object];
        let absent = [[p, p, s], [o, p, s], [o, p, p]]
            .map(|[s, p, o]| EncodedQuad::new(s, p, o, first.graph));
        let stop = nrese_exec::stop::StopSource::none();
        let open = |dir: &std::path::Path| {
            let config = EngineConfig {
                replica: true,
                ..durable()
            };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                Engine::open(dir, config).unwrap()
            }))
            .ok()
        };
        let apply = |replica: &Engine, (frames, expected): &Answer| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                replica.apply_log(frames, expected, &stop)
            }))
            .unwrap_or_else(|_| Err(EngineError::Configuration("panicked".to_owned())))
        };
        let held = |replica: &Engine| {
            let stats = replica.stats();
            (
                stats.revision,
                stats.quads,
                stats.inferred,
                stats.dictionary.terms,
            )
        };
        let right = answer(&|_| {});
        let refused = [
            (
                "an inferred deletion, no inference held",
                answer(&|records| records[0].inferred_deletes.push(triple)),
            ),
            (
                "three stated deletions, two statements",
                answer(&|records| records[0].deletes.extend(absent)),
            ),
            (
                "an inferred deletion in the second record",
                answer(&|records| records[1].inferred_deletes.push(triple)),
            ),
        ];
        let mut wrong = Vec::new();
        for (row, malformed) in &refused {
            let dir = tempfile::tempdir().unwrap();
            copy_dir(image.path(), dir.path());
            let replica = open(dir.path()).expect("the image opens");
            let before = held(&replica);
            let result = apply(&replica, malformed);
            if !matches!(result, Err(EngineError::Corruption(_))) {
                wrong.push(format!("{row}: {result:?}"));
            }
            if held(&replica) != before {
                wrong.push(format!("{row}: {before:?} became {:?}", held(&replica)));
            }
            drop(replica);
            let Some(replica) = open(dir.path()) else {
                wrong.push(format!("{row}: the replica doesn't open again"));
                continue;
            };
            if held(&replica) != before {
                wrong.push(format!("{row}: opened again, {:?}", held(&replica)));
            }
            let result = apply(&replica, &right);
            let whole = super::Applied {
                revision: 4,
                stopped: false,
            };
            if !matches!(result, Ok(applied) if applied == whole) || held(&replica) != (4, 4, 0, 6)
            {
                wrong.push(format!(
                    "{row}, then the right answer: {result:?}, {:?}",
                    held(&replica)
                ));
            }
        }
        let copy = tempfile::tempdir().unwrap();
        copy_dir(image.path(), copy.path());
        let only = open(copy.path())
            .expect("the image opens")
            .snapshot()
            .quads_for_pattern(&crate::QuadPattern::all())
            .next()
            .expect("the image's statement");
        let applies = [
            (
                "deletions of what the record before inserted",
                answer(&|records| {
                    records[0].inferred_inserts.push(absent[0].into());
                    records[1].inferred_deletes.push(absent[0].into());
                    records[1].deletes.push(first);
                }),
                (4, 3, 0, 6),
            ),
            (
                "the only statement deleted, the answer taken twice",
                answer(&|records| {
                    records.truncate(1);
                    records[0].inserts.clear();
                    records[0].deletes.push(only);
                }),
                (2, 0, 0, 4),
            ),
        ];
        for (row, answer, after) in &applies {
            let dir = tempfile::tempdir().unwrap();
            copy_dir(image.path(), dir.path());
            let replica = open(dir.path()).expect("the image opens");
            for time in ["first", "second"] {
                let result = apply(&replica, answer);
                if result.is_err() || held(&replica) != *after {
                    wrong.push(format!(
                        "{row}, the {time} time: {result:?}, {:?}",
                        held(&replica)
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A stopped batch's unpublished tail stays unpublished: records 2 to 4
    /// stopped before 3, then record 3 alone applied, checkpointed and reopened, hold the
    /// dictionary of a replica that applied 2 and 3 without a stop: none of record 4's
    /// entries. Record 3 retried with another key than the one held for it is refused as
    /// corruption (not a mismatch), nothing changed; as it is, it applies.
    #[test]
    fn a_stopped_batch_s_tail_is_not_published_by_a_later_record() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let all = decoded(&batch.frames);
        let terms_after_reopen = |dir: &std::path::Path, engine: Engine| {
            engine.checkpoint().unwrap();
            drop(engine);
            let reopened = Engine::open(dir, durable()).unwrap();
            (reopened.stats().revision, reopened.stats().dictionary.terms)
        };
        // Stopped before record 3, then record 3 alone.
        let stopped_dir = primary.path().join("stopped");
        copy_dir(image.path(), &stopped_dir);
        let stopped = Engine::open(&stopped_dir, durable()).unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let stop = nrese_exec::stop::StopSource::new(Some(Arc::clone(&flag)), None);
        let raise = Arc::clone(&flag);
        BEFORE_RECORD.with(|before| {
            *before.borrow_mut() = Some(Box::new(move |revision| {
                if revision == 3 {
                    raise.store(true, Ordering::Release);
                }
            }));
        });
        let first =
            stopped.apply_log_with_certificate(&batch.frames, &batch.expectation(1), &stop, || {
                Some(Arc::new("record certificate") as super::super::Certificate)
            });
        BEFORE_RECORD.with(|before| *before.borrow_mut() = None);
        assert!(
            matches!(
                first,
                Ok(super::Applied {
                    revision: 2,
                    stopped: true
                })
            ),
            "{first:?}"
        );
        assert_eq!(
            stopped
                .snapshot()
                .certificate()
                .and_then(|certificate| certificate.downcast_ref::<&str>()),
            Some(&"record certificate"),
            "the installed prefix keeps its certificate when a later record stops"
        );
        let none = nrese_exec::stop::StopSource::none();
        let three = super::LogExpectation {
            after: 2,
            records: 1,
            last: 3,
            terms: None,
        };
        // Record 3 with a key other than the one held for it: corruption, a retried error,
        // nothing changed; then record 3 as it is applies.
        let mut other = all[1].clone();
        other.keys[0] = b"Ihttp://example.com/other".to_vec();
        let held_before = (stopped.stats().revision, stopped.stats().dictionary.terms);
        let differing = stopped.apply_log(&encoded(&[other]), &three, &none);
        assert!(
            matches!(differing, Err(EngineError::Corruption(_))),
            "{differing:?}"
        );
        assert_eq!(
            (stopped.stats().revision, stopped.stats().dictionary.terms),
            held_before
        );
        let second = stopped.apply_log(&encoded(&all[1..2]), &three, &none);
        assert!(
            matches!(
                second,
                Ok(super::Applied {
                    revision: 3,
                    stopped: false
                })
            ),
            "{second:?}"
        );
        let held = terms_after_reopen(&stopped_dir, stopped);
        // 2 and 3 without a stop.
        let clean_dir = primary.path().join("clean");
        copy_dir(image.path(), &clean_dir);
        let clean = Engine::open(&clean_dir, durable()).unwrap();
        let two_three = super::LogExpectation {
            after: 1,
            records: 2,
            last: 3,
            terms: None,
        };
        clean
            .apply_log(&encoded(&all[..2]), &two_three, &none)
            .unwrap();
        let expected = terms_after_reopen(&clean_dir, clean);
        assert_eq!(held, expected);
    }

    /// An answer whose revisions run past u64 is refused, not added up:
    /// a replica at revision u64::MAX - 1 (as a restored image can be; here its
    /// published revision is raised in memory) given records at revisions u64::MAX and 0,
    /// `last` 0. Refused as corruption with the replica as it was; nothing reaches its log
    /// (the reopened replica is at its logged revision, its dictionary unchanged).
    #[test]
    fn an_answer_whose_revisions_run_past_u64_is_refused() {
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let replica = Engine::open(image.path(), durable()).unwrap();
        let logged = (replica.stats().revision, replica.stats().dictionary.terms);
        let high = u64::MAX - 1;
        replica.inner.shared.versions.publish(|current| {
            let data = super::super::VersionData {
                revision: high,
                certificate: None,
                ..current.copy_data()
            };
            super::super::Version::new(super::super::Watch::Keep(current), data)
        });
        let mut records = decoded(&batch.frames);
        records.truncate(2);
        records[0].revision = u64::MAX;
        records[1].revision = 0;
        let expected = super::LogExpectation {
            after: high,
            records: 2,
            last: 0,
            terms: None,
        };
        let stop = nrese_exec::stop::StopSource::none();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            replica.apply_log(&encoded(&records), &expected, &stop)
        }));
        assert!(
            matches!(result, Ok(Err(EngineError::Corruption(_)))),
            "{:?}",
            result.as_ref().map_err(|_| "panicked")
        );
        assert_eq!(replica.stats().revision, high);
        assert_eq!(replica.stats().dictionary.terms, logged.1);
        drop(replica);
        let reopened = Engine::open(image.path(), durable()).unwrap();
        assert_eq!(
            (reopened.stats().revision, reopened.stats().dictionary.terms),
            logged
        );
    }

    /// Spec: a read replica's engine (`EngineConfig::replica`) refuses local content
    /// (`EngineError::ReplicaWrite`): a writer, a bulk
    /// load adding or replacing, a rematerialisation, and new system vocabulary. After each
    /// refusal the same engine holds its revision, statements and dictionary entries as
    /// before, and then applies its primary's next records.
    #[test]
    fn a_replica_refuses_local_content_and_applies_its_primarys_next_records() {
        use crate::BulkMode;
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        let config = EngineConfig {
            replica: true,
            ..durable()
        };
        let replica = Engine::open(image.path(), config).unwrap();
        let held = |engine: &Engine| {
            let stats = engine.stats();
            (
                stats.revision,
                stats.quads,
                stats.inferred,
                stats.dictionary.terms,
            )
        };
        let before = held(&replica);
        assert_eq!(
            (before.0, before.1),
            (1, 1),
            "the image's revision and statement"
        );
        let refused = |what: &str, result: Result<(), EngineError>| {
            assert!(
                matches!(result, Err(EngineError::ReplicaWrite)),
                "{what}: {result:?}"
            );
            assert_eq!(held(&replica), before, "{what}: the replica as it was");
        };
        refused("a writer", replica.try_transaction().map(drop));
        for mode in [BulkMode::Append, BulkMode::Replace] {
            refused(
                &format!("a bulk load, {mode:?}"),
                replica.try_bulk_load(mode).map(drop),
            );
        }
        refused(
            "a rematerialisation",
            replica.try_rematerialisation().map(drop),
        );
        let name = nrese_rdf::NamedNode::new_unchecked("http://example.com/vocabulary");
        #[allow(clippy::disallowed_methods)] // asked for its refusal
        refused(
            "system vocabulary",
            replica
                .intern_system_vocabulary([name.as_ref().into()])
                .map(drop),
        );
        let stop = nrese_exec::stop::StopSource::none();
        let applied = replica.apply_log(&batch.frames, &batch.expectation(1), &stop);
        assert_eq!(applied.unwrap().revision, 4, "the primary's records");
        let after = held(&replica);
        assert_eq!((after.0, after.1), (4, 4), "revision and statements");
    }

    /// Spec: a read replica's engine gives no writer, and says so before anything enters its
    /// dictionary: a transaction is refused (`EngineError::ReplicaWrite`), one taken only if
    /// the slot is free isn't there, and the forms that can't refuse panic with the refusal's
    /// sentence. The primary's next records, which bring terms, then apply. Whoever is given a
    /// writer uses it here: a term of its own would take the place of the primary's next one.
    #[test]
    fn a_replica_gives_no_writer_and_takes_its_primarys_next_terms() {
        use crate::Transaction;
        type Take = for<'e> fn(&'e Engine) -> Result<Transaction<'e>, String>;
        let (primary, image) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let batch = primary_and_image(primary.path(), image.path());
        fn caught<'e>(take: impl FnOnce() -> Transaction<'e>) -> Result<Transaction<'e>, String> {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(take)).map_err(|panic| {
                let text = panic.downcast_ref::<String>();
                text.cloned().unwrap_or_default()
            })
        }
        #[allow(clippy::disallowed_methods)] // asked for its refusal
        let rows: [(&str, Take); 4] = [
            ("try_transaction", |engine| {
                engine.try_transaction().map_err(|error| error.to_string())
            }),
            ("transaction_if_idle", |engine| {
                let none = || EngineError::ReplicaWrite.to_string();
                engine.transaction_if_idle().ok_or_else(none)
            }),
            ("transaction", |engine| caught(|| engine.transaction())),
            ("speculative_shared", |engine| {
                caught(|| engine.speculative_shared())
            }),
        ];
        let stop = nrese_exec::stop::StopSource::none();
        let mut wrong = Vec::new();
        for (row, take) in rows {
            let dir = tempfile::tempdir().unwrap();
            copy_dir(image.path(), dir.path());
            let config = EngineConfig {
                replica: true,
                ..durable()
            };
            let replica = Engine::open(dir.path(), config).unwrap();
            let before = replica.stats().dictionary.terms;
            match take(&replica) {
                Ok(tx) => {
                    let own = nrese_rdf::NamedNode::new_unchecked("http://example.com/own");
                    tx.intern(own.as_ref().into());
                    wrong.push(format!("{row}: a writer"));
                }
                Err(why) if why.starts_with(&EngineError::ReplicaWrite.to_string()) => {}
                Err(why) => wrong.push(format!("{row}: {why:?}")),
            }
            if replica.stats().dictionary.terms != before {
                wrong.push(format!("{row}: a term of its own in the dictionary"));
            }
            let next = replica.apply_log(&batch.frames, &batch.expectation(1), &stop);
            if next.is_err() || replica.stats().revision != 4 {
                wrong.push(format!("{row}, the primary's next records: {next:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
