//! The planner's upper bound (`Snapshot::upper_bound_in`, `CountedSnapshot::upper_bound`):
//! what an estimate must be. Over stores whose equality classes expand reads, in every read
//! model, graph selection and choice of bound and free positions, it is at least what the
//! read shows (its rows), so zero only where the read shows none; asked up to a limit, it is
//! at least the smaller of the two and never more than the whole bound; a stop within it
//! is told.

use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Term};

use crate::engine::InferredSubset;
use crate::quad::{GraphSelector, QuadPattern};
use crate::{
    EncodedQuad, EncodedTriple, Engine, EngineConfig, ReadModel, Snapshot, TermId, Transaction,
};

const SAME_AS: &str = "http://www.w3.org/2002/07/owl#sameAs";

fn node(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{name}"))
}

fn same_as() -> NamedNode {
    NamedNode::new_unchecked(SAME_AS)
}

/// A store `build` writes, committed, with equality by representatives installed under
/// `owl:sameAs` (its classes expand the reads of the default graph).
fn store(build: impl FnOnce(&mut Transaction<'_>)) -> Engine {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    let id = tx.intern(same_as().as_ref().into());
    build(&mut tx);
    tx.commit().unwrap();
    engine.transaction().install(Some(id), None);
    engine
}

fn insert(
    tx: &mut Transaction<'_>,
    s: &NamedNode,
    p: &NamedNode,
    o: impl Into<Term>,
    g: GraphName,
) {
    tx.insert(Quad::new(s.clone(), p.clone(), o.into(), g).as_ref());
}

/// The bound of `pattern` in `model` against the rows the read shows, and asked up to
/// limits against the whole bound.
fn holds(snapshot: &Snapshot, model: ReadModel, pattern: &QuadPattern, what: &str) -> u64 {
    let shown = snapshot.quads_for_pattern_in(model, pattern).count() as u64;
    let bound = snapshot.upper_bound_in(model, pattern);
    assert!(
        bound >= shown,
        "{what}: {model:?} {pattern:?}: bound {bound} under the {shown} rows shown"
    );
    let counted = snapshot.counted();
    for limit in [0, 1, 2, 7] {
        let at = counted
            .upper_bound(model, pattern, limit, &|_| true)
            .expect("never stopped");
        assert!(
            at >= bound.min(limit) && at <= bound,
            "{what}: {model:?} {pattern:?}: {at} asked up to {limit}, the whole bound {bound}"
        );
    }
    bound
}

/// Every read model and graph selection (the named graphs `graphs` too), each position free
/// or one of `terms`: `holds` of each.
fn every_read(snapshot: &Snapshot, terms: &[TermId], graphs: &[TermId], what: &str) {
    let mut selectors = vec![
        GraphSelector::Any,
        GraphSelector::AnyNamed,
        GraphSelector::Exact(TermId::DEFAULT_GRAPH),
    ];
    selectors.extend(graphs.iter().map(|&g| GraphSelector::Exact(g)));
    let positions: Vec<Option<TermId>> = std::iter::once(None)
        .chain(terms.iter().copied().map(Some))
        .collect();
    for model in [
        ReadModel::Asserted,
        ReadModel::Inferred,
        ReadModel::Materialised,
    ] {
        for &graph in &selectors {
            for &subject in &positions {
                for &predicate in &positions {
                    for &object in &positions {
                        let pattern = QuadPattern {
                            subject,
                            predicate,
                            object,
                            graph,
                        };
                        holds(snapshot, model, &pattern, what);
                    }
                }
            }
        }
    }
}

fn id(snapshot: &Snapshot, term: impl Into<Term>) -> TermId {
    let term: Term = term.into();
    snapshot.lookup(term.as_ref()).expect("interned")
}

/// A case's name and its `b p z` statements, each in a named graph or (`None`) the default.
type Case<'a> = (&'a str, &'a [(&'a NamedNode, Option<&'a NamedNode>)]);

/// The reads the attack on an exact count found its holes in, bounded as every read is:
/// a class `a, b` represented by `a` (interned first), `a p z` asserted in the default graph,
/// and (A1) nothing else, read inferred only; (A2) `b p z` in a named graph, read with `b`
/// bound; (A3) `b p z` in two named graphs, and in the default graph too. And the hidden
/// copy: with `b p z` only in a named graph, the default graph's `b p z` shows no row while
/// its bound is positive, as an estimate may be; and a pattern no stored statement matches
/// is bounded by 0.
#[test]
fn the_bound_covers_every_read_of_the_hidden_copies() {
    let [a, b, p, z, q, g1, g2] = ["a", "b", "p", "z", "q", "g1", "g2"].map(node);
    let cases: [Case<'_>; 4] = [
        ("A1, inferred only", &[]),
        ("A2 and the hidden copy, b p z named", &[(&b, Some(&g1))]),
        (
            "A3, b p z in two named graphs",
            &[(&b, Some(&g1)), (&b, Some(&g2))],
        ),
        (
            "A3, and in the default graph",
            &[(&b, Some(&g1)), (&b, Some(&g2)), (&b, None)],
        ),
    ];
    for (what, statements) in cases {
        let engine = store(|tx| {
            insert(tx, &a, &same_as(), b.clone(), GraphName::DefaultGraph);
            insert(tx, &a, &p, z.clone(), GraphName::DefaultGraph);
            insert(tx, &q, &q, q.clone(), node("other").into());
            for &(subject, graph) in statements {
                let graph = graph.map_or(GraphName::DefaultGraph, |g| g.clone().into());
                insert(tx, subject, &p, z.clone(), graph);
            }
        });
        let snapshot = engine.snapshot();
        let terms = [&a, &b, &p, &z].map(|t| id(&snapshot, t.clone()));
        let graphs = [&g1, &g2].map(|g| snapshot.lookup(g.as_ref().into()));
        let graphs: Vec<TermId> = graphs.into_iter().flatten().collect();
        every_read(&snapshot, &terms, &graphs, what);
        let [a, b, p, z] = terms;
        let default = GraphSelector::Exact(TermId::DEFAULT_GRAPH);
        if what.starts_with("A2") {
            let hidden = QuadPattern {
                subject: Some(b),
                predicate: Some(p),
                object: Some(z),
                graph: default,
            };
            let bound = holds(&snapshot, ReadModel::Materialised, &hidden, what);
            let shown = snapshot.quads_for_pattern_in(ReadModel::Materialised, &hidden);
            assert_eq!(shown.count(), 0, "the copy of a p z for b is hidden");
            assert!(bound > 0, "an estimate may count a hidden copy");
        }
        let unmatched = QuadPattern {
            subject: Some(a),
            predicate: Some(z),
            object: None,
            graph: GraphSelector::Any,
        };
        assert_eq!(
            snapshot.upper_bound_in(ReadModel::Materialised, &unmatched),
            0,
            "{what}: nothing stored matches"
        );
    }
}

/// Past the cap on the stored scan's work, the bound of an alias's read still counts the rows
/// of the named graphs, read with the alias itself.
///
/// - Spec: B1, the bound is at least what the read shows, its stored matches bounded by their
///   runs' range lengths past the cap.
/// - Input: a class `a, b` represented by `a`; 100 `a p o{i}` in the default graph (more than
///   the cap's work); 300 `b p n{j}` in a named graph.
/// - Expected: the bound of `b p ?o` in any graph covers its 400 rows, more than the default
///   graph's range weighed by the class (100 × 2).
#[test]
fn past_the_cap_an_alias_named_rows_are_bounded() {
    let [a, b, p, g] = ["a", "b", "p", "g"].map(node);
    let engine = store(|tx| {
        insert(tx, &a, &same_as(), b.clone(), GraphName::DefaultGraph);
        for i in 0..100 {
            insert(tx, &a, &p, node(&format!("o{i}")), GraphName::DefaultGraph);
        }
        for j in 0..300 {
            insert(tx, &b, &p, node(&format!("n{j}")), g.clone().into());
        }
    });
    let snapshot = engine.snapshot();
    let pattern = QuadPattern {
        subject: Some(id(&snapshot, b.clone())),
        predicate: Some(id(&snapshot, p.clone())),
        object: None,
        graph: GraphSelector::Any,
    };
    let shown = snapshot
        .quads_for_pattern_in(ReadModel::Materialised, &pattern)
        .count();
    assert_eq!(shown, 400, "the fixture: 100 copies and 300 named rows");
    holds(&snapshot, ReadModel::Materialised, &pattern, "past the cap");
}

/// A xorshift generator, one seed per store.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Over random stores: classes of IRIs, of a predicate and of a literal (`x sameAs y`, the
/// object any term), statements asserted in the default graph and in two named graphs and
/// inferred in the default graph, among them reflexive and canonical ones. Each committed,
/// and with pending inserts, and read canonically: random reads of each, every model and
/// graph selection, `holds`.
#[test]
fn the_bound_holds_of_random_stores_over_representatives() {
    let iris: Vec<NamedNode> = (0..6).map(|i| node(&format!("e{i}"))).collect();
    let predicates = [node("p0"), node("p1")];
    let literals = [
        Literal::new_simple_literal("l0"),
        Literal::new_simple_literal("l1"),
    ];
    let graphs = [node("g0"), node("g1")];
    let subjects: Vec<NamedNode> = iris.iter().chain(&predicates).cloned().collect();
    let objects: Vec<Term> = subjects
        .iter()
        .cloned()
        .map(Term::from)
        .chain(literals.iter().cloned().map(Term::from))
        .collect();
    for seed in 1..=40u64 {
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let statement = |random: &mut Random| {
            let s = subjects[random.below(subjects.len())].clone();
            let p = predicates[random.below(predicates.len())].clone();
            let o = objects[random.below(objects.len())].clone();
            (s, p, o, random.below(4))
        };
        let edges: Vec<(NamedNode, Term)> = (0..1 + random.below(5))
            .map(|_| {
                (
                    subjects[random.below(subjects.len())].clone(),
                    objects[random.below(objects.len())].clone(),
                )
            })
            .collect();
        let facts: Vec<_> = (0..4 + random.below(12))
            .map(|_| statement(&mut random))
            .collect();
        let pending: Vec<_> = (0..random.below(4))
            .map(|_| statement(&mut random))
            .collect();
        let write = |tx: &mut Transaction<'_>, facts: &[(NamedNode, NamedNode, Term, usize)]| {
            for (s, p, o, at) in facts {
                match at {
                    0 | 1 => insert(tx, s, p, o.clone(), GraphName::DefaultGraph),
                    2 => insert(tx, s, p, o.clone(), graphs[0].clone().into()),
                    _ => {
                        let triple = EncodedTriple {
                            subject: tx.intern(s.as_ref().into()),
                            predicate: tx.intern(p.as_ref().into()),
                            object: tx.intern(o.as_ref()),
                        };
                        tx.insert_inferred(triple);
                    }
                }
            }
        };
        let engine = store(|tx| {
            for (s, o) in &edges {
                insert(tx, s, &same_as(), o.clone(), GraphName::DefaultGraph);
            }
            insert(
                tx,
                &iris[0],
                &predicates[0],
                iris[1].clone(),
                graphs[1].clone().into(),
            );
            write(tx, &facts);
        });
        let committed = engine.snapshot();
        let mut tx = engine.transaction();
        write(&mut tx, &pending);
        // A restriction hiding one stored inferred statement, where one is held.
        let hidden: Vec<EncodedQuad> = facts
            .iter()
            .filter(|fact| fact.3 == 3)
            .map(|(s, p, o, _)| {
                let [s, p, o] = [s.clone().into(), p.clone().into(), o.clone()];
                let [s, p, o] = [s, p, o].map(|t: Term| id(&committed, t));
                EncodedQuad::new(s, p, o, TermId::DEFAULT_GRAPH)
            })
            .filter(|quad| committed.version.inferred.contains(quad))
            .take(1)
            .collect();
        let snapshots = [
            ("committed", committed.clone()),
            ("pending", tx.pending_snapshot()),
            ("canonical", committed.with_canonical_equality()),
            (
                "restricted",
                committed.with_inferred_subset(InferredSubset::Without(hidden)),
            ),
        ];
        let terms: Vec<TermId> = objects
            .iter()
            .filter_map(|t| committed.lookup(t.as_ref()))
            .chain([id(&committed, same_as())])
            .collect();
        let named: Vec<TermId> = graphs
            .iter()
            .filter_map(|g| committed.lookup(g.as_ref().into()))
            .collect();
        for (what, snapshot) in &snapshots {
            for _ in 0..300 {
                let mut position = || match random.below(3) {
                    0 => None,
                    _ => Some(terms[random.below(terms.len())]),
                };
                let (subject, predicate, object) = (position(), position(), position());
                let graph = match random.below(4) {
                    0 => GraphSelector::Any,
                    1 => GraphSelector::AnyNamed,
                    2 => GraphSelector::Exact(TermId::DEFAULT_GRAPH),
                    _ => GraphSelector::Exact(named[random.below(named.len())]),
                };
                let model = [
                    ReadModel::Asserted,
                    ReadModel::Inferred,
                    ReadModel::Materialised,
                ][random.below(3)];
                let pattern = QuadPattern {
                    subject,
                    predicate,
                    object,
                    graph,
                };
                holds(snapshot, model, &pattern, &format!("seed {seed}, {what}"));
            }
        }
    }
}

