//! The role-order check (*OWL 2 Structural Specification* §11.2) on generated role
//! hierarchies: the work it counts as they grow, the pair it reports, and its decisions
//! against the search over every pair of the order it replaced.

use std::collections::{BTreeMap, HashSet, VecDeque};

use super::role_order::impossible_role_order;
use super::*;
use crate::Ontology;
use crate::fuzz::Rng;

/// The most the check's work may grow when its input doubles: the growth of `n log n`.
const NEAR_LINEAR: f64 = 2.5;

/// A pair of the order: a lower and an upper property expression.
type Pair = (ObjProp, ObjProp);

const TOP: Term = 1;
const Z: Term = 2;
const A: Term = 1_000_000;
const B: Term = 2_000_000;
const C: Term = 3_000_000;
const ZS: Term = 4_000_000;
const P: Term = 5_000_000;
const U: Term = 6_000_000;
const T: Term = 7_000_000;

fn named(t: Term) -> ObjProp {
    ObjProp::Named(t)
}

fn inverse(t: Term) -> ObjProp {
    ObjProp::Inverse(t)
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

/// The deep chain closed into a cycle: the deepest level's property over the chain of the
/// first's and `z`.
fn closed(size: usize) -> Vec<Axiom> {
    let mut axioms = deep(size);
    axioms.push(chain(&[named(A), named(Z)], at(A, size)));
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

/// `size` chains, each upper included in the next chain's first member, the last in the
/// first's: one cycle through every chain and inclusion, and no pair against an inclusion.
fn ring(size: usize) -> Vec<Axiom> {
    let mut axioms = Vec::new();
    for k in 0..size {
        axioms.push(chain(&[at(A, k), named(Z)], at(B, k)));
        axioms.push(sub(at(B, k), at(A, (k + 1) % size)));
    }
    axioms
}

/// `size` chains whose uppers share one inclusion path `size` long into the lower of another
/// chain, whose upper is included in each first chain's lower: regular, and one component
/// holding chains and inclusions in which each of `size` uppers walks the whole path.
fn shared_path(size: usize) -> Vec<Axiom> {
    let mut axioms = vec![chain(&[named(C), named(Z)], named(U))];
    for i in 0..size {
        axioms.push(chain(&[at(A, i), named(Z)], at(B, i)));
        axioms.push(sub(at(B, i), named(T)));
        axioms.push(sub(at(T, i), at(T, i + 1)));
        axioms.push(sub(named(U), at(A, i)));
    }
    axioms.push(sub(at(T, size), named(C)));
    axioms
}

/// A generated hierarchy: its name and its axioms at a size.
type Shape = (&'static str, fn(usize) -> Vec<Axiom>);

fn shape(name: &'static str, axioms: fn(usize) -> Vec<Axiom>) -> Shape {
    (name, axioms)
}

/// Deep, long, wide and shared hierarchies, each with inclusions along and against their
/// order, inverses, symmetric properties, equivalences, and cycles.
fn shapes() -> Vec<Shape> {
    vec![
        shape("deep", deep),
        shape("deep, inclusions along", |s| {
            let along = (0..s).map(|i| sub(at(A, i + 1), at(A, i)));
            deep(s).into_iter().chain(along).collect()
        }),
        shape("deep, one inclusion against at the bottom", |s| {
            let mut axioms = deep(s);
            axioms.push(sub(at(A, s - 1), at(A, s)));
            axioms
        }),
        shape("deep, inclusions against", |s| {
            let against = (0..s).map(|i| sub(at(A, i), at(A, i + 1)));
            deep(s).into_iter().chain(against).collect()
        }),
        shape("deep, closed into a cycle", closed),
        shape("deep, a cycle of two at the bottom", |s| {
            let mut axioms = deep(s);
            axioms.push(chain(&[at(A, s - 1), named(Z)], at(A, s)));
            axioms
        }),
        shape("deep, inverse members", |s| {
            let mut axioms = vec![sub(named(A), named(TOP))];
            axioms.extend((0..s).map(|i| chain(&[inverse(A + i as Term + 1), named(Z)], at(A, i))));
            axioms
        }),
        shape("deep, inverse uppers", |s| {
            (0..s)
                .map(|i| chain(&[at(A, i + 1), named(Z)], inverse(A + i as Term)))
                .collect()
        }),
        shape("deep, symmetric", |s| {
            let symmetric =
                (0..=s).map(|i| Axiom::ObjectCharacteristic(Characteristic::Symmetric, at(A, i)));
            deep(s).into_iter().chain(symmetric).collect()
        }),
        shape("deep, inverse properties", |s| {
            let inverses = (0..=s).map(|i| Axiom::InverseObjectProperties(at(A, i), at(B, i)));
            deep(s).into_iter().chain(inverses).collect()
        }),
        shape("deep, equivalences beside", |s| {
            let equal =
                (0..=s).map(|i| Axiom::EquivalentObjectProperties(vec![at(A, i), at(C, i)]));
            deep(s).into_iter().chain(equal).collect()
        }),
        shape("deep, an equivalence back", |s| {
            let mut axioms = deep(s);
            axioms.push(Axiom::EquivalentObjectProperties(vec![named(A), at(A, 1)]));
            axioms
        }),
        shape("deep, transitivity", |s| {
            let transitive = (0..s).map(|i| chain(&[at(A, i), at(A, i)], at(A, i)));
            deep(s).into_iter().chain(transitive).collect()
        }),
        shape("deep, chains into top", |s| {
            let into_top = (0..s).map(|i| chain(&[at(A, i), named(Z)], named(TOP)));
            deep(s).into_iter().chain(into_top).collect()
        }),
        shape("deep, both ends the upper", |s| {
            let mut axioms = deep(s);
            axioms.push(chain(&[named(A), named(Z), named(A)], named(A)));
            axioms
        }),
        shape("long", |s| {
            let members: Vec<_> = (0..s).map(|i| at(P, i)).collect();
            vec![chain(&members, named(U))]
        }),
        shape("long, the upper reaching a member", |s| {
            let members: Vec<_> = (0..s).map(|i| at(P, i)).collect();
            vec![chain(&members, named(U)), sub(named(U), at(P, s - 1))]
        }),
        shape("wide in", |s| {
            (0..s)
                .map(|i| chain(&[at(P, i), named(Z)], named(U)))
                .collect()
        }),
        shape("wide out", |s| {
            (0..s)
                .map(|i| chain(&[named(P), at(ZS, i)], at(A, i)))
                .collect()
        }),
        shape(
            "uppers under a long hierarchy",
            uppers_under_a_long_hierarchy,
        ),
        shape("shared ladder", ladder),
        shape("shared ladder, inclusions along", |s| {
            let mut axioms = ladder(s);
            for i in 0..s {
                axioms.push(sub(at(A, i + 1), at(A, i)));
                axioms.push(sub(at(B, i + 1), at(B, i)));
            }
            axioms
        }),
        shape("shared ladder, closed", |s| {
            let mut axioms = ladder(s);
            axioms.push(chain(&[named(A), named(Z)], at(A, s)));
            axioms
        }),
        shape("binary tree", |s| {
            (0..s)
                .map(|i| chain(&[at(A, 2 * i + 1), at(A, 2 * i + 2)], at(A, i)))
                .collect()
        }),
        shape("a ring of chains and inclusions", ring),
    ]
}

fn ontology(axioms: Vec<Axiom>) -> Ontology {
    let mut ontology = Ontology::default();
    ontology.builtin.top_object = Some(TOP);
    ontology.axioms = axioms;
    ontology.axioms.sort_unstable();
    ontology
}

/// The check's answer on `axioms`, sorted as a reader keeps them, and the work it counted.
fn checked(axioms: Vec<Axiom>) -> (Option<Pair>, u64) {
    let mut poll = Poll::unstopped();
    let found = impossible_role_order(&ontology(axioms), &mut poll).expect("never stops");
    (found, poll.units())
}

/// How much the check's work grows from `size` to twice `size`, with its answer at both.
fn growth(shape: fn(usize) -> Vec<Axiom>, size: usize) -> (f64, [Option<Pair>; 2]) {
    let (found, work) = checked(shape(size));
    let (found_doubled, work_doubled) = checked(shape(2 * size));
    assert!(work > 0, "premise: the check counts its work");
    (work_doubled as f64 / work as f64, [found, found_doubled])
}

/// Spec: the check decides whether the order exists in work near-linear in the role
/// hierarchy. A chain of levels, each property over the chain of the next and one more
/// property, doubled in depth: the work grows at most [`NEAR_LINEAR`] times. A search over
/// every pair of the order grows with the cube of the depth, far past it.
#[test]
fn a_deep_chain_costs_work_near_linear_in_its_depth() {
    let (grown, found) = growth(deep, 200);
    assert_eq!(found, [None, None], "premise: the order exists");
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
    let (grown, found) = growth(ladder, 100);
    assert_eq!(found, [None, None], "premise: the order exists");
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
    let (grown, found) = growth(uppers_under_a_long_hierarchy, 400);
    assert_eq!(found, [None, None], "premise: the order exists");
    assert!(grown <= NEAR_LINEAR, "doubled, work grew {grown:.1} times");
}

/// Spec: deciding that the order can't exist costs work near-linear as well. The deep
/// chain closed into a cycle, doubled in depth: a search over every pair of the order for
/// one below itself grows with the cube of the depth.
#[test]
fn a_deep_chain_closed_into_a_cycle_costs_work_near_linear_in_its_depth() {
    let (grown, found) = growth(closed, 200);
    assert!(
        found.iter().all(|f| f.is_some_and(|(x, y)| x == y)),
        "premise: the order is reflexive, {found:?}"
    );
    assert!(
        grown <= NEAR_LINEAR,
        "doubled depth, work grew {grown:.1} times"
    );
}

/// Spec: every generated hierarchy, whatever its decision, costs work near-linear in its
/// size: doubled, the work grows at most [`NEAR_LINEAR`] times. Each shape's growth is
/// printed, the ones past it listed.
#[test]
fn every_generated_hierarchy_costs_work_near_linear_in_its_size() {
    let mut past = Vec::new();
    for (name, axioms) in shapes() {
        let (grown, _) = growth(axioms, 200);
        println!("growth | {name} | {grown:.2}");
        if grown > NEAR_LINEAR {
            past.push(format!("{name}: {grown:.1}"));
        }
    }
    assert!(past.is_empty(), "work grew past near-linear: {past:?}");
}

/// Spec: where the order can't exist, the check reports a pair the QL admission reads (it
/// disputes the lower property). Where the order is reflexive, the first upper of the
/// required pairs, in the order of their axioms, on a cycle, below itself. A single inclusion
/// requires its pair too (the SROIQ reading), so an inclusion against a chain's order closes
/// a cycle of required pairs:
/// - an inclusion against every level: the second level's property (the first inclusion's
///   upper);
/// - one inclusion against the deepest level: the deepest level's property (that inclusion's
///   upper);
/// - a long chain whose upper is included in its last member: the chain's upper;
/// - a chain of two whose upper is included in its first member: that upper.
///
/// A chain of more than two whose first and last elements are its upper requires that upper
/// below itself:
/// - two chains over each other at the deepest level: the deepest level's property;
/// - the deep chain closed into a cycle: the closing chain's upper, the deepest level's;
/// - a chain whose middle element is its upper, then a chain whose first and last elements
///   are its upper: the first chain's upper;
/// - a chain of three whose middle element is the inverse of top, its upper: that inverse.
#[test]
fn an_irregular_hierarchy_reports_its_pair() {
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
    let cases = [
        (
            "against every level",
            against_every_level,
            (at(A, 1), at(A, 1)),
        ),
        (
            "against the deepest",
            against_the_deepest,
            (at(A, 100), at(A, 100)),
        ),
        (
            "long, reaching a member",
            long_reaching_a_member,
            (named(U), named(U)),
        ),
        (
            "a chain's upper included in its first member",
            vec![
                chain(&[named(A), named(Z)], named(P)),
                sub(named(P), named(A)),
            ],
            (named(P), named(P)),
        ),
        (
            "two chains at the deepest",
            two_chains_at_the_deepest,
            (at(A, 100), at(A, 100)),
        ),
        (
            "closed into a cycle",
            closed(size),
            (at(A, 100), at(A, 100)),
        ),
        (
            "a middle element, then both ends",
            vec![
                chain(&[at(A, 0), at(A, 1), named(Z)], at(A, 1)),
                chain(&[at(A, 2), named(Z), at(A, 2)], at(A, 2)),
            ],
            (at(A, 1), at(A, 1)),
        ),
        (
            "the inverse of top in the middle",
            vec![chain(&[named(P), inverse(TOP), named(P)], inverse(TOP))],
            (inverse(TOP), inverse(TOP)),
        ),
    ];
    for (name, axioms, pair) in cases {
        assert_eq!(checked(axioms).0, Some(pair), "{name}");
    }
}

/// Spec (§11.2 read the SROIQ way, Horrocks, Kutz and Sattler 2006): single inclusions take
/// part in the order, except within one role class.
/// - P ⊑ A, Q ⊑ B, C∘B ⊑ P, A∘C ⊑ Q pass §11.2 as printed (B, C < P and A, C < Q), but the
///   inclusions add P < A and Q < B, closing B < P < A < Q < B: reported, Q below itself (the
///   first required upper on the cycle; the chain A∘C ⊑ Q sorts first).
/// - A hierarchy of inclusions alone, without a cycle, has an order: nothing reported.
/// - A chain into B beside B ≡ C, beside B and C inverse to each other, beside B symmetric,
///   or beside B ⊑ C and C ⊑ B: B and C are one role (a cycle of inclusions), with no order
///   between them, so nothing is reported.
#[test]
fn single_inclusions_join_the_order_except_within_one_role_class() {
    let q = named(U);
    let five = vec![
        sub(named(P), named(A)),
        sub(q, named(B)),
        chain(&[named(C), named(B)], named(P)),
        chain(&[named(A), named(C)], q),
    ];
    assert_eq!(checked(five).0, Some((q, q)), "the five-property cycle");
    let plain = vec![
        sub(named(P), named(A)),
        sub(named(A), named(B)),
        sub(named(B), named(C)),
    ];
    assert_eq!(checked(plain).0, None, "inclusions alone");
    let into_b = chain(&[named(A), named(Z)], named(B));
    let one_role = [
        (
            "equivalent",
            vec![Axiom::EquivalentObjectProperties(vec![named(B), named(C)])],
        ),
        (
            "inverse",
            vec![Axiom::InverseObjectProperties(named(B), named(C))],
        ),
        (
            "symmetric",
            vec![Axiom::ObjectCharacteristic(
                Characteristic::Symmetric,
                named(B),
            )],
        ),
        (
            "both ways",
            vec![sub(named(B), named(C)), sub(named(C), named(B))],
        ),
    ];
    for (name, mut axioms) in one_role {
        axioms.push(into_b.clone());
        assert_eq!(checked(axioms).0, None, "{name}");
    }
}

/// The check as it was before its work was near-linear: every pair of the least order by a
/// breadth-first search from the required pairs, and the first `(x, x)` it takes; where
/// there is none, each upper's walk of the hierarchy for a lower it reaches. With the pairs.
/// At a chain of more than two whose first and last elements are its upper, it returns that
/// upper below itself at its scan, before any pair, as it did; with `scan_returns` false it
/// holds that upper below itself as a required pair instead. A single inclusion `S ⊑ R`
/// requires `S < R` too (the SROIQ reading), unless S and R reach each other by inclusions.
fn reference(ontology: &ReadView, scan_returns: bool) -> (Option<Pair>, HashSet<Pair>) {
    let top = ontology.builtin.top_object.map(ObjProp::Named);
    let hierarchy = reference_hierarchy(ontology);
    let reaches = |from: ObjProp, to: ObjProp| {
        let mut seen = HashSet::new();
        let mut todo = vec![from];
        while let Some(p) = todo.pop() {
            if p == to {
                return true;
            }
            if seen.insert(p) {
                todo.extend(hierarchy.get(&p).into_iter().flatten().copied());
            }
        }
        false
    };
    let mut pairs = VecDeque::new();
    for axiom in &ontology.axioms {
        let Axiom::SubObjectPropertyOf(chain, upper) = axiom else {
            continue;
        };
        if Some(*upper) == top {
            continue;
        }
        if let [lower] = chain.as_slice() {
            if !(reaches(*lower, *upper) && reaches(*upper, *lower)) {
                pairs.push_back((*lower, *upper));
            }
            continue;
        }
        if chain.len() < 2 {
            continue;
        }
        let last = chain.len() - 1;
        let required = match (chain[0] == *upper, chain[last] == *upper) {
            (true, true) if last == 1 => continue,
            (true, true) if scan_returns => return (Some((*upper, *upper)), HashSet::new()),
            (true, true) => std::slice::from_ref(upper),
            (true, false) => &chain[1..],
            (false, true) => &chain[..last],
            (false, false) => chain,
        };
        pairs.extend(required.iter().map(|&lower| (lower, *upper)));
    }
    let mut seen = HashSet::new();
    pairs.retain(|&pair| seen.insert(pair));
    let mut first_reflexive = None;
    let mut before: BTreeMap<ObjProp, Vec<ObjProp>> = BTreeMap::new();
    let mut after: HashMap<ObjProp, Vec<ObjProp>> = HashMap::new();
    while let Some((lower, upper)) = pairs.pop_front() {
        if lower == upper {
            first_reflexive.get_or_insert((lower, upper));
        }
        let predecessors = before
            .get(&lower)
            .into_iter()
            .flatten()
            .map(|&p| (p, upper));
        let successors = after.get(&upper).into_iter().flatten().map(|&s| (lower, s));
        let inverted = matches!(upper, ObjProp::Named(_)).then(|| (lower.inverse(), upper));
        let next: Vec<_> = predecessors.chain(successors).chain(inverted).collect();
        pairs.extend(next.into_iter().filter(|&p| seen.insert(p)));
        before.entry(upper).or_default().push(lower);
        after.entry(lower).or_default().push(upper);
    }
    if first_reflexive.is_some() {
        return (first_reflexive, seen);
    }
    let mut reached = HashSet::new();
    let mut todo = Vec::new();
    for &upper in before.keys() {
        reached.clear();
        todo.push(upper);
        while let Some(lower) = todo.pop() {
            if !reached.insert(lower) {
                continue;
            }
            if seen.contains(&(lower, upper)) {
                return (Some((lower, upper)), seen);
            }
            todo.extend(hierarchy.get(&lower).into_iter().flatten().copied());
        }
    }
    (None, seen)
}

/// The hierarchy §11.1's `→` gives, each inclusion with its inverses', as the reference reads
/// it: single inclusions, equivalences, inverse properties, symmetric properties.
fn reference_hierarchy(ontology: &ReadView) -> HashMap<ObjProp, Vec<ObjProp>> {
    let mut hierarchy: HashMap<ObjProp, Vec<ObjProp>> = HashMap::new();
    let mut include = |lower: ObjProp, upper: ObjProp| {
        for (a, b) in [(lower, upper), (lower.inverse(), upper.inverse())] {
            hierarchy.entry(a).or_default().push(b);
        }
    };
    for axiom in &ontology.axioms {
        match axiom {
            Axiom::SubObjectPropertyOf(chain, upper) if chain.len() == 1 => {
                include(chain[0], *upper)
            }
            Axiom::EquivalentObjectProperties(ps) => {
                for pair in ps.windows(2) {
                    include(pair[0], pair[1]);
                    include(pair[1], pair[0]);
                }
            }
            Axiom::InverseObjectProperties(a, b) => {
                include(*a, b.inverse());
                include(b.inverse(), *a);
            }
            Axiom::ObjectCharacteristic(Characteristic::Symmetric, p) => include(*p, p.inverse()),
            _ => {}
        }
    }
    hierarchy
}

/// Whether the check agrees with [`reference`] on `axioms`: the same decision; against the
/// hierarchy, the same pair; where the order is reflexive, a property the reference's order
/// holds below itself. Where the reference returns at its scan, before any pair, that order
/// is its order with the scanned chain's upper held below itself.
fn agrees(axioms: Vec<Axiom>) -> Result<(), String> {
    let ontology = ontology(axioms);
    let (old, pairs) = reference(&ontology, true);
    let new = impossible_role_order(&ontology, &mut Poll::unstopped()).expect("never stops");
    match (old, new) {
        (None, None) => Ok(()),
        (Some((l, u)), Some((x, y))) if l == u => {
            let pairs = if pairs.is_empty() {
                reference(&ontology, false).1
            } else {
                pairs
            };
            if x == y && pairs.contains(&(x, x)) {
                Ok(())
            } else {
                Err(format!("reflexive at {l:?}; reported {:?}", (x, y)))
            }
        }
        (Some(old), Some(new)) if old.0 != old.1 && old == new => Ok(()),
        (old, new) => Err(format!("reference {old:?}, check {new:?}")),
    }
}

/// Spec: the check decides as the search over every pair of the order it replaced, on
/// every generated hierarchy at small sizes and on random small role hierarchies (chains
/// with inverses, into top or with their upper at an end, inclusions, equivalences, inverse
/// and symmetric properties): the same decision, the same pair against the hierarchy, and
/// for a reflexive order a property that order holds below itself. Also on uppers sharing
/// one inclusion path, whose work grows with their number times the path's length.
#[test]
fn the_check_decides_as_the_search_over_every_pair() {
    let mut wrong = Vec::new();
    let shared = shape("uppers sharing an inclusion path", shared_path);
    for (name, axioms) in shapes().into_iter().chain([shared]) {
        for size in [2, 5, 13] {
            if let Err(why) = agrees(axioms(size)) {
                wrong.push(format!("{name} at {size}: {why}"));
            }
        }
    }
    let properties: Vec<Term> = (0..5).map(|i| A + i).collect();
    for seed in 0..4000 {
        let mut rng = Rng::new(seed);
        let expression = |rng: &mut Rng| {
            let p = properties[rng.below(properties.len() as u64) as usize];
            if rng.one_in(4) { inverse(p) } else { named(p) }
        };
        let mut axioms = Vec::new();
        for _ in 0..=rng.below(6) {
            axioms.push(match rng.below(6) {
                0 | 1 => {
                    let members: Vec<_> = (0..2 + rng.below(3))
                        .map(|_| expression(&mut rng))
                        .collect();
                    let upper = match rng.below(8) {
                        0 | 1 => members[0],
                        2 | 3 => members[members.len() - 1],
                        4 => named(TOP),
                        _ => expression(&mut rng),
                    };
                    chain(&members, upper)
                }
                2 => sub(expression(&mut rng), expression(&mut rng)),
                3 => Axiom::EquivalentObjectProperties(
                    (0..2 + rng.below(2))
                        .map(|_| expression(&mut rng))
                        .collect(),
                ),
                4 => Axiom::InverseObjectProperties(expression(&mut rng), expression(&mut rng)),
                _ => Axiom::ObjectCharacteristic(Characteristic::Symmetric, expression(&mut rng)),
            });
        }
        if let Err(why) = agrees(axioms.clone()) {
            wrong.push(format!("seed {seed}: {why}; {axioms:?}"));
        }
    }
    assert!(wrong.is_empty(), "{} disagree: {wrong:#?}", wrong.len());
}
