//! Walks over class expressions and data ranges shared along every path of a DAG: each
//! level uses the one below twice, so depth `d` holds O(d) expressions but 2^d paths.
//!
//! Spec (the DL resource contract's linear walks): the profile, signature and
//! normalisation walks visit each expression once per walk, so the work units they count
//! grow with the DAG's expressions and edges, not with its paths; a wide operand list is
//! as many units as it has elements; and the task's stop is polled every
//! `nrese_exec::POLL_UNITS` units, a stop being its own result.

use std::cell::Cell;
use std::time::{Duration, Instant};

use nrese_exec::Stop;
use nrese_owl::{
    Axiom, ClassExpr, DataRange, ExprId, ObjProp, Ontology, Options, Poll, RangeId,
    normalise_within, profile,
};

const P: u64 = 1;
const D: u64 = 2;
const INTEGER: u64 = 3;
const C: u64 = 4;

fn class(o: &mut Ontology, e: ClassExpr) -> ExprId {
    ExprId(o.classes.intern(e))
}

fn range(o: &mut Ontology, r: DataRange) -> RangeId {
    RangeId(o.ranges.intern(r))
}

fn axiom(o: &mut Ontology, a: Axiom) {
    o.axioms.push(a);
    o.sources.push(Vec::new());
}

fn and(o: &mut Ontology, mut xs: Vec<ExprId>) -> ExprId {
    xs.sort_unstable();
    class(o, ClassExpr::And(xs))
}

fn or(o: &mut Ontology, mut xs: Vec<ExprId>) -> ExprId {
    xs.sort_unstable();
    class(o, ClassExpr::Or(xs))
}

/// The shapes, each `C ⊑ X_d` over a level `X_i` built from `X_(i-1)` twice.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// `X_i = X_(i-1) ⊓ ∃p.X_(i-1)`.
    Some,
    /// `X_i = X_(i-1) ⊓ (X_(i-1) ⊓ A_i)`: conjunct splitting.
    And,
    /// `X_i = X_(i-1) ⊔ (X_(i-1) ⊔ A_i)`: flattening.
    Or,
    /// `X_i = (A_i ⊔ X_(i-1)) ⊓ (B_i ⊔ X_(i-1))`: distribution, each level's unions over
    /// its intersection.
    Mixed,
    /// `C ⊑ ∃d.D_d` and `range(d) = D_d`, `D_i = D_(i-1) ∩ (D_(i-1) ∩ xsd:integer)`.
    Range,
}

fn dag(shape: Shape, depth: u64) -> Ontology {
    let mut o = Ontology::default();
    let c = class(&mut o, ClassExpr::Class(C));
    let top = match shape {
        Shape::Range => {
            let integer = range(&mut o, DataRange::Datatype(INTEGER));
            let mut x = integer;
            for _ in 1..=depth {
                let mut inner = vec![x, integer];
                inner.sort_unstable();
                let inner = range(&mut o, DataRange::And(inner));
                let mut outer = vec![x, inner];
                outer.sort_unstable();
                x = range(&mut o, DataRange::And(outer));
            }
            axiom(&mut o, Axiom::DataPropertyRange(D, x));
            class(&mut o, ClassExpr::DataSome(D, x))
        }
        _ => {
            let mut x = class(&mut o, ClassExpr::Class(1_000));
            for i in 1..=depth {
                let a = class(&mut o, ClassExpr::Class(1_000 + i));
                x = match shape {
                    Shape::Some => {
                        let some = class(&mut o, ClassExpr::Some(ObjProp::Named(P), x));
                        and(&mut o, vec![x, some])
                    }
                    Shape::And => {
                        let inner = and(&mut o, vec![x, a]);
                        and(&mut o, vec![x, inner])
                    }
                    Shape::Or => {
                        let inner = or(&mut o, vec![x, a]);
                        or(&mut o, vec![x, inner])
                    }
                    Shape::Mixed => {
                        let b = class(&mut o, ClassExpr::Class(2_000 + i));
                        let left = or(&mut o, vec![a, x]);
                        let right = or(&mut o, vec![b, x]);
                        and(&mut o, vec![left, right])
                    }
                    Shape::Range => unreachable!(),
                };
            }
            x
        }
    };
    axiom(&mut o, Axiom::SubClassOf(c, top));
    o
}

