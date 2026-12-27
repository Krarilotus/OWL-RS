//! Which changes of the RDF statements leave what [`crate::read`] reads as it was, but for the
//! assertions and annotations changed themselves: the plain ones ([`all_plain`]).
//!
//! A plain statement has an IRI as its subject and an IRI or a literal as its object, none of
//! them of the reserved vocabulary or a SHACL property, and is
//! - a class assertion `s rdf:type C`,
//! - a property's assertion `s p o`, or
//! - a statement of an annotation property.
//!
//! It is no part of a structure (those are on blank nodes, or use OWL's vocabulary), isn't
//! about the ontology's node and is no reifier's main triple. So the reader takes it alone, and
//! what else it reports can change only by a kind the statement gives its class or property, or
//! takes away ([`crate::typing`]; a property without a declaration is typed by its uses). Four
//! rules leave the kinds of the names the data had as they were:
//! - **the kind fits:** the name reads as the kind the statement uses it in;
//! - **the kind stands:** something that stands before and after the change already uses the
//!   name in that kind, a declaration or another plain statement; or the name is new to the
//!   data;
//! - **an annotation property's uses:** it reads as a data or as an object property too, by its
//!   uses, where a restriction or a key names it; that reading is the same before and after;
//! - **`rdf:type`'s uses:** it reads so too, by a typing's class as by any value. A class's standing
//!   declaration or member is a name among its values; a class new to the data needs one there.

use std::cell::OnceCell;
use std::collections::HashMap;

use crate::diagnostics::reserved_vocabulary;
use crate::mapping::{
    BUILTIN_ANNOTATIONS, TermKind, UseKindFacts, is_shacl_property, reads_uses, use_kind,
};
use crate::model::{EntityKind, Term};
use crate::vocab::Vocabulary;

/// What a name's `rdf:type` statements before a change say it is. No plain change touches one
/// of them, so they say it after the change too.
#[derive(Debug, Clone, Default)]
pub struct Declared {
    /// By its declarations ([`crate::DECLARATION_KINDS`]).
    pub kinds: Vec<EntityKind>,
    /// Whether a characteristic makes it an object property
    /// ([`crate::mapping::OBJECT_PROPERTY_CHARACTERISTIC_CLASSES`]).
    pub characteristic: bool,
}

/// Whether a property has a statement whose object is on the literal side of the mapping, and
/// one on the node side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uses {
    pub literal: bool,
    pub node: bool,
}

/// The two states a change is between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Before,
    After,
}

/// What [`all_plain`] asks of the statements before a change and after it, of every graph.
/// `None`: not known, and the change is taken for one that isn't plain.
pub trait Stated {
    /// The text of an IRI, `None` for any other term.
    fn iri(&self, term: Term) -> Option<String>;
    /// Whether the term is a literal: no blank node, and no triple term.
    fn is_literal(&self, term: Term) -> bool;
    fn declared(&self, name: Term) -> Option<Declared>;
    fn uses(&self, property: Term, at: At) -> Option<Uses>;
    /// Whether a statement before the change has `name` as subject, predicate or object.
    fn named(&self, name: Term) -> Option<bool>;
    /// Whether `node` is typed `owl:Ontology` before the change, or may be.
    fn heads_ontology(&self, node: Term) -> bool;
    /// Whether a reifier names `triple` as its main triple before the change, or may.
    fn reified(&self, triple: [Term; 3]) -> bool;
    /// Some statements that stand before and after the change and may use `name` as `kind`: of
    /// the class, or with the property as predicate and an object on the kind's side. Not all
    /// there are: a change is then taken for one that isn't plain.
    fn standing(&self, name: Term, kind: EntityKind) -> Option<Vec<[Term; 3]>>;
}

/// Whether every one of `changed`, the statements a change inserts and deletes, is plain.
pub fn all_plain(changed: impl IntoIterator<Item = [Term; 3]>, stated: &impl Stated) -> bool {
    // The class or property of each statement, once for the change.
    let mut kinds =
        HashMap::<(Term, bool), Option<EntityKind>, foldhash::fast::RandomState>::default();
    let typed = OnceCell::new();
    (changed.into_iter()).all(|triple| is_plain(triple, stated, &mut kinds, &typed) == Some(true))
}

