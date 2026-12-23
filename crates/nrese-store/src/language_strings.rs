//! The language strings without a language that a store of an earlier version may hold,
//! `"x"^^rdf:langString` and `"x"^^rdf:dirLangString`: no literals (RDF 1.2 Concepts §3.3).
//! `StoreService::make_plain` makes them plain strings; the open that raises a store to the new
//! format ([`crate::StoreFormat`]) calls it first, once in the store's life.
//!
//! What each changed statement was is kept in `quarantine/converted-<revision>-<time>.jsonl` of
//! the data directory, one [`Entry`] a line, on disk before the commit of that revision. The next
//! open removes a file whose commit never was. The others stay: beside a store that isn't raised
//! yet, they say that its conversion has begun.
//! These statements aren't quarantined: the quarantine lists only its loads' files.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nrese_engine::{EncodedQuad, EngineError, QuadPattern, ReadModel, Snapshot, Transaction};
use nrese_rdf::Quad;
use serde::Serialize;

use crate::error::{StoreError, StoreResult};
use crate::quarantine::DIR;
use crate::shacl::{Introduced, introduced, reported};
use crate::{MutationTicket, ShaclGate, StoreMode, StoreService};

const REASON: &str = "a language string without a language tag";

/// A changed statement. Those with the same `now` became one; where every one of them is
/// `joined`, the store held that statement before.
#[derive(Serialize)]
struct Entry {
    /// The statement in N-Quads, its graph included, whole however long.
    was: String,
    now: String,
    reason: &'static str,
    /// The store held `now` already when this statement was changed.
    joined: bool,
}

/// What the conversion did; its `Display` tells an operator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanguageStringConversion {
    /// The values that are plain strings now: literals, and triple terms that hold one.
    pub converted: usize,
    /// Those that stay: all of them where nothing was changed, else the ones in triple terms
    /// nested too deep to be written again.
    pub left: usize,
    /// Statements that became one the store held already.
    pub joined: u64,
    /// The files that keep the originals, one for each commit.
    pub originals: Vec<PathBuf>,
    /// What the shapes say against each commit, where the SHACL gate is on. It stops nothing.
    pub shacl: Vec<String>,
    /// Why nothing was changed.
    pub unconverted: Option<String>,
}

impl fmt::Display for LanguageStringConversion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const WHAT: &str = "language strings without a language, which RDF doesn't have";
        let (converted, left, joined) = (self.converted, self.left, self.joined);
        if let Some(why) = &self.unconverted {
            return write!(
                f,
                "{left} values in this store are {WHAT}. They stay as they are: {why}. The next open for writing tries again"
            );
        }
        if converted > 0 {
            write!(
                f,
                "{converted} values in this store were {WHAT}. They are now plain strings. {joined} statements became the same as another one. The originals are in"
            )?;
            self.originals
                .iter()
                .try_for_each(|file| write!(f, " {}", file.display()))?;
            write!(f, ". ")?;
        }
        if left > 0 {
            write!(
                f,
                "{left} values are {WHAT}, in triple terms nested too deep to be written again. They stay. "
            )?;
        }
        self.shacl
            .iter()
            .try_for_each(|shacl| write!(f, "Against the shapes: {shacl}. "))
    }
}

impl StoreService {
    /// How many values of the store's asserted statements are language strings without a
    /// language, or triple terms that hold one.
    pub fn untagged_language_strings(&self) -> usize {
        self.engine().snapshot().untagged_language_strings().count()
    }