/// A walk of an ontology under a poll.
type Walk = fn(&Ontology, &mut Poll<'_>) -> Result<(), Stop>;

/// The units a walk of `o` counts, and its answer's being there.
fn units(o: &Ontology, walk: Walk) -> u64 {
    let mut poll = Poll::unstopped();
    walk(o, &mut poll).expect("nothing stops it");
    poll.units()
}

fn profiles(o: &Ontology, poll: &mut Poll<'_>) -> Result<(), Stop> {
    profile::of_ontology_within(o, poll).map(drop)
}

fn signature(o: &Ontology, poll: &mut Poll<'_>) -> Result<(), Stop> {
    profile::signature_within(o, poll).map(drop)
}

fn normalised(o: &Ontology, poll: &mut Poll<'_>) -> Result<(), Stop> {
    normalise_within(o, Options::default(), poll).map(drop)
}

/// The normalisation with its unfolding of definitions first, as the tableau runs it.
fn unfolding(o: &Ontology, poll: &mut Poll<'_>) -> Result<(), Stop> {
    let options = Options {
        lazy_definitions: true,
        ..Options::default()
    };
    normalise_within(o, options, poll).map(drop)
}

/// Each walk's units at depths 10, 20 and 40 of each shape grow at most linearly: twice
/// the depth, at most twice the units (and a constant), where the paths square.
#[test]
fn every_walk_counts_units_linear_in_a_shared_dag() {
    for shape in [
        Shape::Some,
        Shape::And,
        Shape::Or,
        Shape::Mixed,
        Shape::Range,
    ] {
        for (name, walk) in WALKS {
            let counts: Vec<u64> = [10, 20, 40]
                .into_iter()
                .map(|depth| units(&dag(shape, depth), walk))
                .collect();
            println!("units {shape:?} {name} at depths 10, 20, 40: {counts:?}");
            for pair in counts.windows(2) {
                assert!(
                    pair[1] <= 2 * pair[0] + 64,
                    "{shape:?} {name}: {counts:?} grows faster than the DAG"
                );
            }
        }
    }
}

/// A wide enumeration under a complement, `C ⊑ ¬{a_1, …, a_n}`, is `n` units and more of
/// the normalisation's work (each member its own literal), not one: the poll sees it.
#[test]
fn a_wide_enumeration_in_negative_position_counts_each_member() {
    const MEMBERS: u64 = 100_000;
    let mut o = Ontology::default();
    let c = class(&mut o, ClassExpr::Class(C));
    let members = class(
        &mut o,
        ClassExpr::OneOf((10_000..10_000 + MEMBERS).collect()),
    );
    let not = class(&mut o, ClassExpr::Not(members));
    axiom(&mut o, Axiom::SubClassOf(c, not));
    let counted = units(&o, normalised);
    println!("units of a {MEMBERS}-member enumeration's complement: {counted}");
    assert!(counted >= 2 * MEMBERS, "{counted} units");
    assert!(counted <= 64 * MEMBERS, "{counted} units");
}

/// The walks, by name.
const WALKS: [(&str, Walk); 4] = [
    ("profile", profiles),
    ("signature", signature),
    ("normalise", normalised),
    ("unfolding", unfolding),
];

/// A wide union DAG and, beside it, a complement of 200,000 members: bulk work (copies,
/// sorts, a member a literal) between the expressions.
fn wide() -> Ontology {
    let mut o = dag(Shape::Or, 3_000);
    let c = class(&mut o, ClassExpr::Class(C));
    let members = class(&mut o, ClassExpr::OneOf((10_000..210_000).collect()));
    let not = class(&mut o, ClassExpr::Not(members));
    axiom(&mut o, Axiom::SubClassOf(c, not));
    o
}

/// The polls a walk of `o` makes, its stop held from the `at`-th on: its answer, and how
/// many polls it made.
fn stopped_at(o: &Ontology, walk: Walk, at: usize) -> (Result<(), Stop>, usize) {
    let polls = Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() >= at
    };
    let answer = Poll::new(&stop).and_then(|mut poll| walk(o, &mut poll));
    (answer, polls.get())
}

/// A stop at an eighth, a quarter and a half of an unstopped walk's polls is inside its
/// work: each walk ends with the stop, at that poll and with none after it, never with a
/// partial result. A bulk operation counted up front and done in one piece would poll
/// past it.
#[test]
fn a_stop_fired_inside_each_walk_ends_it_with_the_stop() {
    let o = wide();
    for (name, walk) in WALKS {
        let (_, whole) = stopped_at(&o, walk, usize::MAX);
        for part in [8, 4, 2] {
            let at = whole / part;
            let (answer, polls) = stopped_at(&o, walk, at);
            println!("{name}: stop at poll {at} of {whole}: {answer:?} after {polls}");
            assert_eq!(answer, Err(Stop::Cancelled), "{name}");
            assert_eq!(polls, at, "{name}: no poll after the stop");
        }
    }
}

/// `n` named classes no axiom uses: expressions only a pass over all of them reads.
fn bare_classes(n: u64) -> Ontology {
    let mut o = Ontology::default();
    for i in 0..n {
        class(&mut o, ClassExpr::Class(1_000_000 + i));
    }
    o
}

/// Spec (`profile::signature_within`: its pass over the named classes a chunk of units at a
/// time): 500,000 classes are some 122 polls, and a stop at the 61st ends the pass inside
/// them, with no poll after it.
#[test]
fn a_stop_inside_the_signatures_classes_ends_it_there() {
    let (answer, polls) = stopped_at(&bare_classes(500_000), signature, 61);
    assert_eq!((answer, polls), (Err(Stop::Cancelled), 61));
}

