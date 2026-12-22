//! The language strings without a language that a store of an earlier version may hold,
//! `"x"^^rdf:langString` and `"x"^^rdf:dirLangString`: no literals (RDF 1.2 Concepts §3.3).
//! [`StoreService::convert_language_strings`] makes them plain strings in one commit; a store
//! opened for writing calls it before anything is served.
//!
//! What each changed statement was is kept in `quarantine/converted-<revision>.jsonl` of the
//! data directory, one [`Entry`] a line, on disk before the commit of that revision is logged.
//! These statements aren't quarantined: the quarantine lists only its loads' files.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use nrese_engine::{
    EncodedQuad, EngineError, NoteError, QuadPattern, ReadModel, Snapshot, Transaction,
};
use nrese_rdf::Quad;
use serde::Serialize;

use crate::error::StoreResult;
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

/// What [`StoreService::convert_language_strings`] found and did; its `Display` tells an operator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanguageStringConversion {
    /// The values found: literals, and triple terms that hold one.
    pub found: usize,
    /// Those that are plain strings now: not a triple term nested past the store's limit.
    pub converted: usize,
    /// Statements that became one the store held already.
    pub joined: u64,
    /// The file that keeps the originals.
    pub originals: PathBuf,
    /// What the shapes say against the change, where the SHACL gate is on. It stops nothing.
    pub shacl: Option<String>,
    /// Why nothing was changed.
    pub unconverted: Option<String>,
}

impl fmt::Display for LanguageStringConversion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const WHAT: &str = "language strings without a language, which RDF doesn't have";
        let (found, converted, joined) = (self.found, self.converted, self.joined);
        if let Some(why) = &self.unconverted {
            return write!(
                f,
                "{found} values in this store are {WHAT}. They stay as they are: {why}. The next open for writing tries again"
            );
        }
        let originals = self.originals.display();
        write!(
            f,
            "{converted} values in this store were {WHAT}. They are now plain strings. {joined} statements became the same as another one. The originals are in {originals}"
        )?;
        if converted < found {
            write!(
                f,
                ". {} more are nested too deep to be written and stay",
                found - converted
            )?;
        }
        self.shacl
            .iter()
            .try_for_each(|shacl| write!(f, ". Against the shapes: {shacl}"))
    }
}

impl StoreService {
    /// How many values of the store's asserted statements are language strings without a
    /// language, or triple terms that hold one.
    pub fn untagged_language_strings(&self) -> usize {
        self.engine().snapshot().untagged_language_strings().len()
    }

    /// Makes every language string without a language a plain string, in one commit that no gate
    /// refuses. The inferences are to be derived again after it, as after a bulk load. Where the
    /// memory doesn't hold the change or the disk the originals, nothing changes and the answer
    /// says why. Refused on a replica, which takes the change from its primary's log; nothing in
    /// a store in memory, which no earlier version wrote.
    pub fn convert_language_strings(&self) -> StoreResult<LanguageStringConversion> {
        self.refuse_on_replica()?;
        let mut done = LanguageStringConversion::default();
        if self.config().mode == StoreMode::InMemory {
            return Ok(done);
        }
        let mut tx = self.engine().transaction();
        let base = tx.base().clone();
        let found = base.untagged_language_strings();
        done.found = found.len();
        if found.is_empty() {
            return Ok(done);
        }
        let originals = match self.rewrite(&mut tx, &base, &found, &mut done) {
            Ok(originals) if done.converted > 0 => originals,
            Ok(_) => return Ok(done.unchanged("they are nested too deep to be written")),
            Err(error) => return Ok(done.unchanged(error)),
        };
        if self.config().shacl_gate != ShaclGate::Off {
            done.shacl = self.violations(&tx);
        }
        let writer = tx.writer().expect("a transaction holds the writer slot");
        match self.invalidate_held(writer, self.ungated_receipt()) {
            Ok(Some(withheld)) => tx.vouch(withheld),
            Ok(None) => {}
            Err(error) => return Ok(done.unchanged(error)),
        }
        let dir = originals.dir.clone();
        tx.note_commit(Box::new(move |revision| originals.place(revision)));
        match tx.commit() {
            Ok(summary) => done.originals = dir.join(name(summary.revision)),
            Err(EngineError::CommitNoteRefused(error)) => return Ok(done.unchanged(error)),
            Err(error) => return Err(error.into()),
        }
        Ok(done)
    }

