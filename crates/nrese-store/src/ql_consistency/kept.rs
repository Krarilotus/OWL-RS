//! Account for the owned payload and collection storage retained by a QL publication.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nrese_engine::TermId;
use nrese_exec::{Budget, Reservation};
use nrese_owl::Statement;
use nrese_xsd::owl::{Datatype, Value};

use super::kernel::{Atom, ClashKey, Clause, Concept, Role, Support};
use super::witness::{Premise, ValueRead};
use super::{Cause, Omissions, StoreReading};
use crate::StoreResult;

pub(super) fn reserve(budget: &Arc<Budget>, bytes: usize) -> StoreResult<Reservation> {
    let mut reservation = Reservation::new(Arc::clone(budget));
    reservation.charge(bytes)?;
    Ok(reservation)
}

/// Bytes beyond an element's inline storage. Trees include spare node capacity
/// and links. Shared items reached through two sources are charged at each source.
pub(super) trait Heap {
    fn heap(&self) -> usize;
}

macro_rules! inline {
    ($($ty:ty),+) => { $(impl Heap for $ty { fn heap(&self) -> usize { 0 } })+ };
}
inline!(
    bool, u64, usize, [u64; 3], Datatype, Statement, Cause, TermId
);

impl Heap for String {
    fn heap(&self) -> usize {
        self.capacity()
    }
}

impl<T: Heap> Heap for Option<T> {
    fn heap(&self) -> usize {
        self.as_ref().map_or(0, Heap::heap)
    }
}

impl<T: Heap> Heap for Arc<T> {
    fn heap(&self) -> usize {
        size_of::<T>() + 2 * size_of::<usize>() + self.as_ref().heap()
    }
}

impl<T: Heap> Heap for Vec<T> {
    fn heap(&self) -> usize {
        self.capacity() * size_of::<T>() + self.iter().map(Heap::heap).sum::<usize>()
    }
}

impl<A: Heap, B: Heap> Heap for (A, B) {
    fn heap(&self) -> usize {
        self.0.heap() + self.1.heap()
    }
}

impl<T: Heap> Heap for BTreeSet<T> {
    fn heap(&self) -> usize {
        tree_bytes::<T>(self.len()) + self.iter().map(Heap::heap).sum::<usize>()
    }
}

impl<K: Heap, V: Heap> Heap for BTreeMap<K, V> {
    fn heap(&self) -> usize {
        tree_bytes::<(K, V)>(self.len())
            + self.iter().map(|(k, v)| k.heap() + v.heap()).sum::<usize>()
    }
}

pub(super) fn tree_bytes<T>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    // The standard tree has eleven slots per node, and a non-root node
    // contains at least five items. Allow internal-node links at each node.
    let nodes = 1 + (len - 1) / 5;
    nodes * (11 * size_of::<T>() + 14 * size_of::<usize>())
}

pub(super) fn tree_entry<T>() -> usize {
    2 * size_of::<T>() + 4 * size_of::<usize>()
}

impl Heap for Role {
    fn heap(&self) -> usize {
        self.name.heap()
    }
}

impl Heap for Concept {
    fn heap(&self) -> usize {
        match self {
            Self::Top | Self::Bottom => 0,
            Self::Named(name) => name.heap(),
            Self::Exists(role) => role.heap(),
            Self::DataExists(name, ranges) => name.heap() + ranges.heap(),
        }
    }
}

impl Heap for Atom {
    fn heap(&self) -> usize {
        match self {
            Self::Class(concept) => concept.heap(),
            Self::Data(property, value) => property.heap() + value.heap(),
        }
    }
}

impl Heap for Value {
    fn heap(&self) -> usize {
        match self {
            Self::String(value) | Self::AnyUri(value) | Self::XmlLiteral(value) => value.heap(),
            Self::LangString(value, tag) => value.heap() + tag.heap(),
            Self::HexBinary(value) | Self::Base64Binary(value) => value.capacity(),
            _ => 0,
        }
    }
}

impl Heap for Clause {
    fn heap(&self) -> usize {
        match self {
            Self::IncludeClass(a, b) | Self::DisjointClass(a, b) => a.heap() + b.heap(),
            Self::IncludeObjectProperty(a, b) | Self::DisjointObjectProperty(a, b) => {
                a.heap() + b.heap()
            }
            Self::IncludeDataProperty(a, b)
            | Self::DisjointDataProperty(a, b)
            | Self::Different(a, b) => a.heap() + b.heap(),
            Self::Asymmetric(role) | Self::Irreflexive(role) | Self::Reflexive(role) => role.heap(),
            Self::DataRange(p, r) => p.heap() + r.heap(),
            Self::ClassAssertion(c, a) => c.heap() + a.heap(),
            Self::ObjectAssertion(p, a, b) => p.heap() + a.heap() + b.heap(),
            Self::DataAssertion(p, a, v) => p.heap() + a.heap() + v.heap(),
        }
    }
}

impl Heap for Premise {
    fn heap(&self) -> usize {
        self.clauses.heap() + self.support.heap() + self.evidence.heap()
    }
}

impl Heap for ValueRead {
    fn heap(&self) -> usize {
        0
    }
}

impl Heap for ClashKey {
    fn heap(&self) -> usize {
        self.denial.heap() + self.individuals.heap()
    }
}

impl Heap for Support {
    fn heap(&self) -> usize {
        match self {
            Self::Local | Self::Edge => 0,
            Self::Successor(role) | Self::Requirement(role) => role.heap(),
            Self::RangeValue(role, value) => role.heap() + value.heap(),
            Self::EqualValue(a, b, value) => a.heap() + b.heap() + value.heap(),
        }
    }
}

impl Heap for Omissions {
    fn heap(&self) -> usize {
        self.causes.heap() + self.values.heap()
    }
}

impl Heap for StoreReading {
    fn heap(&self) -> usize {
        match self {
            Self::UndeclaredProperty(name) => name.heap(),
            Self::RepeatedOperand(_) => 0,
        }
    }
}
