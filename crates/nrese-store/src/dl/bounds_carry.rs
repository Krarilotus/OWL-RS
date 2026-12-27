//! Asserted index witnesses used to carry the DL reader's decisions to a new revision.
//!
//! Every probe here is a counted read ([`nrese_engine::CountedSnapshot`]) allowed at most
//! [`PROBE_UNITS`] of work, the commit's stop asked as it counts: it proves what it is asked,
//! or answers `None`, unknown, and the carry-over then reads the store. A pending state's
//! deleted keys are work a scan passes (`nrese_engine::visit`), so a commit that deletes many
//! statements of one row makes no probe longer than the allowance.

use std::cell::Cell;

use nrese_engine::quad::Permutation;
use nrese_engine::{
    CountedSnapshot, EncodedQuad, QuadPattern, ReadModel, Snapshot, Stopped, TermId, TermKind,
    Visitor,
};
use nrese_owl::EntityKind;
use nrese_owl::mapping::{
    BUILTIN_LOGICAL_PROPERTIES, OBJECT_PROPERTY_CHARACTERISTIC_CLASSES, UseKindFacts, reads_uses,
    use_kind,
};
use nrese_owl::plain::{Declared, Uses};
use nrese_rdf::{NamedNodeRef, Term};

use super::{OWL_SAME_AS, RDF_TYPE};

/// The work, in the engine's counted units, one probe may do before it answers unknown:
/// a seek's searches and the first keys it passes, with room for a few hundred deleted ones.
/// Past it the commit reads the store, which is correct; it bounds no run.
const PROBE_UNITS: u64 = 1024;

fn lookup(snapshot: &Snapshot, iri: &str) -> Option<TermId> {
    snapshot.lookup(NamedNodeRef::new_unchecked(iri).into())
}

/// A commit's probes: the ids they name, looked up once in its pending state, whose
/// vocabulary holds the base's (an id the base lacks finds nothing there), and the commit's
/// stop, which every probe asks as it counts.
pub(super) struct Probe<'a> {
    pub(super) rdf_type: Option<TermId>,
    pub(super) same_as: Option<TermId>,
    /// The mapper's declaring classes ([`nrese_owl::DECLARATION_KINDS`]), each with its kind.
    declaring: Vec<(TermId, EntityKind)>,
    object_only: Vec<TermId>,
    built_in: Vec<(TermId, EntityKind)>,
    stop: &'a dyn Fn() -> bool,
}

impl<'a> Probe<'a> {
    pub(super) fn of(pending: &Snapshot, stop: &'a dyn Fn() -> bool) -> Self {
        let ids = |iris: &[(&str, EntityKind)]| {
            let found = iris
                .iter()
                .map(|&(iri, kind)| Some((lookup(pending, iri)?, kind)));
            found.flatten().collect()
        };
        Self {
            rdf_type: lookup(pending, RDF_TYPE),
            same_as: lookup(pending, OWL_SAME_AS),
            declaring: ids(&nrese_owl::DECLARATION_KINDS),
            object_only: (OBJECT_PROPERTY_CHARACTERISTIC_CLASSES.iter())
                .filter_map(|iri| lookup(pending, iri))
                .collect(),
            built_in: ids(&BUILTIN_LOGICAL_PROPERTIES),
            stop,
        }
    }

