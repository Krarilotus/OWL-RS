//! What a copy of an ontology holds, from its lists' capacities and its interners' tables:
//! the charge a copy is made against, before it is made.

use nrese_exec::Stop;

use crate::model::Axiom;
use crate::{Folded, FoldedAssertions, Ontology, Poll, ReadView, Term};

/// A hash table of `len` entries of `entry` bytes: buckets for a 7/8 load factor, rounded
/// up to a power of two, and a control byte each.
pub fn table(len: usize, entry: usize) -> usize {
    if len == 0 {
        return 0;
    }
    len.saturating_mul(8)
        .div_ceil(7)
        .next_power_of_two()
        .saturating_mul(entry + 1)
}

/// A hash table already allocated, from its reported load capacity.
pub(crate) fn hash_capacity<T>(capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let buckets = if capacity < 7 {
        4
    } else {
        capacity.div_ceil(7) * 8
    };
    buckets * (size_of::<T>() + 1) + 16
}

/// Bound a B-tree's nodes at the minimum occupied key count.
pub(crate) fn tree_capacity<T>(len: usize) -> usize {
    if len == 0 {
        0
    } else {
        (1 + (len - 1) / 5) * (11 * size_of::<T>() + 14 * size_of::<usize>())
    }
}

pub fn vec<T>(v: &[T], capacity: usize) -> usize {
    capacity.max(v.len()) * size_of::<T>()
}

/// An interner of `len` values: each value in its list and again as its index's key.
pub fn interner<T>(len: usize) -> usize {
    len * size_of::<T>() + table(len, size_of::<T>() + size_of::<u32>())
}

/// What a copy of `ontology` holds. O(axioms + sources + interners).
pub fn ontology_bytes(ontology: &Ontology) -> usize {
    ontology_bytes_within(ontology, &mut Poll::unstopped()).expect("never stops")
}

/// [`ontology_bytes`], each axiom, source list, literal, IRI, expression and range a unit
/// of `poll`'s.
pub fn ontology_bytes_within(ontology: &Ontology, poll: &mut Poll<'_>) -> Result<usize, Stop> {
    let containers = interner::<crate::ClassExpr>(ontology.classes.len())
        + interner::<crate::DataRange>(ontology.ranges.len())
        + table(
            ontology.data.literals.len(),
            size_of::<(Term, crate::Literal)>(),
        )
        + table(ontology.data.iris.len(), size_of::<(Term, String)>())
        + (ontology.anonymous.len()
            + ontology.annotation_uses.len()
            + ontology.annotation_axioms.len())
            * (size_of::<Term>() + 8);
    body_bytes_within(ontology, containers, poll)
}

/// Heap held by the folded ontology's non-assertion body.
pub fn folded_body_bytes_within(ontology: &Folded, poll: &mut Poll<'_>) -> Result<usize, Stop> {
    debug_assert!(ontology.rules.is_empty());
    let containers = ontology.classes.allocated_bytes()
        + ontology.ranges.allocated_bytes()
        + hash_capacity::<(Term, crate::Literal)>(ontology.data.literals.capacity())
        + hash_capacity::<(Term, String)>(ontology.data.iris.capacity())
        + ontology.annotation_schema.capacity() * size_of::<Term>()
        + tree_capacity::<Term>(ontology.anonymous.len())
        + tree_capacity::<Term>(ontology.annotation_uses.len())
        + tree_capacity::<Term>(ontology.annotation_axioms.len())
        + tree_capacity::<Term>(ontology.shacl.len());
    body_bytes_within(ontology, containers, poll)
}

/// Heap held by the folded assertion summary, which can be dropped before admission.
pub fn folded_assertion_bytes(assertions: &FoldedAssertions) -> usize {
    size_of::<FoldedAssertions>()
        + hash_capacity::<Term>(assertions.individuals.capacity())
        + hash_capacity::<Term>(assertions.classes.capacity())
        + hash_capacity::<(Term, usize)>(assertions.objects.capacity())
        + hash_capacity::<(Term, usize)>(assertions.data.capacity())
        + hash_capacity::<Term>(assertions.literals.capacity())
}

fn body_bytes_within(
    ontology: &ReadView,
    containers: usize,
    poll: &mut Poll<'_>,
) -> Result<usize, Stop> {
    let axioms = vec(&ontology.axioms, ontology.axioms.capacity())
        + summed(&ontology.axioms, poll, axiom_lists)?;
    let sources = vec(&ontology.sources, ontology.sources.capacity())
        + summed(&ontology.sources, poll, |sources| {
            vec(sources, sources.capacity())
                + sources
                    .iter()
                    .map(|s| vec(&s.triples, s.triples.capacity()))
                    .sum::<usize>()
        })?;
    let data = &ontology.data;
    let literals = summed(data.literals.values(), poll, |l| {
        l.lexical.capacity()
            + l.datatype.as_ref().map_or(0, String::capacity)
            + l.language.as_ref().map_or(0, String::capacity)
    })?;
    let iris = summed(data.iris.values(), poll, String::capacity)?;
    let class_lists = summed(0..ontology.classes.len() as u32, poll, |id| match ontology
        .classes
        .get(id)
    {
        crate::ClassExpr::And(v) | crate::ClassExpr::Or(v) => vec(v, v.capacity()),
        crate::ClassExpr::OneOf(v) => vec(v, v.capacity()),
        _ => 0,
    })?;
    let range_lists = summed(0..ontology.ranges.len() as u32, poll, |id| {
        match ontology.ranges.get(id) {
            crate::DataRange::And(v) | crate::DataRange::Or(v) => vec(v, v.capacity()),
            crate::DataRange::OneOf(v) => vec(v, v.capacity()),
            crate::DataRange::Restriction(_, v) => vec(v, v.capacity()),
            _ => 0,
        }
    })?;
    Ok(axioms
        + sources
        + containers
        + 2 * (class_lists + range_lists)
        + vec(&ontology.diagnostics, ontology.diagnostics.capacity())
        + vec(
            &ontology.described_individuals,
            ontology.described_individuals.capacity(),
        )
        + literals
        + iris)
}

/// The sum of `size` over `items`, each a unit of `poll`'s.
fn summed<T>(
    items: impl IntoIterator<Item = T>,
    poll: &mut Poll<'_>,
    size: impl Fn(T) -> usize,
) -> Result<usize, Stop> {
    let mut sum = 0;
    for item in items {
        poll.tick(1)?;
        sum += size(item);
    }
    Ok(sum)
}

/// The lists an axiom holds besides itself.
fn axiom_lists(axiom: &Axiom) -> usize {
    match axiom {
        Axiom::EquivalentClasses(v) | Axiom::DisjointClasses(v) | Axiom::DisjointUnion(_, v) => {
            vec(v, v.capacity())
        }
        Axiom::SubObjectPropertyOf(v, _)
        | Axiom::EquivalentObjectProperties(v)
        | Axiom::DisjointObjectProperties(v) => vec(v, v.capacity()),
        Axiom::EquivalentDataProperties(v)
        | Axiom::DisjointDataProperties(v)
        | Axiom::SameIndividual(v)
        | Axiom::DifferentIndividuals(v) => vec(v, v.capacity()),
        Axiom::HasKey(_, objects, data) => {
            vec(objects, objects.capacity()) + vec(data, data.capacity())
        }
        _ => 0,
    }
}
