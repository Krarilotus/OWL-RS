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
//! takes away ([`crate::typing`]; a property without a declaration is typed by its uses). Two
//! rules leave the kinds alone:
//! - **the kind fits:** the name reads as the kind the statement uses it in;
//! - **the kind stands:** something that stands before and after the change already uses the
//!   name in that kind, a declaration or another plain statement; or the name is new to the
//!   data.

use std::collections::HashMap;

use crate::diagnostics::reserved_vocabulary;
use crate::mapping::{BUILTIN_ANNOTATIONS, is_shacl_property};
use crate::model::{EntityKind, Term};
use crate::vocab::Vocabulary;

/// What [`all_plain`] asks of the statements before a change and after it, of every graph.
/// `None`: not known, and the change is taken for one that isn't plain.
pub trait Stated {
    /// The text of an IRI, `None` for any other term.
    fn iri(&self, term: Term) -> Option<String>;
    /// Whether the term is a literal: no blank node, and no triple term.
    fn is_literal(&self, term: Term) -> bool;
    /// Whether `name` has a declaration of `kind` ([`crate::DECLARATION_KINDS`]) before the
    /// change. A change of one isn't plain, so it is there after it too.
    fn declared(&self, name: Term, kind: EntityKind) -> Option<bool>;
    /// Whether `property` reads as a data property after the change
    /// ([`crate::mapping::use_kind`]).
    fn reads_as_data(&self, property: Term) -> Option<bool>;
    /// Whether a statement before the change has `name` as subject, predicate or object.
    fn named(&self, name: Term) -> Option<bool>;
    /// Whether `node` is typed `owl:Ontology` before the change.
    fn heads_ontology(&self, node: Term) -> Option<bool>;
    /// Whether a reifier names `triple` as its main triple before the change.
    fn reified(&self, triple: [Term; 3]) -> Option<bool>;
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
    (changed.into_iter()).all(|triple| is_plain(triple, stated, &mut kinds) == Some(true))
}

fn is_plain(
    triple @ [s, p, o]: [Term; 3],
    stated: &impl Stated,
    kinds: &mut HashMap<(Term, bool), Option<EntityKind>, foldhash::fast::RandomState>,
) -> Option<bool> {
    let object = stated.iri(o);
    if !individual(&stated.iri(s)?)
        || !object
            .as_deref()
            .map_or_else(|| stated.is_literal(o), individual)
        || stated.heads_ontology(s)?
        || stated.reified(triple)?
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
    let kind = *kinds
        .entry((name, typing))
        .or_insert_with(|| standing_kind(name, text, typing, stated));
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

/// The kind the class (`typing`) or property `name` reads as after the change, where that kind
/// stands (the module's second rule). A deleted value of the property then had that kind before
/// the change too: what stands types the property before it as after it. Another kind the name
/// has beside it, by a declaration or a use, it has before the change and after it.
fn standing_kind(name: Term, iri: &str, typing: bool, stated: &impl Stated) -> Option<EntityKind> {
    let builtin = !typing && BUILTIN_ANNOTATIONS.contains(&iri);
    if !builtin && !individual(iri) {
        return None;
    }
    let kind = if typing {
        EntityKind::Class
    } else if builtin || stated.declared(name, EntityKind::AnnotationProperty)? {
        EntityKind::AnnotationProperty
    } else if stated.reads_as_data(name)? {
        EntityKind::DataProperty
    } else {
        EntityKind::ObjectProperty
    };
    if stated.declared(name, kind)? || !stated.named(name)? {
        return Some(kind);
    }
    let uses = |[s, _, o]: [Term; 3]| {
        let fits = match kind {
            EntityKind::DataProperty => stated.is_literal(o),
            EntityKind::AnnotationProperty => true,
            _ => stated.iri(o).is_some(),
        };
        fits && stated.iri(s).is_some_and(|s| individual(&s))
            && stated.heads_ontology(s) == Some(false)
    };
    (stated.standing(name, kind)?.into_iter().any(uses)).then_some(kind)
}
