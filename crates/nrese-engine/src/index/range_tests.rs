//! A plan is an inclusive key range in its permutation (`AccessPlan`). A graph-first plan
//! over several graphs has whole-graph ends (its precondition): within that, an index of
//! either layout answers a graph-first plan with exactly the quads whose keys lie in its
//! range.

use super::{IndexVersion, Layout};
use crate::quad::{AccessPlan, EncodedQuad, Key, Permutation};
use crate::term::{TermId, TermKind};

fn term(n: u64) -> TermId {
    TermId::new(TermKind::Iri, n)
}

const GRAPH_FIRST: [Permutation; 4] = [
    Permutation::Gspo,
    Permutation::Gpos,
    Permutation::Gosp,
    Permutation::Gpso,
];

/// The quads of `quads` whose key in `plan`'s permutation lies in its range, in its order:
/// the range read by its definition.
fn in_range(quads: &[EncodedQuad], plan: &AccessPlan) -> Vec<EncodedQuad> {
    let mut keys: Vec<Key> = quads
        .iter()
        .map(|quad| plan.permutation.to_key(quad))
        .filter(|key| plan.low <= *key && *key <= plan.high)
        .collect();
    keys.sort_unstable();
    keys.iter()
        .map(|key| plan.permutation.key_to_quad(key))
        .collect()
}

/// Spec: `AccessPlan` is "an inclusive key range in one permutation", with whole-graph ends
/// where a graph-first plan spans several graphs. Over the default quads `q(2,4,8,D)`,
/// `q(6,4,8,D)` and `q(2,5,9,D)`, every graph-first order reads what its range holds, in
/// its order, with the count and the existence test agreeing, in the default-graph layout
/// and in the layout of every order alike: ends anywhere inside the default graph, and
/// whole graphs from the default graph, from a named one, or over all. A range from a
/// named graph back to the default graph, `(G,0,0,0)` to `(D,MAX,MAX,MAX)`, has its ends in
/// reverse order and holds nothing.
#[test]
fn a_graph_first_range_over_default_quads_holds_only_the_keys_between_its_ends() {
    let d = TermId::DEFAULT_GRAPH;
    let (named, max) = (term(7), u64::MAX);
    let quads = vec![
        EncodedQuad::new(term(2), term(4), term(8), d),
        EncodedQuad::new(term(6), term(4), term(8), d),
        EncodedQuad::new(term(2), term(5), term(9), d),
    ];
    let (d, g, t) = (d.raw(), named.raw(), |n| term(n).raw());
    let reversed = ([g, 0, 0, 0], [d, max, max, max]);
    let ends = [
        ([d, 0, 0, 0], [d, t(4), t(8), t(2)]),
        ([d, t(4), 0, 0], [d, t(5), 0, 0]),
        ([d, t(2), t(5), 0], [d, max, max, max]),
        ([0, 0, 0, 0], [d, t(2), t(4), t(8)]),
        ([d, t(5), 0, 0], [d, t(3), 0, 0]),
        ([d, 0, 0, 0], [d, max, max, max]),
        ([d, 0, 0, 0], [g, max, max, max]),
        ([0, 0, 0, 0], [max; 4]),
        ([g, 0, 0, 0], [max; 4]),
        reversed,
    ];
    for layout in [Layout::DefaultGraph, Layout::Quads] {
        let version = IndexVersion::from_quads(layout, quads.clone());
        for permutation in GRAPH_FIRST {
            for &(low, high) in &ends {
                let plan = AccessPlan {
                    permutation,
                    low,
                    high,
                    exclude_default_graph: false,
                };
                let want = in_range(&quads, &plan);
                if (low, high) == reversed {
                    assert!(want.is_empty(), "the reversed range's oracle");
                }
                let got: Vec<EncodedQuad> = version.scan_plan(&plan).collect();
                assert_eq!(got, want, "{layout:?} {plan:?}");
                let count = version.count_plan(&plan);
                assert_eq!(count, want.len() as u64, "{layout:?} {plan:?}");
                assert_eq!(
                    version.any_plan(&plan),
                    !want.is_empty(),
                    "{layout:?} {plan:?}"
                );
            }
        }
    }
}

/// Spec: the precondition is checked where a layout reads a plan (debug builds): a GSPO
/// plan from `(D,3,0,0)` to `(G,0,0,0)` spans two graphs with ends inside them, and its
/// read stops there.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "whole-graph ends")]
fn a_graph_first_plan_over_several_graphs_with_an_end_inside_a_graph_is_refused() {
    let d = TermId::DEFAULT_GRAPH;
    let quads = vec![EncodedQuad::new(term(6), term(4), term(8), d)];
    let version = IndexVersion::from_quads(Layout::DefaultGraph, quads);
    let plan = AccessPlan {
        permutation: Permutation::Gspo,
        low: [d.raw(), term(3).raw(), 0, 0],
        high: [term(7).raw(), 0, 0, 0],
        exclude_default_graph: false,
    };
    let _ = version.count_plan(&plan);
}