fn is_plain(
    triple @ [s, p, o]: [Term; 3],
    stated: &impl Stated,
    kinds: &mut HashMap<(Term, bool), Option<EntityKind>, foldhash::fast::RandomState>,
    typed: &OnceCell<bool>,
) -> Option<bool> {
    let object = stated.iri(o);
    if !individual(&stated.iri(s)?)
        || !object
            .as_deref()
            .map_or_else(|| stated.is_literal(o), individual)
        || stated.heads_ontology(s)
        || stated.reified(triple)
    {
        return Some(false);
    }
    let predicate = stated.iri(p)?;
    let typing = predicate == Vocabulary::iri("rdf_type");
    let (name, text) = match (typing, &object) {
        (true, Some(class)) => (o, class),
        (true, None) => return Some(false),
        (false, _) => (p, &predicate),
    };
    let kind = *kinds.entry((name, typing)).or_insert_with(|| match typing {
        true => standing_class(name, text, stated, || {
            let uses = || stated.uses(p, At::Before);
            *typed.get_or_init(|| uses().is_some_and(|uses| uses.node))
        }),
        false => standing_property(name, text, stated),
    });
    Some(match kind? {
        EntityKind::Class | EntityKind::ObjectProperty => object.is_some(),
        EntityKind::DataProperty => object.is_none(),
        EntityKind::AnnotationProperty => true,
        EntityKind::Datatype | EntityKind::NamedIndividual => false,
    })
}

/// Whether the reader may take a statement about the IRI, and with it as object, as any other:
/// it is of no reserved vocabulary and no SHACL property.
fn individual(iri: &str) -> bool {
    !reserved_vocabulary(iri) && !is_shacl_property(iri)
}

/// [`EntityKind::Class`], where that kind stands for `name` (the module's second rule); `typed`:
/// whether `rdf:type` is known to have a name as a value before the change (its last).
fn standing_class(
    name: Term,
    iri: &str,
    stated: &impl Stated,
    typed: impl FnOnce() -> bool,
) -> Option<EntityKind> {
    let kind = EntityKind::Class;
    let stands = individual(iri)
        && (stated.declared(name)?.kinds.contains(&kind)
            || match stated.named(name)? {
                true => used(name, kind, stated)?,
                false => typed(),
            });
    stands.then_some(kind)
}

/// The kind the property `name` reads as after the change, where that kind stands (the module's
/// second rule). A deleted value of the property then had that kind before the change too: what
/// stands types the property before it as after it. Another kind the name has beside it, by a
/// declaration or a use, it has before the change and after it.
fn standing_property(name: Term, iri: &str, stated: &impl Stated) -> Option<EntityKind> {
    let builtin = BUILTIN_ANNOTATIONS.contains(&iri);
    if !builtin && !individual(iri) {
        return None;
    }
    let declared = stated.declared(name)?;
    let is = |kind| declared.kinds.contains(&kind);
    let declared_data = is(EntityKind::DataProperty);
    let declared_object = is(EntityKind::ObjectProperty) || declared.characteristic;
    // By the mapper's own function, over the uses where it reads them.
    let reads_as_data = |at| {
        let by_uses = reads_uses(TermKind::Iri, declared_data, declared_object);
        let uses = match by_uses {
            true => stated.uses(name, at)?,
            false => Uses {
                literal: false,
                node: false,
            },
        };
        Some(use_kind(UseKindFacts {
            predicate: TermKind::Iri,
            declared_data,
            declared_object,
            literal_use: uses.literal,
            node_use: uses.node,
        }))
    };
    let after = reads_as_data(At::After)?;
    let kind = if builtin || is(EntityKind::AnnotationProperty) {
        if reads_as_data(At::Before)? != after && stated.named(name)? {
            return None;
        }
        EntityKind::AnnotationProperty
    } else if after {
        EntityKind::DataProperty
    } else {
        EntityKind::ObjectProperty
    };
    (is(kind) || !stated.named(name)? || used(name, kind, stated)?).then_some(kind)
}

/// Whether a statement that stands before and after the change, and that the reader takes, uses
/// `name` as `kind`. It takes a class's member and a property's value with a subject that is no
/// reserved name and no ontology's node; a literal where it reads the property as data; and an
/// IRI that is no reserved name where it reads it as an object property: an assertion with one it
/// leaves out ([`crate::Diagnostic::Reserved`]), though the mapper counts it as a use. It reads
/// past an annotation whatever its value.
fn used(name: Term, kind: EntityKind, stated: &impl Stated) -> Option<bool> {
    let uses = |[s, _, o]: [Term; 3]| {
        let fits = match kind {
            EntityKind::DataProperty => stated.is_literal(o),
            EntityKind::AnnotationProperty => stated.is_literal(o) || stated.iri(o).is_some(),
            _ => stated.iri(o).is_some_and(|o| individual(&o)),
        };
        fits && stated.iri(s).is_some_and(|s| individual(&s)) && !stated.heads_ontology(s)
    };
    Some(stated.standing(name, kind)?.into_iter().any(uses))
}
