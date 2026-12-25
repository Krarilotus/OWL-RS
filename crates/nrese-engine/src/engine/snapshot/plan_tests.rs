//! `AccessPlan`'s precondition: a graph-first plan whose graph range ascends over several
//! graphs has whole-graph ends. Every producer of plans keeps it, for every pattern, order
//! and range, in both layouts.

use nrese_rdf::NamedNode;

use crate::engine::Stack;
use crate::index::CompactionPolicy;
use crate::quad::{AccessPlan, GraphSelector, Permutation, QuadPattern};
use crate::{EncodedQuad, EncodedTriple, Engine, EngineConfig, ReadModel, Snapshot, TermId};

/// The precondition, by its statement: a plan whose order starts with the graph and whose
/// low graph is below its high graph starts at a graph's first key and ends at one's last.
fn whole_graph_ends(plan: &AccessPlan) -> bool {
    plan.permutation.order()[0] != 3
        || plan.low[0] >= plan.high[0]
        || (plan.low[1..] == [0; 3] && plan.high[1..] == [u64::MAX; 3])
}

/// A store of two commits, each its own asserted run: `(a, p, b)` in the default graph and,
/// where `named`, `(c, p, d)` in the graph `g`; then `(c, p, b)` in the default graph. The
/// terms `[a, p, b, c, d, g]`.
fn store(named: bool) -> (Engine, [TermId; 6]) {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        // No window ever merges, so each commit keeps its own run.
        compaction: CompactionPolicy {
            fanout: 0,
            inline_entry_limit: 0,
        },
        ..EngineConfig::default()
    })
    .expect("engine");
    let mut tx = engine.transaction();
    let terms = ["a", "p", "b", "c", "d", "g"].map(|name| {
        let iri = NamedNode::new_unchecked(format!("http://example.com/{name}"));
        tx.intern(iri.as_ref().into())
    });
    let [a, p, b, c, d, g] = terms;
    assert!(tx.insert_encoded(EncodedTriple::new(a, p, b).in_default_graph()));
    if named {
        assert!(tx.insert_encoded(EncodedQuad::new(c, p, d, g)));
    }
    tx.commit().expect("commit");
    let mut tx = engine.transaction();
    assert!(tx.insert_encoded(EncodedTriple::new(c, p, b).in_default_graph()));
    tx.commit().expect("commit");
    (engine, terms)
}

/// Every pattern over `terms`: each graph selection (the default graph, `g`, any, the named
/// ones) with each choice of bound subject `a`, predicate `p` and object `b`.
fn patterns([a, p, b, _, _, g]: [TermId; 6]) -> Vec<QuadPattern> {
    let graphs = [
        GraphSelector::Exact(TermId::DEFAULT_GRAPH),
        GraphSelector::Exact(g),
        GraphSelector::Any,
        GraphSelector::AnyNamed,
    ];
    let mut out = Vec::new();
    for graph in graphs {
        for shape in 0..8u8 {
            out.push(QuadPattern {
                subject: (shape & 1 != 0).then_some(a),
                predicate: (shape & 2 != 0).then_some(p),
                object: (shape & 4 != 0).then_some(b),
                graph,
            });
        }
    }
    out
}

/// Spec: every plan a producer builds keeps the precondition. Checked on the plans
/// themselves where a producer returns one: the constructors (`AccessPlan::for_pattern`,
/// `AccessPlan::in_permutation`) and the range writer (`Snapshot::range_plan`). The plans
/// the other producers build reach `Layout::adapt`, which checks the precondition in debug
/// builds, and their answers are checked so that a refusal can't pass for a read: the
/// group-range builder (`Snapshot::group_counts_in_range` over the graphs from the default
/// graph to `g`), the heavy-group recount (`Snapshot::heavy_groups_in`, which recounts each
/// graph exactly over two runs), the named-graph listing's plan (`Snapshot::named_graphs_in`)
/// and the graph seek (`ProbeCursor::seek_graph`). Left out: the triple-term plan
/// (`Snapshot::triple_terms_name_aliases`), which reads object-first, never graph-first, so
/// it can't break a rule about graph-first plans.
#[test]
fn every_plan_producer_keeps_whole_graph_ends_over_several_graphs() {
    let budget = nrese_exec::Budget::unlimited();
    for named in [false, true] {
        let (engine, terms) = store(named);
        let snapshot: Snapshot = engine.snapshot();
        let [a, _, b, _, _, g] = terms;
        let d = TermId::DEFAULT_GRAPH;
        let asserted = ReadModel::Asserted;
        assert_eq!(
            snapshot.data(asserted).stack(Stack::Asserted).runs().len(),
            2,
            "two visible runs"
        );
        // The graphs' groups: the default graph's two statements, and `g`'s one.
        let mut graphs = vec![(d, 2)];
        if named {
            graphs.push((g, 1));
        }
        let all = QuadPattern::all();
        let groups = snapshot
            .group_counts_in_range(asserted, &all, Permutation::Gspo, d, g, &budget)
            .expect("an unlimited budget")
            .map(|groups| groups.to_vec());
        assert_eq!(
            groups,
            Some(graphs.clone()),
            "group_counts_in_range, named {named}"
        );
        let heavy = snapshot
            .heavy_groups_in(asserted, &all, Permutation::Gspo, 0)
            .map(|groups| groups.to_vec());
        assert_eq!(heavy, Some(graphs), "heavy_groups_in, named {named}");
        let ranges = [
            (d, g),
            (d, d),
            (g, g),
            (a, b),
            (b, a),
            (g, TermId::from_raw(u64::MAX)),
        ];
        for model in [ReadModel::Asserted, ReadModel::Materialised] {
            let listed: Vec<TermId> = snapshot.named_graphs_in(model).collect();
            assert_eq!(listed, named.then_some(g).into_iter().collect::<Vec<_>>());
            let mut cursor = snapshot.probe_cursor(model);
            for pattern in patterns(terms) {
                let plan = AccessPlan::for_pattern(&pattern);
                assert!(whole_graph_ends(&plan), "for_pattern {pattern:?}: {plan:?}");
                if let GraphSelector::Exact(_) = pattern.graph {
                    let _ = cursor.seek_graph(&pattern);
                }
                for permutation in Permutation::ALL {
                    if let Some(plan) = AccessPlan::in_permutation(&pattern, permutation) {
                        let what = format!("in_permutation {pattern:?} {permutation:?}");
                        assert!(whole_graph_ends(&plan), "{what}: {plan:?}");
                    }
                    for (low, high) in ranges {
                        let what = format!("{pattern:?} {permutation:?} {low:?}..{high:?}");
                        let range = snapshot.range_plan(model, &pattern, permutation, low, high);
                        if let Some(plan) = range {
                            assert!(whole_graph_ends(&plan), "range_plan {what}: {plan:?}");
                        }
                        let groups = snapshot.group_counts_in_range(
                            model,
                            &pattern,
                            permutation,
                            low,
                            high,
                            &budget,
                        );
                        assert!(groups.is_ok(), "group_counts_in_range {what}");
                    }
                }
            }
        }
    }
}
