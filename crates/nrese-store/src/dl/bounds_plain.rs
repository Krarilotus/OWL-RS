//! Whether a transaction's changes keep its base's record of what the reader left out, for its
//! own reads: where all are plain (`nrese_owl::all_plain`), asked of the asserted indexes.

use std::sync::Arc;

use nrese_engine::{EncodedQuad, PendingView, Snapshot, TermId, TermKind};
use nrese_owl::EntityKind;
use nrese_owl::plain::{At, Declared, Uses};

use super::{carry, header, iri, quad_triple, reified, reifiers};

/// How many statements of a class or a property are looked at for one that keeps its kind: the
/// first of its row, as a rule. Past them the read asks the ontology, which is correct.
const STANDING: usize = 4;

/// How many ontologies' nodes are read once for the whole change; where the base has more, each
/// statement's subject is looked up.
const HEADERS: usize = 32;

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
    let (base, probe) = (tx.base(), carry::Probe::of(&pending, stop));
    let reified = |&[source, ..]: &[TermId; 3]| probe.exists(base, None, source, None);
    let reifiers = reifiers(base).filter(|roles| reified(roles) != Some(false));
    let stated = Pending {
        tx,
        after: &pending,
        reifiers,
        headers: headers(tx, &probe),
        probe,
    };
    let changed = tx.inserted().chain(tx.deleted());
    nrese_owl::all_plain(changed.map(quad_triple), &stated)
}

/// The nodes typed `owl:Ontology` at `tx`'s base, where they are few and known to be all.
fn headers(tx: &impl PendingView, probe: &carry::Probe<'_>) -> Option<Vec<TermId>> {
    let ontology = nrese_rdf::NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#Ontology");
    let (Some(rdf_type), Some(ontology)) = (probe.rdf_type, tx.lookup(ontology.into())) else {
        return Some(Vec::new());
    };
    let nodes = probe.subjects(tx.base(), rdf_type, ontology, HEADERS + 1)?;
    (nodes.len() <= HEADERS).then_some(nodes)
}

/// `tx`'s base and the state `after` its changes, as `nrese_owl::plain` asks of them.
struct Pending<'a, T> {
    tx: &'a T,
    probe: carry::Probe<'a>,
    after: &'a Snapshot,
    /// The reifiers' roles; `None` where the base has no reifier.
    reifiers: Option<[TermId; 3]>,
    headers: Option<Vec<TermId>>,
}

impl<T: PendingView> nrese_owl::Stated for Pending<'_, T> {
    fn iri(&self, term: u64) -> Option<String> {
        iri(self.tx, term)
    }

    fn is_literal(&self, term: u64) -> bool {
        TermId::from_raw(term).kind().is_literal()
    }

    fn declared(&self, name: u64) -> Option<Declared> {
        self.probe.declared(self.tx.base(), TermId::from_raw(name))
    }

    fn uses(&self, property: u64, at: At) -> Option<Uses> {
        let state = match at {
            At::Before => self.tx.base(),
            At::After => self.after,
        };
        self.probe.uses(state, TermId::from_raw(property))
    }

    fn named(&self, name: u64) -> Option<bool> {
        self.probe.names(self.tx.base(), TermId::from_raw(name))
    }

    fn heads_ontology(&self, node: u64) -> bool {
        match &self.headers {
            Some(nodes) => nodes.contains(&TermId::from_raw(node)),
            None => header(self.tx, &self.probe, node),
        }
    }

    fn reified(&self, triple: [u64; 3]) -> bool {
        let named = |roles| reified(self.tx.base(), &self.probe, roles, triple);
        self.reifiers.is_some_and(named)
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