    /// `read` on `snapshot`'s counted reads, allowed [`PROBE_UNITS`]: `None` where the
    /// allowance or the commit's stop ran out first.
    fn bounded<T>(
        &self,
        snapshot: &Snapshot,
        read: impl FnOnce(&CountedSnapshot, Visitor<'_>) -> Result<T, Stopped>,
    ) -> Option<T> {
        // Once it has said stop it says stop again (`nrese_engine::visit`'s contract).
        let left = Cell::new(Some(PROBE_UNITS));
        let visit = |n: u64| {
            let now = left
                .get()
                .and_then(|l| l.checked_sub(n))
                .filter(|_| !(self.stop)());
            left.set(now);
            now.is_some()
        };
        read(&snapshot.counted(), &visit).ok()
    }

    /// One asserted witness in the graph union, including for a fully bound SPO; `None`
    /// where unknown.
    pub(super) fn first(
        &self,
        snapshot: &Snapshot,
        subject: Option<TermId>,
        predicate: TermId,
        object: Option<TermId>,
    ) -> Option<Option<EncodedQuad>> {
        let pattern = QuadPattern {
            subject,
            predicate: Some(predicate),
            object,
            ..QuadPattern::all()
        };
        self.bounded(snapshot, |counted, visit| {
            counted
                .quads(ReadModel::Asserted, &pattern, visit)
                .next()
                .transpose()
        })
    }

    /// Whether an asserted statement `subject predicate object` is in `snapshot`, in any
    /// graph, either end open where `None`; `None` where unknown.
    pub(super) fn exists(
        &self,
        snapshot: &Snapshot,
        subject: Option<TermId>,
        predicate: TermId,
        object: Option<TermId>,
    ) -> Option<bool> {
        let pattern = QuadPattern {
            subject,
            predicate: Some(predicate),
            object,
            ..QuadPattern::all()
        };
        self.bounded(snapshot, |counted, visit| {
            counted.exists(ReadModel::Asserted, &pattern, visit)
        })
    }

    /// Whether an asserted statement of `snapshot`, in any graph, has `term` as its subject,
    /// predicate or object; `None` where unknown.
    pub(super) fn names(&self, snapshot: &Snapshot, term: TermId) -> Option<bool> {
        let mut places = [QuadPattern::all(), QuadPattern::all(), QuadPattern::all()];
        places[0].predicate = Some(term);
        places[1].object = Some(term);
        places[2].subject = Some(term);
        places.iter().try_fold(false, |found, place| {
            let named = || {
                self.bounded(snapshot, |counted, visit| {
                    counted.exists(ReadModel::Asserted, place, visit)
                })
            };
            Some(found || named()?)
        })
    }

    /// The subjects of the first `limit` asserted statements `? predicate object`, in any
    /// graph; `None` where unknown.
    pub(super) fn subjects(
        &self,
        snapshot: &Snapshot,
        predicate: TermId,
        object: TermId,
        limit: usize,
    ) -> Option<Vec<TermId>> {
        let pattern = QuadPattern {
            predicate: Some(predicate),
            object: Some(object),
            ..QuadPattern::all()
        };
        self.bounded(snapshot, |counted, visit| {
            let found = counted.quads(ReadModel::Asserted, &pattern, visit);
            found.take(limit).map(|q| q.map(|q| q.subject)).collect()
        })
    }

    fn has_type(&self, snapshot: &Snapshot, subject: TermId, class: TermId) -> Option<bool> {
        let Some(rdf_type) = self.rdf_type else {
            return Some(false);
        };
        self.exists(snapshot, Some(subject), rdf_type, Some(class))
    }

    /// Whether `subject` has one of the mapper's declaring types of `kind`; `None` where
    /// unknown.
    pub(super) fn is_declared(
        &self,
        snapshot: &Snapshot,
        subject: TermId,
        kind: EntityKind,
    ) -> Option<bool> {
        let mut classes = self.declaring.iter().filter(|&&(_, k)| k == kind);
        classes.try_fold(false, |found, &(class, _)| {
            Some(found || self.has_type(snapshot, subject, class)?)
        })
    }

    /// The first asserted statement of `predicate`, in any graph, whose object's tag is in
    /// `low..=high`; `None` where unknown, or the index can't answer by range. The mapper's
    /// term adapter puts IRI and blank objects on the node side (`Iri..=BlankNode`) and every
    /// other object on the literal side (`String..=DerivedInteger`), triple terms too, which
    /// aren't literals.
    pub(super) fn first_value(
        &self,
        snapshot: &Snapshot,
        predicate: TermId,
        low: TermKind,
        high: TermKind,
    ) -> Option<Option<EncodedQuad>> {
        self.in_range(snapshot, predicate, low, high, |row| row.next().transpose())
    }

    /// The first `limit` statements of [`Self::first_value`]'s row.
    pub(super) fn values(
        &self,
        snapshot: &Snapshot,
        predicate: TermId,
        low: TermKind,
        high: TermKind,
        limit: usize,
    ) -> Option<Vec<EncodedQuad>> {
        self.in_range(snapshot, predicate, low, high, |row| {
            row.take(limit).collect()
        })
    }

    /// `read` of [`Self::first_value`]'s row.
    fn in_range<T>(
        &self,
        snapshot: &Snapshot,
        predicate: TermId,
        low: TermKind,
        high: TermKind,
        read: impl FnOnce(&mut dyn Iterator<Item = Result<EncodedQuad, Stopped>>) -> Result<T, Stopped>,
    ) -> Option<T> {
        let pattern = QuadPattern {
            predicate: Some(predicate),
            ..QuadPattern::all()
        };
        let range = [TermId::kind_range(low).0, TermId::kind_range(high).1];
        self.bounded(snapshot, |counted, visit| {
            let model = ReadModel::Asserted;
            match counted.scan_range(model, &pattern, Permutation::Posg, range, visit) {
                Some(mut row) => read(&mut row),
                None => Err(Stopped),
            }
        })
    }

    /// Whether the reader reads `property` as a data property in `snapshot`, a whole asserted
    /// state: the mapper's function ([`use_kind`]) over the facts it reads them from, each an
    /// index seek. The effective declarations: a declaring type in any graph, one of the
    /// object property characteristics, or OWL's top and bottom properties. The uses: a
    /// statement of `property` in any graph with an object of the literal side or the node
    /// side, as the mapper's term adapter splits them (one range of term tags each). `None`
    /// where any of them is unknown. A predicate is always an IRI.
    pub(super) fn property_kind(&self, snapshot: &Snapshot, property: TermId) -> Option<bool> {
        let built_in = |kind| self.built_in.contains(&(property, kind));
        let declared_data = built_in(EntityKind::DataProperty)
            || self.is_declared(snapshot, property, EntityKind::DataProperty)?;
        let mut characteristics = self.object_only.iter();
        let declared_object = built_in(EntityKind::ObjectProperty)
            || self.is_declared(snapshot, property, EntityKind::ObjectProperty)?
            || characteristics.try_fold(false, |found, &class| {
                Some(found || self.has_type(snapshot, property, class)?)
            })?;
        let predicate = nrese_owl::TermKind::Iri;
        // Large declared rows need no range read.
        let uses = match reads_uses(predicate, declared_data, declared_object) {
            true => self.uses(snapshot, property)?,
            false => Uses {
                literal: false,
                node: false,
            },
        };
        Some(use_kind(UseKindFacts {
            predicate,
            declared_data,
            declared_object,
            literal_use: uses.literal,
            node_use: uses.node,
        }))
    }

    /// Whether `property` has a statement in `snapshot`, in any graph, with an object of the
    /// literal side, and one with an object of the node side: a range of term tags each.
    pub(super) fn uses(&self, snapshot: &Snapshot, property: TermId) -> Option<Uses> {
        let any = |low, high| Some(self.first_value(snapshot, property, low, high)?.is_some());
        Some(Uses {
            literal: any(TermKind::String, TermKind::DerivedInteger)?,
            node: any(TermKind::Iri, TermKind::BlankNode)?,
        })
    }

    /// What `name`'s asserted `rdf:type` statements in `snapshot` say it is, by one read of
    /// them; where they are too many for one probe, by one for each type asked.
    pub(super) fn declared(&self, snapshot: &Snapshot, name: TermId) -> Option<Declared> {
        let Some(rdf_type) = self.rdf_type else {
            return Some(Declared::default());
        };
        let pattern = QuadPattern {
            subject: Some(name),
            predicate: Some(rdf_type),
            ..QuadPattern::all()
        };
        let read = self.bounded(snapshot, |counted, visit| {
            let mut found = Declared::default();
            for quad in counted.quads(ReadModel::Asserted, &pattern, visit) {
                let class = quad?.object;
                let kinds = self.declaring.iter().filter(|&&(t, _)| t == class);
                found.kinds.extend(kinds.map(|&(_, kind)| kind));
                found.characteristic |= self.object_only.contains(&class);
            }
            Ok(found)
        });
        read.or_else(|| {
            let mut found = Declared::default();
            for &(class, kind) in &self.declaring {
                if self.has_type(snapshot, name, class)? {
                    found.kinds.push(kind);
                }
            }
            for &class in &self.object_only {
                found.characteristic |= self.has_type(snapshot, name, class)?;
            }
            Some(found)
        })
    }

    /// Whether the SHACL property `predicate`, read as content at the base, still has an
    /// asserted statement in `snapshot`, so the reader's content set keeps it
    /// (`nrese_owl::mapping`'s SHACL rule); `None` where unknown. A content statement is never
    /// the statement that stops content being read as content, so its edit leaves that
    /// switch as it was.
    pub(super) fn shacl_use(&self, snapshot: &Snapshot, predicate: TermId) -> Option<bool> {
        Some(self.first(snapshot, None, predicate, None)?.is_some())
    }
}

/// Whether OWL 2 RL admits `object` as a data assertion's value: the profile's own check
/// (`nrese_owl::profile::rl_datatype`) on its decoded datatype. A triple term or a node is
/// no literal the profile admits (it has no literal metadata), and `rdf:dirLangString` is
/// no RL datatype.
pub(super) fn rl_literal(snapshot: &Snapshot, object: TermId) -> bool {
    match snapshot.decode(object) {
        Some(Term::Literal(value)) => nrese_owl::profile::rl_datatype(value.datatype().as_str()),
        _ => false,
    }
}
