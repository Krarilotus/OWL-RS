//! Asserted index witnesses used to carry the DL reader's decisions to a new revision.

use nrese_engine::quad::Permutation;
use nrese_engine::{EncodedQuad, QuadPattern, ReadModel, Snapshot, TermId, TermKind};
use nrese_owl::EntityKind;
use nrese_owl::mapping::{
    BUILTIN_LOGICAL_PROPERTIES, OBJECT_PROPERTY_CHARACTERISTIC_CLASSES, UseKindFacts, use_kind,
};
use nrese_rdf::{NamedNodeRef, Term};

use super::{OWL_SAME_AS, RDF_TYPE};

fn lookup(snapshot: &Snapshot, iri: &str) -> Option<TermId> {
    snapshot.lookup(NamedNodeRef::new_unchecked(iri).into())
}

/// The ids the seeks name, looked up once per commit in its pending state, whose vocabulary
/// holds the base's: an id the base lacks finds nothing there.
pub(super) struct Ids {
    pub(super) rdf_type: Option<TermId>,
    pub(super) same_as: Option<TermId>,
    /// The mapper's declaring classes ([`nrese_owl::DECLARATION_KINDS`]), each with its kind.
    declaring: Vec<(TermId, EntityKind)>,
    object_only: Vec<TermId>,
    built_in: Vec<(TermId, EntityKind)>,
}

impl Ids {
    pub(super) fn of(pending: &Snapshot) -> Self {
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
        }
    }
}

/// One asserted witness in the graph union, including for a fully bound SPO.
pub(super) fn first(
    snapshot: &Snapshot,
    subject: Option<TermId>,
    predicate: TermId,
    object: Option<TermId>,
) -> Option<EncodedQuad> {
    let pattern = QuadPattern {
        subject,
        predicate: Some(predicate),
        object,
        ..QuadPattern::all()
    };
    snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &pattern)
        .next()
}

fn has_type(snapshot: &Snapshot, ids: &Ids, subject: TermId, class: TermId) -> bool {
    ids.rdf_type
        .is_some_and(|rdf_type| first(snapshot, Some(subject), rdf_type, Some(class)).is_some())
}

pub(super) fn is_declared(
    snapshot: &Snapshot,
    ids: &Ids,
    subject: TermId,
    kind: EntityKind,
) -> bool {
    (ids.declaring.iter())
        .any(|&(class, declared)| declared == kind && has_type(snapshot, ids, subject, class))
}

/// The first asserted statement of `predicate`, in any graph, whose object's tag is in
/// `low..=high`; `None` where the index can't answer by range. The mapper's term adapter
/// puts IRI and blank objects on the node side (`Iri..=BlankNode`) and every other object on
/// the literal side (`String..=DerivedInteger`), triple terms too, which aren't literals.
pub(super) fn first_value(
    snapshot: &Snapshot,
    predicate: TermId,
    low: TermKind,
    high: TermKind,
) -> Option<Option<EncodedQuad>> {
    let pattern = QuadPattern {
        predicate: Some(predicate),
        ..QuadPattern::all()
    };
    let (low, high) = (TermId::kind_range(low).0, TermId::kind_range(high).1);
    snapshot
        .scan_range_in(ReadModel::Asserted, &pattern, Permutation::Posg, low, high)
        .map(|mut row| row.next())
}

/// Whether the reader reads `property` as a data property in `snapshot`, a whole asserted
/// state: the mapper's function ([`use_kind`]) over the facts it reads them from, each an
/// index seek. The effective declarations: a declaring type in any graph, one of the object
/// property characteristics, or OWL's top and bottom properties. The uses: a statement of
/// `property` in any graph with an object of the literal side or the node side, as the
/// mapper's term adapter splits them (one range of term tags each). `None` where the index
/// can't answer by range. A predicate is always an IRI.
pub(super) fn property_kind(snapshot: &Snapshot, ids: &Ids, property: TermId) -> Option<bool> {
    let built_in = |kind| ids.built_in.contains(&(property, kind));
    let declared_data = is_declared(snapshot, ids, property, EntityKind::DataProperty)
        || built_in(EntityKind::DataProperty);
    let declared_object = is_declared(snapshot, ids, property, EntityKind::ObjectProperty)
        || built_in(EntityKind::ObjectProperty)
        || (ids.object_only.iter()).any(|&class| has_type(snapshot, ids, property, class));
    // The use bits are immaterial for a declaration. Large declared rows need no range read.
    let (literal_use, node_use) = if declared_data || declared_object {
        (false, false)
    } else {
        (
            first_value(
                snapshot,
                property,
                TermKind::String,
                TermKind::DerivedInteger,
            )?
            .is_some(),
            first_value(snapshot, property, TermKind::Iri, TermKind::BlankNode)?.is_some(),
        )
    };
    Some(use_kind(UseKindFacts {
        predicate: nrese_owl::TermKind::Iri,
        declared_data,
        declared_object,
        literal_use,
        node_use,
    }))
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

/// Whether the SHACL property `predicate`, read as content at the base, still has an asserted
/// statement in `snapshot`, so the reader's content set keeps it (`nrese_owl::mapping`'s
/// SHACL rule). A content statement is never the statement that stops content being read
/// as content, so its edit leaves that switch as it was.
pub(super) fn shacl_use(snapshot: &Snapshot, predicate: TermId) -> bool {
    first(snapshot, None, predicate, None).is_some()
}