    /// Changes in `tx` the statements of `base` whose objects are `found`, each kept in the
    /// originals first.
    fn rewrite(
        &self,
        tx: &mut Transaction<'_>,
        base: &Snapshot,
        found: &[nrese_engine::TermId],
        done: &mut LanguageStringConversion,
    ) -> StoreResult<Originals> {
        tx.charge_pending_to(self.operation_memory())?;
        let originals = Originals::begin(&self.config().data_dir)?;
        let mut out = BufWriter::new(File::create(&originals.aside)?);
        for &object in found {
            let was = base.decode_as_written(object);
            let Some((was, now)) = was.and_then(|was| {
                let now = was.as_ref().untagged_as_plain()?;
                Some((was, now))
            }) else {
                continue;
            };
            let id = match tx.try_intern(now.as_ref()) {
                Err(EngineError::TermTooDeep(_)) => continue,
                id => id?,
            };
            done.converted += 1;
            let pattern = QuadPattern {
                object: Some(object),
                ..QuadPattern::all()
            };
            for quad in base.quads_for_pattern_in(ReadModel::Asserted, &pattern) {
                let joined = !tx.try_insert_encoded(EncodedQuad { object: id, ..quad })?;
                tx.try_remove_encoded(quad)?;
                done.joined += u64::from(joined);
                let decoded = base.decode_quad(quad).ok_or_else(|| {
                    EngineError::Corruption("a statement's term isn't in the dictionary".to_owned())
                })?;
                let line = |object: &nrese_rdf::Term| {
                    let object = object.clone();
                    format!(
                        "{} .",
                        Quad {
                            object,
                            ..decoded.clone()
                        }
                    )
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
        }
        out.flush()?;
        out.get_ref().sync_all()?;
        Ok(originals)
    }

    /// What the change in `tx` introduces against the shapes, or why that isn't known.
    fn violations(&self, tx: &Transaction<'_>) -> Option<String> {
        let resources = nrese_sparql::Resources {
            memory: self.envelope(None),
            ..Default::default()
        };
        let shapes = &self.config().shapes_graph;
        match introduced(tx, shapes, &resources, &MutationTicket::new(), None) {
            Ok(Introduced::Checked(report, _) | Introduced::Unchecked(_, Some((report, _)))) => {
                (!report.conforms()).then(|| reported(report))
            }
            Ok(Introduced::Unchecked(_, None)) => None,
            Err(error) => Some(format!("not checked ({error})")),
        }
    }
}

impl LanguageStringConversion {
    /// The answer where nothing was changed, because of `why`.
    fn unchanged(self, why: impl fmt::Display) -> Self {
        Self {
            found: self.found,
            unconverted: Some(why.to_string()),
            ..Self::default()
        }
    }
}

/// The originals of one conversion: written aside, then placed by its commit's note. Dropped
/// before that, they leave nothing.
struct Originals {
    dir: PathBuf,
    aside: PathBuf,
}

impl Originals {
    fn begin(data_dir: &Path) -> io::Result<Self> {
        let dir = data_dir.join(DIR);
        nrese_engine::place::create_dir_all(&dir)?;
        let aside = dir.join("converted.partial");
        Ok(Self { dir, aside })
    }

    /// Names the file for `revision`, durably. Refused, the file is gone and the log as it was.
    fn place(self, revision: u64) -> Result<(), NoteError> {
        let placed = self.dir.join(name(revision));
        nrese_engine::place::rename(&self.aside, &placed)
            .and_then(|()| nrese_engine::place::sync_dir(&self.dir))
            .map_err(|error| match fs::remove_file(&placed) {
                Err(left) if left.kind() != io::ErrorKind::NotFound => NoteError::Unknown(error),
                _ => NoteError::Refused(error),
            })
    }
}

impl Drop for Originals {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.aside);
        // Only where nothing else is in it.
        let _ = fs::remove_dir(&self.dir);
    }
}

fn name(revision: u64) -> String {
    format!("converted-{revision:020}.jsonl")
}

/// Removes the originals of conversions past `recovered`, the revision a store opened at: their
/// commits aren't in it, so it still holds what they name, and a later commit takes the revision.
pub(crate) fn forget_beyond(data_dir: &Path, recovered: u64) {
    let Ok(files) = fs::read_dir(data_dir.join(DIR)) else {
        return;
    };
    for file in files.flatten() {
        let of = file.file_name().to_str().and_then(|name| {
            let revision = name.strip_prefix("converted-")?.strip_suffix(".jsonl")?;
            revision.parse::<u64>().ok()
        });
        if of.is_some_and(|revision| revision > recovered)
            && let Err(error) = crate::metadata::remove(&file.path())
        {
            tracing::warn!(file = %file.path().display(), %error, "the originals of a conversion that wasn't committed couldn't be removed");
        }
    }
}
