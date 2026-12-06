//! Probe cursors ([`nrese_engine::ProbeCursor`]) read what the snapshot's scans read, in
//! any order of patterns, over stacks of several runs with deletions, in both layouts;
//! their leapfrog step names the next value a brute force finds; and patterns probed in
//! ascending order search each run from the root once.

use nrese_engine::{
    EncodedQuad, EncodedTriple, Engine, EngineConfig, GraphSelector, QuadPattern, ReadModel, Seek,
    Snapshot, TermId,
};
use nrese_rdf::NamedNode;

const TERMS: u64 = 24;

const MODELS: [ReadModel; 3] = [
    ReadModel::Materialised,
    ReadModel::Asserted,
    ReadModel::Inferred,
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n
    }
}

/// An engine of several commits (one run each, no compaction): asserted quads (in a
/// named graph too with `named`), inferred triples, and deletions of both.
fn store(seed: u64, named: bool) -> (Engine, Vec<TermId>) {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .expect("engine");
    let ids: Vec<TermId> = {
        let tx = engine.transaction();
        (0..TERMS)
            .map(|n| {
                let iri = NamedNode::new_unchecked(format!("http://example.com/{n}"));
                tx.intern(iri.as_ref().into())
            })
            .collect()
    };
    let mut rng = Rng(seed);
    let mut asserted: Vec<EncodedQuad> = Vec::new();
    let mut inferred: Vec<EncodedTriple> = Vec::new();
    for _ in 0..6 {
        let mut tx = engine.transaction();
        for _ in 0..150 {
            let term = |rng: &mut Rng, n| ids[rng.below(n) as usize];
            let triple = EncodedTriple::new(
                term(&mut rng, TERMS),
                term(&mut rng, 4),
                term(&mut rng, TERMS),
            );
            match rng.below(10) {
                0..=4 => {
                    let quad = if named && rng.below(4) == 0 {
                        EncodedQuad::new(
                            triple.subject,
                            triple.predicate,
                            triple.object,
                            ids[TERMS as usize - 1],
                        )
                    } else {
                        triple.in_default_graph()
                    };
                    if tx.insert_encoded(quad) {
                        asserted.push(quad);
                    }
                }
                5..=7 => {
                    if tx.insert_inferred(triple) {
                        inferred.push(triple);
                    }
                }
                8 if !asserted.is_empty() => {
                    let quad = asserted.swap_remove(rng.below(asserted.len() as u64) as usize);
                    tx.remove_encoded(quad);
                }
                _ if !inferred.is_empty() => {
                    let triple = inferred.swap_remove(rng.below(inferred.len() as u64) as usize);
                    tx.remove_inferred(triple);
                }
                _ => {}
            }
        }
        tx.commit().expect("commit");
    }
    (engine, ids)
}

/// A random pattern of a shape: `bound[c]` says whether component c is bound.
fn pattern(rng: &mut Rng, ids: &[TermId], bound: [bool; 3], graph: GraphSelector) -> QuadPattern {
    let mut value =
        |c: usize| bound[c].then(|| ids[rng.below(if c == 1 { 4 } else { TERMS }) as usize]);
    QuadPattern {
        subject: value(0),
        predicate: value(1),
        object: value(2),
        graph,
    }
}

fn graphs(ids: &[TermId]) -> [GraphSelector; 3] {
    [
        GraphSelector::Any,
        GraphSelector::Exact(TermId::DEFAULT_GRAPH),
        GraphSelector::Exact(ids[TERMS as usize - 1]),
    ]
}

fn component(quad: &EncodedQuad, c: usize) -> TermId {
    [quad.subject, quad.predicate, quad.object][c]
}

fn set(pattern: &mut QuadPattern, c: usize, value: Option<TermId>) {
    match c {
        0 => pattern.subject = value,
        1 => pattern.predicate = value,
        _ => pattern.object = value,
    }
}

/// The leapfrog step by brute force: found, the next value, or none.
fn brute_seek(snapshot: &Snapshot, model: ReadModel, pattern: &QuadPattern, c: usize) -> Seek {
    if snapshot.exists_in(model, pattern) {
        return Seek::Found;
    }
    let asked = component_of(pattern, c).expect("bound");
    let mut open = *pattern;
    set(&mut open, c, None);
    snapshot
        .quads_for_pattern_in(model, &open)
        .map(|quad| component(&quad, c).raw())
        .filter(|&v| v > asked.raw())
        .min()
        .map_or(Seek::Exhausted, Seek::Next)
}

fn component_of(pattern: &QuadPattern, c: usize) -> Option<TermId> {
    [pattern.subject, pattern.predicate, pattern.object][c]
}

