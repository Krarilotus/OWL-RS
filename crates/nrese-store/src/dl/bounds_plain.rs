//! Whether a transaction's changes keep its base's record of what the reader left out, for its
//! own reads: where all are plain (`nrese_owl::all_plain`), asked of the asserted indexes.

use nrese_engine::{EncodedQuad, Snapshot, TermId, TermKind};
use nrese_owl::EntityKind;
use nrese_owl::plain::{At, Declared, Uses};

use super::{carry, quad_triple, reified, reifiers};

/// How many statements of a class or a property are looked at for one that keeps its kind: the
/// first of its row, as a rule. Past them the read asks the ontology, which is correct.
const STANDING: usize = 4;

/// How many ontologies' nodes are read once for the whole change; where the base has more, each
/// statement's subject is looked up.
const HEADERS: usize = 32;

/// Whether a read of `after`, a transaction's pending state, may take its `base`'s record of what
/// the reader left out, and whether the ontology has keys, for its own: the statements `changed`
/// between them are plain (`nrese_owl::all_plain`), so the pending ontology differs from the
/// base's by assertions and annotations alone. It says nothing of the route or of U1, which such
/// a read doesn't use, and nothing of an equality, by which a plain statement can matter more
/// (`query::by_index`).
///
/// Each lookup is a counted probe asking `stop`, the reading request's ([`carry::Probe`]); one
/// that can't tell declines.
pub(crate) fn keeps_record(
    base: &Snapshot,
    after: &Snapshot,
    changed: &[EncodedQuad],
    stop: &dyn Fn() -> bool,
) -> bool {
    let probe = carry::Probe::of(after, stop);
    let reified = |&[source, ..]: &[TermId; 3]| probe.exists(base, None, source, None);
    let reifiers = reifiers(base).filter(|roles| reified(roles) != Some(false));
    let stated = Pending {
        base,
        after,
        reifiers,
        headers: headers(base, &probe),
        probe,
    };
    nrese_owl::all_plain(changed.iter().copied().map(quad_triple), &stated)
}

/// The nodes typed `owl:Ontology` at `base`; where they aren't few, or not known to be all, the
/// type to ask of each (`rdf:type`, `owl:Ontology`).
fn headers(base: &Snapshot, probe: &carry::Probe<'_>) -> Result<Vec<TermId>, [TermId; 2]> {
    let ontology = nrese_rdf::NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#Ontology");
    let (Some(rdf_type), Some(ontology)) = (probe.rdf_type, base.lookup(ontology.into())) else {
        return Ok(Vec::new());
    };
    (probe.subjects(base, rdf_type, ontology, HEADERS + 1))
        .filter(|nodes| nodes.len() <= HEADERS)
        .ok_or([rdf_type, ontology])
}

/// A `base` and the state `after` a change of it, as `nrese_owl::plain` asks of them.
struct Pending<'a> {
    base: &'a Snapshot,
    probe: carry::Probe<'a>,
    after: &'a Snapshot,
    /// The reifiers' roles; `None` where the base has no reifier.
    reifiers: Option<[TermId; 3]>,
    headers: Result<Vec<TermId>, [TermId; 2]>,
}

impl nrese_owl::Stated for Pending<'_> {
    fn iri(&self, term: u64) -> Option<String> {
        crate::classification::iri(self.after, term)
    }

    fn is_literal(&self, term: u64) -> bool {
        TermId::from_raw(term).kind().is_literal()
    }

    fn declared(&self, name: u64) -> Option<Declared> {
        self.probe.declared(self.base, TermId::from_raw(name))
    }

    fn uses(&self, property: u64, at: At) -> Option<Uses> {
        let state = match at {
            At::Before => self.base,
            At::After => self.after,
        };
        self.probe.uses(state, TermId::from_raw(property))
    }

    fn named(&self, name: u64) -> Option<bool> {
        self.probe.names(self.base, TermId::from_raw(name))
    }

    fn heads_ontology(&self, node: u64) -> bool {
        let node = TermId::from_raw(node);
        match &self.headers {
            Ok(nodes) => nodes.contains(&node),
            Err([rdf_type, ontology]) => {
                let typed = (self.probe).exists(self.base, Some(node), *rdf_type, Some(*ontology));
                typed != Some(false)
            }
        }
    }

    fn reified(&self, triple: [u64; 3]) -> bool {
        let named = |roles| reified(self.base, &self.probe, roles, triple);
        self.reifiers.is_some_and(named)
    }

    fn standing(&self, name: u64, kind: EntityKind) -> Option<Vec<[u64; 3]>> {
        let (base, name) = (self.base, TermId::from_raw(name));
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

/// [`keeps_record`] of what `tx` has changed so far, never stopped.
#[cfg(test)]
pub(crate) fn transaction_keeps_record(tx: &impl nrese_engine::PendingView) -> bool {
    let unlimited = std::sync::Arc::new(nrese_exec::Budget::unlimited());
    let after = tx.pending_snapshot_within(&unlimited).unwrap();
    let changed: Vec<_> = tx.inserted().chain(tx.deleted()).collect();
    keeps_record(tx.base(), &after, &changed, &|| false)
}

fn spo(quads: Vec<EncodedQuad>) -> Vec<[TermId; 3]> {
    (quads.into_iter())
        .map(|q| [q.subject, q.predicate, q.object])
        .collect()
}