/// Spec: a stop within the bound is told, never a value. Over a class of 64 identities whose
/// representative has 3 `POLL_UNITS` statements (its scan asks its stop again and again), a
/// visitor that stops at its `k`th ask, for every `k` below the asks the whole bound makes,
/// gets `Stopped`.
#[test]
fn a_stop_within_the_bound_is_stopped() {
    let n = 3 * nrese_exec::POLL_UNITS as usize;
    let [a, p] = ["a", "p"].map(node);
    let engine = store(|tx| {
        for i in 1..64 {
            insert(
                tx,
                &a,
                &same_as(),
                node(&format!("a{i}")),
                GraphName::DefaultGraph,
            );
        }
        for i in 0..n {
            insert(tx, &a, &p, node(&format!("o{i}")), GraphName::DefaultGraph);
        }
        insert(tx, &p, &p, p.clone(), node("g").into());
    });
    let snapshot = engine.snapshot();
    let counted = snapshot.counted();
    let pattern = QuadPattern {
        subject: None,
        predicate: Some(id(&snapshot, p.clone())),
        object: None,
        graph: GraphSelector::Any,
    };
    // The classes built first: every later bound asks as this one does.
    let _ = snapshot.upper_bound_in(ReadModel::Materialised, &pattern);
    let asks = std::cell::Cell::new(0u64);
    let whole = counted.upper_bound(ReadModel::Materialised, &pattern, u64::MAX, &|_| {
        asks.set(asks.get() + 1);
        true
    });
    assert!(whole.is_ok_and(|bound| bound >= 64 * n as u64));
    let made = asks.get();
    assert!(made >= 2, "the bound asks its stop more than once ({made})");
    for k in 0..made {
        let asked = std::cell::Cell::new(0u64);
        let stopped = counted.upper_bound(ReadModel::Materialised, &pattern, u64::MAX, &|_| {
            asked.set(asked.get() + 1);
            asked.get() <= k
        });
        assert_eq!(stopped, Err(crate::Stopped), "stopped at ask {k} of {made}");
    }
}
