//! The language strings without a language that a store of an earlier version may hold,
//! `"x"^^rdf:langString` and `"x"^^rdf:dirLangString`: no literals (RDF 1.2 Concepts §3.3).
//! [`StoreService::convert_language_strings`] makes them plain strings in one commit; a store
//! opened for writing calls it before anything is served.
//!
//! What each changed statement was is kept in `quarantine/converted-<revision>-<time>.jsonl` of
//! the data directory, one [`Entry`] a line, on disk before the commit of that revision. Nothing
//! replaces or removes such a file: after a crash or a failed try, two can list one statement.
//! These statements aren't quarantined: the quarantine lists only its loads' files.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nrese_engine::{EncodedQuad, EngineError, QuadPattern, ReadModel, Snapshot, Transaction};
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
        if converted > 0 {
            let originals = self.originals.display();
            write!(
                f,
                "{converted} values in this store were {WHAT}. They are now plain strings. {joined} statements became the same as another one. The originals are in {originals}. "
            )?;
        }
        if converted < found {
            write!(
                f,
                "{} values are {WHAT}, in triple terms nested too deep to be written again. They stay. ",
                found - converted
            )?;
        }
        self.shacl
            .iter()
            .try_for_each(|shacl| write!(f, "Against the shapes: {shacl}"))
    }
}

impl StoreService {
    /// How many values of the store's asserted statements are language strings without a
    /// language, or triple terms that hold one.
    pub fn untagged_language_strings(&self) -> usize {
        self.engine().snapshot().untagged_language_strings().count()
    }

    /// Makes every language string without a language a plain string, in one commit that no gate
    /// refuses. The inferences are to be derived again after it, as after a bulk load. Where the
    /// memory doesn't hold the change, the disk doesn't hold the originals or the shapes can't be
    /// read, nothing changes and the answer says why. Refused on a replica, which takes the change from its primary's log; nothing in
    /// a store in memory, which no earlier version wrote.
    pub fn convert_language_strings(&self) -> StoreResult<LanguageStringConversion> {
        self.refuse_on_replica()?;
        let mut done = LanguageStringConversion::default();
        if self.config().mode == StoreMode::InMemory {
            return Ok(done);
        }
        let mut tx = self.engine().transaction();
        let base = tx.base().clone();
        if base.untagged_language_strings().next().is_none() {
            return Ok(done);
        }
        let aside = self.config().data_dir.join(DIR).join("converted.partial");
        let written = self
            .rewrite(&mut tx, &base, &aside, &mut done)
            .and_then(|()| self.violations(&tx))
            .map(|shacl| done.shacl = shacl);
        if written.is_err() || done.converted == 0 {
            // Never the originals of anything: a full disk gets its room back.
            let _ = fs::remove_file(&aside);
            return Ok(match written {
                Ok(()) => done,
                Err(error) => LanguageStringConversion::unchanged(&base, error),
            });
        }
        let writer = tx.writer().expect("a transaction holds the writer slot");
        let ready = place(&aside, base.revision() + 1)
            .map_err(Into::into)
            .and_then(|placed| {
                done.originals = placed;
                self.invalidate_held(writer, self.ungated_receipt())
            });
        match ready {
            Ok(Some(withheld)) => tx.vouch(withheld),
            Ok(None) => {}
            Err(error) => return Ok(LanguageStringConversion::unchanged(&base, error)),
        }
        tx.commit()?;
        Ok(done)
    }

    /// Changes in `tx` the statements of `base` that hold such a value, each written to the
    /// originals `aside` first.
    fn rewrite(
        &self,
        tx: &mut Transaction<'_>,
        base: &Snapshot,
        aside: &Path,
        done: &mut LanguageStringConversion,
    ) -> StoreResult<()> {
        tx.charge_pending_to(self.operation_memory())?;
        nrese_engine::place::create_dir_all(aside.parent().expect("in the data directory"))?;
        let mut out = BufWriter::new(File::create(aside)?);
        for object in base.untagged_language_strings() {
            done.found += 1;
            let was = match base.decode_as_written(object) {
                Err(EngineError::TermTooDeep(_)) => continue,
                was => was?,
            };
            let plain = |was: nrese_rdf::Term| Some((was.as_ref().untagged_as_plain()?, was));
            let Some((now, was)) = was.and_then(plain) else {
                continue;
            };
            let id = tx.intern_in_place(now.as_ref());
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
        }
        out.flush()?;
        Ok(out.get_ref().sync_all()?)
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

impl LanguageStringConversion {
    /// The answer where nothing of `base` was changed, because of `why`.
    fn unchanged(base: &Snapshot, why: impl fmt::Display) -> Self {
        Self {
            found: base.untagged_language_strings().count(),
            unconverted: Some(why.to_string()),
            ..Self::default()
        }
    }
}

/// Names the originals written `aside` for the commit of `revision`, durably, by a name no file
/// has. The caller holds the writer slot, so no other conversion takes it meanwhile.
fn place(aside: &Path, revision: u64) -> io::Result<PathBuf> {
    let dir = aside.parent().expect("in the data directory");
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let stem = format!("converted-{revision:020}-{}", time.as_millis());
    let mut placed = dir.join(format!("{stem}.jsonl"));
    let mut taken = 0;
    while placed.try_exists()? {
        taken += 1;
        placed = dir.join(format!("{stem}-{taken}.jsonl"));
    }
    nrese_engine::place::rename(aside, &placed)?;
    nrese_engine::place::sync_dir(dir)?;
    Ok(placed)
}