    /// Makes every language string without a language a plain string, in one commit that no gate
    /// refuses, or in several where one would be larger than the log a store writes between two
    /// checkpoints ([`crate::StoreConfig::checkpoint_after_wal_bytes`], from 1 MiB to 64 MiB, by
    /// which a commit's memory is bounded). The inferences are to be derived again after it, as after
    /// a bulk load. Where the memory doesn't hold the first commit's change, the disk doesn't hold
    /// its originals or the shapes can't be read, nothing changes and the answer says why. A
    /// refusal after a commit, this call's or an earlier one's, and any failure of a commit, is
    /// an error, and the next open goes on from there. Refused on a replica, which gets the
    /// change with a new image; nothing in a store in memory, which no earlier version wrote.
    pub(crate) fn make_plain(&self) -> StoreResult<LanguageStringConversion> {
        self.refuse_on_replica()?;
        let mut done = LanguageStringConversion::default();
        let mut more = self.config().mode == StoreMode::OnDisk;
        let settled = || settle_originals(&self.config().data_dir, self.current_revision());
        let begun = more && settled()?;
        while more {
            more = match self.convert_piece(&mut done) {
                Ok(more) => more,
                Err((false, why)) if !begun && done.originals.is_empty() => {
                    // Later commits aren't this one's; a file that stays says too much, no less.
                    let _ = settled();
                    return Ok(LanguageStringConversion {
                        left: self.untagged_language_strings(),
                        unconverted: Some(why.to_string()),
                        ..Default::default()
                    });
                }
                Err((_, why)) => {
                    return Err(StoreError::Configuration(format!(
                        "making language strings without a language plain strings stopped part \
                         way: {why}. The next start goes on from there"
                    )));
                }
            };
        }
        Ok(done)
    }

    /// Converts what one commit holds and adds it to `done`: whether there may be more. An error
    /// says whether the commit may be in the log; before that, nothing is changed.
    fn convert_piece(
        &self,
        done: &mut LanguageStringConversion,
    ) -> Result<bool, (bool, StoreError)> {
        let tx = self.engine().try_transaction();
        let mut tx = tx.map_err(|why| (false, why.into()))?;
        let base = tx.base().clone();
        if base.untagged_language_strings().next().is_none() {
            return Ok(false);
        }
        let mut piece = done.clone();
        let aside = self.config().data_dir.join(DIR).join("converted.partial");
        let written = self
            .rewrite(&mut tx, &base, &aside, &mut piece)
            .and_then(|more| Ok((more, self.violations(&tx)?)));
        if written.is_err() || tx.pending() == (0, 0) {
            // Never the originals of anything: a full disk gets its room back.
            let _ = fs::remove_file(&aside);
        }
        let (more, shacl) = written.map_err(|why| (false, why))?;
        if tx.pending() != (0, 0) {
            piece.shacl.extend(shacl);
            let placed = place(&aside, base.revision() + 1).map_err(|why| (false, why.into()))?;
            piece.originals.push(placed);
            let writer = tx.writer().expect("a transaction holds the writer slot");
            let withheld = self.invalidate_held(writer, self.ungated_receipt());
            if let Some(withheld) = withheld.map_err(|why| (false, why))? {
                tx.vouch(withheld);
            }
            tx.commit().map_err(|why| (true, why.into()))?;
        }
        *done = piece;
        Ok(more)
    }