/// Spec (`profile::premise_within`: its scan for data values each expression a unit): over
/// 500,000 classes the signature and the named individuals' pass are some 122 polls each,
/// and the scan as many after them; a stop at the 305th, halfway through the scan, ends it
/// there.
#[test]
fn a_stop_inside_the_premises_scan_for_data_values_ends_it_there() {
    fn premise(o: &Ontology, poll: &mut Poll<'_>) -> Result<(), Stop> {
        profile::premise_within(o, poll).map(drop)
    }
    let (answer, polls) = stopped_at(&bare_classes(500_000), premise, 305);
    assert_eq!((answer, polls), (Err(Stop::Cancelled), 305));
}

/// A measurement: the longest time between two polls of each walk over the 40-level DAGs
/// and the wide one, against a one-second `dl.timeout`. Read by the kit, never asserted.
#[test]
#[ignore = "a measurement, run by the kit"]
fn the_longest_gap_between_polls_is_short_against_a_second() {
    let cases = [
        ("some-40", dag(Shape::Some, 40)),
        ("and-40", dag(Shape::And, 40)),
        ("or-40", dag(Shape::Or, 40)),
        ("mixed-40", dag(Shape::Mixed, 40)),
        ("range-40", dag(Shape::Range, 40)),
        ("wide", wide()),
    ];
    for (case, o) in &cases {
        for (name, walk) in WALKS {
            let last = Cell::new(Instant::now());
            let longest = Cell::new(Duration::ZERO);
            let stop = || {
                let now = Instant::now();
                longest.set(longest.get().max(now - last.get()));
                last.set(now);
                false
            };
            let mut poll = Poll::new(&stop).expect("never stops");
            walk(o, &mut poll).expect("never stops");
            longest.set(longest.get().max(last.get().elapsed()));
            println!(
                "gap {case} {name}: longest {:?} over {} units",
                longest.get(),
                poll.units()
            );
        }
    }
}

/// A chain of single-operand intersections `⊓(⊓(… A))`, each level in its own axiom: as a
/// superclass, a complemented superclass, a subclass and an asserted class. The profile
/// walk decides each level once per position, not each level's whole chain below it, so
/// 200,000 levels (2·10^10 steps unwrapped level by level) count at most 16 units each. A
/// quadratic walk that leaves its steps uncounted fails by `LIMIT` alone, far above the linear
/// walk's time and, in the unoptimised test profile, far below the quadratic one's; on a thread,
/// so it fails rather than hangs.
#[test]
fn a_chain_of_single_operand_intersections_is_walked_once_a_level() {
    const LENGTH: u64 = 200_000;
    const LIMIT: Duration = Duration::from_secs(120);
    type Place = fn(&mut Ontology, ExprId, ExprId, u64) -> Axiom;
    let places: [(&str, Place); 4] = [
        ("superclass", |_, c, x, _| Axiom::SubClassOf(c, x)),
        ("complement", |o, c, x, _| {
            Axiom::SubClassOf(c, class(o, ClassExpr::Not(x)))
        }),
        ("subclass", |_, c, x, _| Axiom::SubClassOf(x, c)),
        ("assertion", |_, _, x, i| {
            Axiom::ClassAssertion(x, 5_000_000 + i)
        }),
    ];
    for (name, place) in places {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut o = Ontology::default();
            let mut x = class(&mut o, ClassExpr::Class(1_000));
            for i in 0..LENGTH {
                x = class(&mut o, ClassExpr::And(vec![x]));
                let c = class(&mut o, ClassExpr::Class(1_000_000 + i));
                let a = place(&mut o, c, x, i);
                axiom(&mut o, a);
            }
            let started = Instant::now();
            let counted = units(&o, profiles);
            send.send((started.elapsed(), counted)).ok();
        });
        let (took, counted) = receive
            .recv_timeout(LIMIT)
            .unwrap_or_else(|_| panic!("{name}: no answer within {LIMIT:?}"));
        println!("profile of a {LENGTH}-level chain as {name}: {took:?}, {counted} units");
        assert!(counted <= 16 * LENGTH, "{name}: {counted} units");
    }
}

/// Spec (the structural transformation's naming of a shared conjunction: one fresh
/// definition, split on its own): `n` inclusions `A_i ⊑ W` under one 300-way conjunction
/// `W` give the definition's 300 clauses once and one link a use, never `n · 300`: exactly
/// `300 + n` clauses, for 200 and 400 uses.
#[test]
fn a_shared_wide_conjunction_is_split_once_for_all_its_uses() {
    const WIDTH: u64 = 300;
    for uses in [200, 400] {
        let mut o = Ontology::default();
        let conjuncts = (0..WIDTH)
            .map(|i| class(&mut o, ClassExpr::Class(10_000 + i)))
            .collect();
        let w = and(&mut o, conjuncts);
        for i in 0..uses {
            let a = class(&mut o, ClassExpr::Class(100_000 + i));
            axiom(&mut o, Axiom::SubClassOf(a, w));
        }
        let clauses = nrese_owl::normalise(&o).clauses.len() as u64;
        println!("{uses} uses of a {WIDTH}-way conjunction: {clauses} clauses");
        assert_eq!(clauses, WIDTH + uses, "{uses} uses");
    }
}