#[test]
fn probe_cursors_read_what_scans_read() {
    for (seed, named) in [(1, false), (2, true), (3, true)] {
        let (engine, ids) = store(seed, named);
        let snapshot = engine.snapshot();
        let mut rng = Rng(seed * 7);
        for model in MODELS {
            for graph in graphs(&ids) {
                for shape in 0..8u8 {
                    let bound = [shape & 1 != 0, shape & 2 != 0, shape & 4 != 0];
                    let mut cursor = snapshot.probe_cursor(model);
                    let mut patterns: Vec<QuadPattern> = (0..40)
                        .map(|_| pattern(&mut rng, &ids, bound, graph))
                        .collect();
                    // Half the sequences ascending (the fast case), half in any order.
                    if rng.below(2) == 0 {
                        patterns.sort_by_key(|p| {
                            [p.subject, p.predicate, p.object].map(|t| t.map(TermId::raw))
                        });
                    }
                    for p in &patterns {
                        let expected: Vec<EncodedQuad> =
                            snapshot.quads_for_pattern_in(model, p).collect();
                        let mut got = Vec::new();
                        cursor.for_each(p, |quad| got.push(quad));
                        assert_eq!(got, expected, "{model:?} {p:?}");
                        assert_eq!(cursor.exists(p), !expected.is_empty(), "{model:?} {p:?}");
                        assert_eq!(
                            cursor.count(p),
                            snapshot.estimate_in(model, p),
                            "{model:?} {p:?}"
                        );
                        // With one position free, its values in order.
                        if let (GraphSelector::Exact(_), [free]) = (
                            p.graph,
                            &(0..3).filter(|&c| !bound[c]).collect::<Vec<_>>()[..],
                        ) {
                            let mut values = Vec::new();
                            assert!(cursor.values(p, *free, &mut values), "{p:?}");
                            let mut want: Vec<u64> =
                                expected.iter().map(|q| component(q, *free).raw()).collect();
                            want.sort_unstable();
                            assert_eq!(values, want, "{model:?} {p:?}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn leapfrog_seeks_name_the_next_value() {
    let mut skips = 0;
    for (seed, named) in [(4, false), (5, true)] {
        let (engine, ids) = store(seed, named);
        let snapshot = engine.snapshot();
        let mut rng = Rng(seed * 11);
        for model in MODELS {
            for graph in graphs(&ids) {
                for shape in 1..8u8 {
                    let bound = [shape & 1 != 0, shape & 2 != 0, shape & 4 != 0];
                    for c in (0..3).filter(|&c| bound[c]) {
                        let mut cursor = snapshot.probe_cursor(model);
                        let base = pattern(&mut rng, &ids, bound, graph);
                        // The values of `c` in ascending order, the rest fixed: a
                        // worst-case-optimal join's candidates.
                        for &value in &ids {
                            let mut p = base;
                            set(&mut p, c, Some(value));
                            let expected = brute_seek(&snapshot, model, &p, c);
                            match cursor.seek(&p, c) {
                                Seek::Missing => assert!(
                                    !matches!(expected, Seek::Found),
                                    "{model:?} {p:?} at {c}"
                                ),
                                got => {
                                    skips += u32::from(matches!(got, Seek::Next(_)));
                                    assert_eq!(got, expected, "{model:?} {p:?} at {c}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(skips > 100, "{skips} skips");
}

/// A store of hand-placed statements for graph seeks: `(a, p, b)` in the default graph
/// and `(c, p, d)` in each of the graphs `named` picks from five graphs, which come back
/// sorted by id. With no named graph the store keeps the default-graph layout.
fn graph_store(named: &[usize]) -> (Engine, [TermId; 5], [TermId; 5]) {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .expect("engine");
    let mut tx = engine.transaction();
    let mut intern = |name: &str| {
        let iri = NamedNode::new_unchecked(format!("http://example.com/{name}"));
        tx.intern(iri.as_ref().into())
    };
    let terms = ["a", "p", "b", "c", "d"].map(&mut intern);
    let mut graphs = ["g0", "g1", "g2", "g3", "g4"].map(&mut intern);
    graphs.sort_by_key(|g| g.raw());
    let [a, p, b, c, d] = terms;
    assert!(tx.insert_encoded(EncodedTriple::new(a, p, b).in_default_graph()));
    for &k in named {
        assert!(tx.insert_encoded(EncodedQuad::new(c, p, d, graphs[k])));
    }
    tx.commit().expect("commit");
    (engine, terms, graphs)
}

/// Leapfrog steps on the graph of `pattern` ([`nrese_engine::ProbeCursor::seek_graph`]),
/// through one cursor, at the default graph and then at each of `graphs` in ascending order.
fn graph_trace(
    snapshot: &Snapshot,
    model: ReadModel,
    pattern: QuadPattern,
    graphs: &[TermId],
) -> Vec<Seek> {
    let mut cursor = snapshot.probe_cursor(model);
    std::iter::once(TermId::DEFAULT_GRAPH)
        .chain(graphs.iter().copied())
        .map(|g| {
            let probe = QuadPattern {
                graph: GraphSelector::Exact(g),
                ..pattern
            };
            cursor.seek_graph(&probe)
        })
        .collect()
}

/// Spec: [`Seek`]: `Found` where the pattern matches, else `Next` with the smallest larger
/// value the graph takes among the matches of the pattern without it, else `Exhausted`. A
/// leapfrog step on the graph of a pattern that binds the graph alone, stepped from the
/// default graph through five graphs sorted by id, of which graphs 1 and 3 hold a statement
/// besides the default graph's.
#[test]
fn a_graph_seek_names_the_next_graph_that_holds_a_match() {
    use Seek::{Exhausted, Found, Next};
    let (engine, _, g) = graph_store(&[]);
    let snapshot = engine.snapshot();
    for model in [ReadModel::Asserted, ReadModel::Materialised] {
        let got = graph_trace(&snapshot, model, QuadPattern::all(), &g);
        let want = [Found, Exhausted, Exhausted, Exhausted, Exhausted, Exhausted];
        assert_eq!(got, want, "default graph only, {model:?}");
    }
    let (engine, _, g) = graph_store(&[1, 3]);
    let snapshot = engine.snapshot();
    for model in [ReadModel::Asserted, ReadModel::Materialised] {
        let got = graph_trace(&snapshot, model, QuadPattern::all(), &g);
        let (g1, g3) = (g[1].raw(), g[3].raw());
        let want = [Found, Next(g1), Found, Next(g3), Found, Exhausted];
        assert_eq!(got, want, "graphs 1 and 3, {model:?}");
    }
}

/// Spec: [`Seek`] as above, for a leapfrog step on the graph of a fully bound pattern:
/// graph is the last of its bound positions in an order both layouts keep (subject,
/// predicate, object, graph), so the step names the next graph holding the statement.
/// The statement `(c, p, d)` is in graphs 1 and 3 only, `(a, p, b)` in the default graph
/// only.
#[test]
fn a_fully_bound_graph_seek_names_the_next_graph_that_holds_the_statement() {
    use Seek::{Exhausted, Found, Next};
    let bound = |s, p, o| QuadPattern {
        subject: Some(s),
        predicate: Some(p),
        object: Some(o),
        ..QuadPattern::all()
    };
    let (engine, [a, p, b, ..], g) = graph_store(&[]);
    let snapshot = engine.snapshot();
    for model in [ReadModel::Asserted, ReadModel::Materialised] {
        let got = graph_trace(&snapshot, model, bound(a, p, b), &g);
        let want = [Found, Exhausted, Exhausted, Exhausted, Exhausted, Exhausted];
        assert_eq!(got, want, "default graph only, {model:?}");
    }
    let (engine, [a, p, b, c, d], g) = graph_store(&[1, 3]);
    let snapshot = engine.snapshot();
    for model in [ReadModel::Asserted, ReadModel::Materialised] {
        let (g1, g3) = (g[1].raw(), g[3].raw());
        let got = graph_trace(&snapshot, model, bound(c, p, d), &g);
        let want = [Next(g1), Next(g1), Found, Next(g3), Found, Exhausted];
        assert_eq!(got, want, "(c, p, d) in graphs 1 and 3, {model:?}");
        let got = graph_trace(&snapshot, model, bound(a, p, b), &g);
        let want = [Found, Exhausted, Exhausted, Exhausted, Exhausted, Exhausted];
        assert_eq!(got, want, "(a, p, b) in the default graph, {model:?}");
    }
}

/// Spec: [`Seek`] for a fully bound graph step over both stacks: the statement `(s, p, o)`
/// is inferred in the default graph and asserted in `g`. In the materialised model the
/// step at the default graph finds the inferred statement, though the asserted stack alone
/// would name `g`; in the asserted model it names `g`. At `g` both find it.
#[test]
fn a_fully_bound_graph_seek_reads_every_stack_of_its_model() {
    use Seek::{Found, Next};
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .expect("engine");
    let mut tx = engine.transaction();
    let [s, p, o, g] = ["s", "p", "o", "g"].map(|name| {
        let iri = NamedNode::new_unchecked(format!("http://example.com/{name}"));
        tx.intern(iri.as_ref().into())
    });
    assert!(tx.insert_inferred(EncodedTriple::new(s, p, o)));
    assert!(tx.insert_encoded(EncodedQuad::new(s, p, o, g)));
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    let at = |graph| QuadPattern {
        subject: Some(s),
        predicate: Some(p),
        object: Some(o),
        graph: GraphSelector::Exact(graph),
    };
    let d = TermId::DEFAULT_GRAPH;
    for (model, want) in [
        (ReadModel::Materialised, [Found, Found]),
        (ReadModel::Asserted, [Next(g.raw()), Found]),
    ] {
        let mut cursor = snapshot.probe_cursor(model);
        let got = [d, g].map(|graph| cursor.seek_graph(&at(graph)));
        assert_eq!(got, want, "{model:?}");
    }
}

/// Spec: [`nrese_engine::ProbeCursor::seek`]'s component is subject 0, predicate 1 or
/// object 2; a step on the graph (3) is [`nrese_engine::ProbeCursor::seek_graph`]'s, and
/// `seek` refuses it in debug builds.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "the graph's step is seek_graph")]
fn a_seek_on_the_graph_is_refused_in_debug_builds() {
    let (engine, _, _) = graph_store(&[]);
    let snapshot = engine.snapshot();
    let mut cursor = snapshot.probe_cursor(ReadModel::Asserted);
    let probe = QuadPattern {
        graph: GraphSelector::Exact(TermId::DEFAULT_GRAPH),
        ..QuadPattern::all()
    };
    let _ = cursor.seek(&probe, 3);
}

/// Spec: a read of the named graphs only expands no equality class and charges nothing, so
/// [`nrese_engine::ProbeCursor::for_each_until`] visits every match of it, as
/// [`Snapshot::quads_for_pattern_in`] yields them, even with a stop that holds from the first
/// quad on: only a read that expands equality classes ends at the stop.
#[test]
fn a_named_graphs_read_visits_every_match_whatever_the_stop() {
    let (engine, _) = store(2, true);
    let snapshot = engine.snapshot();
    for model in MODELS {
        let p = QuadPattern {
            graph: GraphSelector::AnyNamed,
            ..QuadPattern::all()
        };
        let expected: Vec<EncodedQuad> = snapshot.quads_for_pattern_in(model, &p).collect();
        if model != ReadModel::Inferred {
            assert!(
                expected.len() >= 2,
                "{model:?}: {} named quads",
                expected.len()
            );
        }
        let mut got = Vec::new();
        snapshot
            .probe_cursor(model)
            .for_each_until(&p, |quad| got.push(quad), || true);
        assert_eq!(got, expected, "{model:?}");
    }
}

/// Probes in ascending order search each run from the root once, then gallop.
#[test]
fn ascending_probes_search_each_run_from_the_root_once() {
    let (engine, ids) = store(9, false);
    let snapshot = engine.snapshot();
    let mut cursor = snapshot.probe_cursor(ReadModel::Materialised);
    let p = ids[1];
    for &s in &ids {
        let pattern = QuadPattern {
            subject: Some(s),
            predicate: Some(p),
            object: None,
            graph: GraphSelector::Any,
        };
        cursor.for_each(&pattern, |_| {});
    }
    let stats = cursor.stats();
    // Six commits of both stacks: at most one run per commit per stack.
    assert!(stats.root_searches <= 12, "{stats:?}");
    assert!(stats.seeks >= TERMS, "{stats:?}");
}

/// Spec: probes of different shapes on one cursor, over a default-graph store of one run
/// holding `(a, p, b)`: the statement exists in the default graph and not in a named graph,
/// and a fully bound graph seek at the default graph finds it. A probe that can match
/// nothing in the store reads no run, and a probe in another order that the store keeps in
/// the same physical order seeks on from where the last one landed: after each call the
/// cursor has made `(seeks, root searches)` of `(1, 1)`, `(1, 1)`, `(2, 1)`.
#[test]
fn probes_of_mixed_shapes_read_a_run_only_where_they_can_match_and_keep_its_finger() {
    let (engine, [a, p, b, ..], g) = graph_store(&[]);
    let snapshot = engine.snapshot();
    let mut cursor = snapshot.probe_cursor(ReadModel::Asserted);
    let statement = |graph| QuadPattern {
        subject: Some(a),
        predicate: Some(p),
        object: Some(b),
        graph: GraphSelector::Exact(graph),
    };
    let counts = |cursor: &nrese_engine::ProbeCursor<'_>| {
        let stats = cursor.stats();
        (stats.seeks, stats.root_searches)
    };
    assert!(cursor.exists(&statement(TermId::DEFAULT_GRAPH)));
    assert_eq!(
        counts(&cursor),
        (1, 1),
        "after the default graph's statement"
    );
    assert!(!cursor.exists(&statement(g[0])));
    assert_eq!(counts(&cursor), (1, 1), "after the named graph's statement");
    assert_eq!(
        cursor.seek_graph(&statement(TermId::DEFAULT_GRAPH)),
        Seek::Found
    );
    assert_eq!(counts(&cursor), (2, 1), "after the graph seek");
}