    /// Changes in `tx` the statements of `base` that hold such a value, each written to the
    /// originals `aside` first, until they are a commit's worth: whether it stopped there.
    fn rewrite(
        &self,
        tx: &mut Transaction<'_>,
        base: &Snapshot,
        aside: &Path,
        done: &mut LanguageStringConversion,
    ) -> StoreResult<bool> {
        // What a changed statement takes in the log's record: one quad added and one removed, and
        // an inferred one the added takes the place of.
        const CHANGED: u64 = 2 * 32 + 24;
        let due = self.config().checkpoint_after_wal_bytes;
        let bound = due.clamp(1 << 20, 64 << 20);
        let mut bytes = 0;
        tx.charge_pending_to(self.operation_memory())?;
        nrese_engine::place::create_dir_all(aside.parent().expect("in the data directory"))?;
        let mut out = BufWriter::new(File::create(aside)?);
        done.left = 0;
        for object in base.untagged_language_strings() {
            let was = match base.decode_as_written(object) {
                Err(EngineError::TermTooDeep(_)) => None,
                was => was?,
            };
            let plain = |was: nrese_rdf::Term| Some((was.as_ref().untagged_as_plain()?, was));
            let Some((now, was)) = was.and_then(plain) else {
                done.left += 1;
                continue;
            };
            let mut id = None;
            let pattern = QuadPattern {
                object: Some(object),
                ..QuadPattern::all()
            };
            for quad in base.quads_for_pattern_in(ReadModel::Asserted, &pattern) {
                if bytes >= bound && tx.pending() != (0, 0) {
                    out.flush()?;
                    out.get_ref().sync_all()?;
                    return Ok(true);
                }
                let id = *id.get_or_insert_with(|| {
                    if base.lookup(now.as_ref()).is_none() {
                        bytes += now.to_string().len() as u64; // else in the log already
                    }
                    tx.intern_in_place(now.as_ref())
                });
                bytes += CHANGED;
                let joined = !tx.try_insert_encoded(EncodedQuad { object: id, ..quad })?;
                tx.try_remove_encoded(quad)?;
                done.joined += u64::from(joined);
                let decoded = base.decode_quad(quad).ok_or_else(|| {
                    EngineError::Corruption("a statement's term isn't in the dictionary".to_owned())
                })?;
                let line = |object: &nrese_rdf::Term| {
                    let quad = Quad {
                        object: object.clone(),
                        ..decoded.clone()
                    };
                    format!("{quad} .")
                };
                let entry = Entry {
                    was: line(&was),
                    now: line(&now),
                    reason: REASON,
                    joined,
                };
                serde_json::to_writer(&mut out, &entry).map_err(io::Error::from)?;
                out.write_all(b"\n")?;
            }
            done.converted += 1;
        }
        out.flush()?;
        out.get_ref().sync_all()?;
        Ok(false)
    }

    /// What the change in `tx` introduces against the shapes, where the SHACL gate is on.
    fn violations(&self, tx: &Transaction<'_>) -> StoreResult<Option<String>> {
        if self.config().shacl_gate == ShaclGate::Off {
            return Ok(None);
        }
        let resources = nrese_sparql::Resources {
            memory: self.envelope(None),
            ..Default::default()
        };
        let shapes = &self.config().shapes_graph;
        let report = match introduced(tx, shapes, &resources, &MutationTicket::new(), None)? {
            Introduced::Checked(report, _) | Introduced::Unchecked(_, Some((report, _))) => report,
            Introduced::Unchecked(_, None) => return Ok(None),
        };
        Ok((!report.conforms()).then(|| reported(report)))
    }
}

/// Names the originals written `aside` for the commit of `revision`, durably. No commit of that
/// revision was made, so no file of one is there ([`settle_originals`]).
fn place(aside: &Path, revision: u64) -> io::Result<PathBuf> {
    let dir = aside.parent().expect("in the data directory");
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let name = format!("converted-{revision:020}-{}.jsonl", time.as_millis());
    let placed = dir.join(name);
    nrese_engine::place::rename(aside, &placed)?;
    nrese_engine::place::sync_dir(dir)?;
    Ok(placed)
}

/// Whether `data_dir` holds originals of a commit up to revision `reached`, the store's. Those of a
/// later one are of a commit that never was: they are removed, durably.
pub(crate) fn settle_originals(data_dir: &Path, reached: u64) -> io::Result<bool> {
    let dir = data_dir.join(DIR);
    let files = match fs::read_dir(&dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        files => files?,
    };
    let (mut kept, mut removed) = (false, false);
    for file in files {
        let path = file?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let revision = name
            .strip_prefix("converted-")
            .and_then(|rest| rest.split('-').next());
        match revision.map(str::parse::<u64>) {
            Some(Ok(revision)) if revision > reached => {
                fs::remove_file(&path)?;
                removed = true;
            }
            revision => kept |= revision.is_some(),
        }
    }
    if removed {
        nrese_engine::place::sync_dir(&dir)?;
    }
    Ok(kept)
}

#[cfg(test)]
#[path = "language_strings_tests.rs"]
mod tests;
