//! What copies of an ontology hold, estimated from its lists' capacities and its
//! interners' tables: the charge a copy is made against, before it is made.

use crate::Ontology;
use crate::model::Axiom;

/// What a copy of `ontology` holds, with room for `added` more class expressions and data
/// ranges: a copy's lists are exactly full, so its first new one doubles its interner.
pub fn copy_bytes(ontology: &Ontology, added: usize) -> usize {
    let (classes, ranges) = (ontology.classes.len(), ontology.ranges.len());
    ontology_bytes(ontology)
        + match added {
            0 => 0,
            _ => {
                interner::<crate::ClassExpr>(2 * (classes + added))
                    + interner::<crate::DataRange>(2 * (ranges + added))
            }
        }
}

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

pub fn vec<T>(v: &[T], capacity: usize) -> usize {
    capacity.max(v.len()) * size_of::<T>()
}

/// An interner of `len` values: each value in its list and again as its index's key.
pub fn interner<T>(len: usize) -> usize {
    len * size_of::<T>() + table(len, size_of::<T>() + size_of::<u32>())
}

/// What a copy of `ontology` holds. O(axioms + sources + interners).
pub fn ontology_bytes(ontology: &Ontology) -> usize {
    let axioms = vec(&ontology.axioms, ontology.axioms.capacity())
        + ontology.axioms.iter().map(axiom_lists).sum::<usize>();
    let sources = vec(&ontology.sources, ontology.sources.capacity())
        + ontology
            .sources
            .iter()
            .map(|sources| {
                vec(sources, sources.capacity())
                    + sources
                        .iter()
                        .map(|s| vec(&s.triples, s.triples.capacity()))
                        .sum::<usize>()
            })
            .sum::<usize>();
    let data = &ontology.data;
    let literals = table(
        data.literals.len(),
        size_of::<(crate::Term, crate::Literal)>(),
    ) + data
        .literals
        .values()
        .map(|l| {
            l.lexical.capacity()
                + l.datatype.as_ref().map_or(0, String::capacity)
                + l.language.as_ref().map_or(0, String::capacity)
        })
        .sum::<usize>();
    let iris = table(data.iris.len(), size_of::<(crate::Term, String)>())
        + data.iris.values().map(String::capacity).sum::<usize>();
    let class_lists: usize = (0..ontology.classes.len() as u32)
        .map(|id| match ontology.classes.get(id) {
            crate::ClassExpr::And(v) | crate::ClassExpr::Or(v) => vec(v, v.capacity()),
            crate::ClassExpr::OneOf(v) => vec(v, v.capacity()),
            _ => 0,
        })
        .sum();
    let range_lists: usize = (0..ontology.ranges.len() as u32)
        .map(|id| match ontology.ranges.get(id) {
            crate::DataRange::And(v) | crate::DataRange::Or(v) => vec(v, v.capacity()),
            crate::DataRange::OneOf(v) => vec(v, v.capacity()),
            crate::DataRange::Restriction(_, v) => vec(v, v.capacity()),
            _ => 0,
        })
        .sum();
    axioms
        + sources
        + interner::<crate::ClassExpr>(ontology.classes.len())
        + interner::<crate::DataRange>(ontology.ranges.len())
        + 2 * (class_lists + range_lists)
        + vec(&ontology.diagnostics, ontology.diagnostics.capacity())
        + literals
        + iris
        + ontology.anonymous.len() * (size_of::<crate::Term>() + 8)
        + (ontology.annotation_uses.len() + ontology.annotation_axioms.len())
            * (size_of::<crate::Term>() + 8)
}

/// The lists an axiom holds besides itself.
pub fn axiom_lists(axiom: &Axiom) -> usize {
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
