//! Whether a transaction's changes keep its base's record of what the reader left out, for its
//! own reads: where all are plain (`nrese_owl::all_plain`), asked of the asserted indexes.

use std::sync::Arc;

use nrese_engine::{EncodedQuad, PendingView, Snapshot, TermId, TermKind};
use nrese_owl::EntityKind;

use super::{carry, header, iri, quad_triple, reified, reifiers};

/// How many statements of a class or a property are looked at for one that keeps its kind: the
/// first of its row, as a rule. Past them the read asks the ontology, which is correct.
const STANDING: usize = 4;

/// Whether a read of `tx`'s pending state may take its base's record of what the reader left
/// out, and whether the ontology has keys, for its own: the statements it changes are plain
/// (`nrese_owl::all_plain`), so the pending ontology differs from the base's by assertions and
/// annotations alone. It says nothing of the route or of U1, which such a read doesn't use, and
/// nothing of an equality, by which a plain statement can matter more (`query::by_index`).
///
/// Each lookup is a counted probe asking `stop`, the reading request's ([`carry::Probe`]); one
/// that can't tell declines. `budget` pays for the pending snapshot, which the request's view
/// then shares.
pub(crate) fn keeps_record(
    tx: &impl PendingView,
    budget: &Arc<nrese_exec::Budget>,
    stop: &dyn Fn() -> bool,
) -> bool {
    let Ok(pending) = tx.pending_snapshot_within(budget) else {
        return false;
    };
    let stated = Pending {
        tx,
        probe: carry::Probe::of(&pending, stop),
        after: &pending,
        reifiers: reifiers(tx.base()),
    };
    let changed = tx.inserted().chain(tx.deleted());
    nrese_owl::all_plain(changed.map(quad_triple), &stated)
}

/// `tx`'s base and the state `after` its changes, as `nrese_owl::plain` asks of them.
struct Pending<'a, T> {
    tx: &'a T,
    probe: carry::Probe<'a>,
    after: &'a Snapshot,
    reifiers: Option<[TermId; 3]>,
}

impl<T: PendingView> nrese_owl::Stated for Pending<'_, T> {
    fn iri(&self, term: u64) -> Option<String> {
        iri(self.tx, term)
    }

    fn is_literal(&self, term: u64) -> bool {
        TermId::from_raw(term).kind().is_literal()
    }

    fn declared(&self, name: u64, kind: EntityKind) -> Option<bool> {
        (self.probe).is_declared(self.tx.base(), TermId::from_raw(name), kind)
    }

    fn reads_as_data(&self, property: u64) -> Option<bool> {
        (self.probe).property_kind(self.after, TermId::from_raw(property))
    }

    fn named(&self, name: u64) -> Option<bool> {
        self.probe.names(self.tx.base(), TermId::from_raw(name))
    }

    fn heads_ontology(&self, node: u64) -> Option<bool> {
        Some(header(self.tx, &self.probe, node))
    }

    fn reified(&self, triple: [u64; 3]) -> Option<bool> {
        let named = |roles| reified(self.tx.base(), &self.probe, roles, triple);
        Some(self.reifiers.is_some_and(named))
    }

    fn standing(&self, name: u64, kind: EntityKind) -> Option<Vec<[u64; 3]>> {
        let (base, name) = (self.tx.base(), TermId::from_raw(name));
        let of = |low, high| self.probe.values(base, name, low, high, STANDING);
        let found: Vec<[TermId; 3]> = match kind {
            EntityKind::Class => {
                let Some(rdf_type) = self.probe.rdf_type else {
                    return Some(Vec::new());
                };
                let members = self.probe.subjects(base, rdf_type, name, STANDING)?;
                members.into_iter().map(|s| [s, rdf_type, name]).collect()
            }
            EntityKind::ObjectProperty => spo(of(TermKind::Iri, TermKind::Iri)?),
            // Triple terms lie between the literals: `nrese_owl` tells them apart.
            EntityKind::DataProperty => spo(of(TermKind::String, TermKind::DerivedInteger)?),
            _ => spo(of(TermKind::Iri, TermKind::DerivedInteger)?),
        };
        let stays = |&[s, p, o]: &[TermId; 3]| {
            self.probe.exists(self.after, Some(s), p, Some(o)) == Some(true)
        };
        let standing = found.into_iter().filter(stays);
        Some(standing.map(|triple| triple.map(TermId::raw)).collect())
    }
}

fn spo(quads: Vec<EncodedQuad>) -> Vec<[TermId; 3]> {
    (quads.into_iter())
        .map(|q| [q.subject, q.predicate, q.object])
        .collect()
}
