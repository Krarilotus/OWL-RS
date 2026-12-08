//! The role-order check (*OWL 2 Structural Specification* §11.2) on generated role
//! hierarchies: the work it counts as they grow, and the pair it reports.

use std::cell::Cell;

use super::*;
use crate::Ontology;

thread_local! {
    static WORK: Cell<u64> = const { Cell::new(0) };
}

/// Counts `units` of the role-order check's work on this thread: a pair or an edge
/// considered, a pair or a node taken.
pub(super) fn count(units: usize) {
    WORK.with(|w| w.set(w.get() + units as u64));
}

/// The most the check's work may grow when its input doubles: the growth of `n log n`.
const NEAR_LINEAR: f64 = 2.5;

const TOP: Term = 1;
const Z: Term = 2;
const A: Term = 1_000_000;
const B: Term = 2_000_000;
const ZS: Term = 3_000_000;
const P: Term = 4_000_000;
const U: Term = 5_000_000;
const T: Term = 6_000_000;

fn named(t: Term) -> ObjProp {
    ObjProp::Named(t)
}

fn at(base: Term, i: usize) -> ObjProp {
    named(base + i as Term)
}

fn chain(members: &[ObjProp], upper: ObjProp) -> Axiom {
    Axiom::SubObjectPropertyOf(members.to_vec(), upper)
}

fn sub(lower: ObjProp, upper: ObjProp) -> Axiom {
    Axiom::SubObjectPropertyOf(vec![lower], upper)
}

/// `size` levels: the first level's property under top, each over the chain of the next
/// level's property and `z`.
fn deep(size: usize) -> Vec<Axiom> {
    let mut axioms = vec![sub(named(A), named(TOP))];
    axioms.extend((0..size).map(|i| chain(&[at(A, i + 1), named(Z)], at(A, i))));
    axioms
}

/// `size` levels of two properties, each over both of the level below in turn.
fn ladder(size: usize) -> Vec<Axiom> {
    let mut axioms = Vec::new();
    for i in 0..size {
        axioms.push(chain(&[at(A, i + 1), at(B, i + 1)], at(A, i)));
        axioms.push(chain(&[at(B, i + 1), at(A, i + 1)], at(B, i)));
    }
    axioms
}

/// `size` properties, each over a chain of its own, all under one hierarchy `size` long.
fn uppers_under_a_long_hierarchy(size: usize) -> Vec<Axiom> {
    let mut axioms: Vec<_> = (0..size)
        .map(|i| chain(&[named(P), at(ZS, i)], at(A, i)))
        .collect();
    axioms.extend((0..size).map(|i| sub(at(A, i), named(T))));
    axioms.extend((0..size).map(|j| sub(at(T, j), at(T, j + 1))));
    axioms
}

/// The check's answer on `axioms`, sorted as a reader keeps them, and the work it counted.
fn checked(axioms: Vec<Axiom>) -> (Option<(ObjProp, ObjProp)>, u64) {
    let mut ontology = Ontology::default();
    ontology.builtin.top_object = Some(TOP);
    ontology.axioms = axioms;
    ontology.axioms.sort_unstable();
    WORK.with(|w| w.set(0));
    let found = impossible_role_order(&ontology);
    (found, WORK.with(Cell::get))
}

/// How much the check's work grows from `size` to twice `size`, on a hierarchy that has
/// the order at both sizes.
fn growth(shape: fn(usize) -> Vec<Axiom>, size: usize) -> f64 {
    let (found, work) = checked(shape(size));
    let (found_doubled, work_doubled) = checked(shape(2 * size));
    assert_eq!(
        (found, found_doubled),
        (None, None),
        "premise: the order exists"
    );
    assert!(work > 0, "premise: the check counts its work");
    work_doubled as f64 / work as f64
}

/// Spec: the check decides whether the order exists in work near-linear in the role
/// hierarchy. A chain of levels, each property over the chain of the next and one more
/// property, doubled in depth: the work grows at most [`NEAR_LINEAR`] times. A search over
/// every pair of the order grows with the cube of the depth, far past it.
#[test]
fn a_deep_chain_costs_work_near_linear_in_its_depth() {
    let grown = growth(deep, 200);
    assert!(
        grown <= NEAR_LINEAR,
        "doubled depth, work grew {grown:.1} times"
    );
}

/// Spec: as for a deep chain, with each level's two properties over both of the level
/// below, so that every level shares the rest of the hierarchy. A search over every pair
/// grows with the cube of the depth.
#[test]
fn a_shared_ladder_costs_work_near_linear_in_its_depth() {
    let grown = growth(ladder, 100);
    assert!(
        grown <= NEAR_LINEAR,
        "doubled depth, work grew {grown:.1} times"
    );
}

/// Spec: the test against the hierarchy (an upper must not reach its lower by
/// inclusions) costs work near-linear too. Many uppers, each a chain's, all under one
/// long hierarchy, doubled: a walk of the hierarchy from each upper grows with the square.
#[test]
fn uppers_under_a_long_hierarchy_cost_work_near_linear_in_their_number() {
    let grown = growth(uppers_under_a_long_hierarchy, 400);
    assert!(grown <= NEAR_LINEAR, "doubled, work grew {grown:.1} times");
}

/// Spec: where the order can't exist, the check reports the pair the QL admission reads
/// (it disputes the lower property), as the check has reported it:
/// - an inclusion against every level: the first upper in property order with a lower it
///   reaches;
/// - one inclusion against the deepest level: that level's pair;
/// - a long chain whose upper is included in its last member: that member and the upper;
/// - two chains over each other at the deepest level: the deeper property, below itself;
/// - the deep chain closed into a cycle: the first property the search of the order's
///   pairs finds below itself.
#[test]
fn an_irregular_hierarchy_reports_the_pair_it_reported() {
    let size = 100;
    let against_every_level = {
        let mut axioms = deep(size);
        axioms.extend((0..size).map(|i| sub(at(A, i), at(A, i + 1))));
        axioms
    };
    let against_the_deepest = {
        let mut axioms = deep(size);
        axioms.push(sub(at(A, size - 1), at(A, size)));
        axioms
    };
    let long_reaching_a_member = {
        let members: Vec<_> = (0..size).map(|i| at(P, i)).collect();
        vec![chain(&members, named(U)), sub(named(U), at(P, size - 1))]
    };
    let two_chains_at_the_deepest = {
        let mut axioms = deep(size);
        axioms.push(chain(&[at(A, size - 1), named(Z)], at(A, size)));
        axioms
    };
    let closed = {
        let mut axioms = deep(size);
        axioms.push(chain(&[named(A), named(Z)], at(A, size)));
        axioms
    };
    let cases = [
        (
            "against every level",
            against_every_level,
            (at(A, 1), at(A, 0)),
        ),
        (
            "against the deepest",
            against_the_deepest,
            (at(A, 100), at(A, 99)),
        ),
        (
            "long, reaching a member",
            long_reaching_a_member,
            (at(P, 99), named(U)),
        ),
        (
            "two chains at the deepest",
            two_chains_at_the_deepest,
            (at(A, 99), at(A, 99)),
        ),
        ("closed into a cycle", closed, (at(A, 71), at(A, 71))),
    ];
    for (name, axioms, pair) in cases {
        assert_eq!(checked(axioms).0, Some(pair), "{name}");
    }
}
