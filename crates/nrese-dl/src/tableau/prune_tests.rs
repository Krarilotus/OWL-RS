//! Spec (JAIR 2009, Table 5, the ≈-rule's pruning): merging a node away removes its descendants and
//! no other node, and undoing the merge brings them back.

use nrese_owl::{Ontology, Options, Poll, normalise_with};

use super::Config;
use super::depset::DepSetId;
use super::engine::Engine;
use super::graph::{Annot, Graph, NONE, flag};
use super::program::Program;

thread_local! {
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Called for each node a prune reads: what a merge's work is bounded by here.
pub(super) fn count_read() {
    READS.set(READS.get() + 1);
}

/// Runs `test` on an engine without clauses.
fn with_engine(test: impl FnOnce(&mut Engine<'_>)) {
    let o = Ontology::default();
    let normalised = normalise_with(&o, Options::default());
    let program = Program::compile_within(&o, &normalised, &mut Poll::unstopped());
    let program = program.expect("never stops");
    test(&mut Engine::new(&program, &Config::default()));
}

fn pruned(g: &Graph) -> Vec<u32> {
    (0..g.nodes.len() as u32)
        .filter(|&n| g.nodes[n as usize].flags & flag::PRUNED != 0)
        .collect()
}

/// Spec: the ≈-rule's own work is the merged node's subtree, whatever else the graph holds.
#[test]
fn a_merge_reads_the_merged_node_s_subtree_only() {
    with_engine(|e| {
        let into = e.g.new_node(NONE, NONE);
        let from = e.g.new_node(NONE, NONE);
        let child = e.g.new_node(from, NONE);
        let other = e.g.new_node(into, NONE);
        let grandchild = e.g.new_node(child, NONE);
        let second = e.g.new_node(from, NONE);
        for _ in 0..10_000 {
            e.g.new_node(NONE, NONE);
        }
        READS.set(0);
        let merged = e.merge(from, into, DepSetId::EMPTY, Annot::NONE);
        assert!(merged.is_ok());
        assert_eq!(e.g.find(from), into);
        assert_eq!(pruned(&e.g), [child, grandchild, second]);
        assert!(e.g.live(other));
        let reads = READS.get();
        assert!(reads <= 3, "{reads} nodes read to prune 3");
    });
}

/// Spec: a node that a cut removed is nobody's child: not of its parent, and not of a node
/// made later under its number.
#[test]
fn a_cut_takes_the_newest_children_from_their_parents() {
    with_engine(|e| {
        let [a, b] = [(); 2].map(|()| e.g.new_node(NONE, NONE));
        let first = e.g.new_node(a, NONE);
        let mark = e.g.mark();
        let last = e.g.new_node(a, NONE);
        e.g.new_node(last, NONE);
        let only = e.g.new_node(b, NONE);
        e.g.cut(&mark);
        // The numbers of `last` and `only` come again, under other parents.
        let under_b = e.g.new_node(b, NONE);
        let under_first = e.g.new_node(first, NONE);
        let root = e.g.new_node(NONE, NONE);
        assert_eq!((under_b, root), (last, only));
        let mark = e.g.mark();
        e.prune(a);
        assert_eq!(pruned(&e.g), [first, under_first]);
        e.g.cut(&mark);
        assert_eq!(pruned(&e.g), []);
        e.prune(b);
        assert_eq!(pruned(&e.g), [under_b]);
    });
}

/// What `prune` has to do, found by looking at every later node: a live child of `node` or of a
/// pruned node is pruned, in the nodes' order.
fn prune_by_scan(g: &mut Graph, node: u32) {
    for n in node + 1..g.nodes.len() as u32 {
        let parent = g.nodes[n as usize].parent;
        let gone =
            parent == node || parent != NONE && g.nodes[parent as usize].flags & flag::PRUNED != 0;
        if gone && g.live(n) {
            let flags = g.nodes[n as usize].flags | flag::PRUNED;
            g.set_flags(n, flags);
        }
    }
}

/// Everything a prune changes: the flags, the trail that undoes them, and the nodes blocking
/// looks at again.
fn state(g: &Graph) -> (Vec<u32>, String, Vec<u32>) {
    let flags = g.nodes.iter().map(|n| n.flags).collect();
    (flags, format!("{:?}", g.trail), g.touched.clone())
}

/// Spec: after any history of new nodes, merges, cuts and retractions, a prune marks what the
/// definition's look at every later node marks, in the same order.
#[test]
fn a_prune_marks_what_a_look_at_every_node_marks() {
    let (mut marked, mut cuts, mut retracted) = (0, 0, 0);
    for seed in 0..300u64 {
        let mut state_of = seed;
        // SplitMix64.
        let mut below = |n: usize| {
            state_of = state_of.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state_of;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % n as u64) as usize
        };
        with_engine(|e| {
            let mut marks = Vec::new();
            for _ in 0..4 {
                e.g.new_node(NONE, NONE);
            }
            for _ in 0..120 {
                let live: Vec<u32> = (0..e.g.nodes.len() as u32)
                    .filter(|&n| e.g.live(n))
                    .collect();
                if live.is_empty() {
                    e.g.new_node(NONE, NONE);
                    continue;
                }
                let node = live[below(live.len())];
                match below(16) {
                    0 => {
                        e.g.new_node(NONE, NONE);
                    }
                    1..=9 => {
                        e.g.new_node(node, NONE);
                    }
                    10 | 11 => marks.push(e.g.mark()),
                    12 if !marks.is_empty() => {
                        let at = below(marks.len());
                        e.g.cut(&marks[at]);
                        marks.truncate(at + 1);
                        cuts += 1;
                    }
                    // As `Engine::retract` does: a node goes, and its subtree with it.
                    13 if node >= 4 => {
                        e.g.kill_node(node);
                        for n in node + 1..e.g.nodes.len() as u32 {
                            let parent = e.g.nodes[n as usize].parent;
                            if parent != NONE
                                && e.g.nodes[parent as usize].flags & flag::RETRACTED != 0
                            {
                                e.g.kill_node(n);
                            }
                        }
                        retracted += 1;
                    }
                    14 | 15 if live.len() > 4 => {
                        let mut scanned = e.g.clone();
                        prune_by_scan(&mut scanned, node);
                        let before = pruned(&e.g).len();
                        e.prune(node);
                        assert_eq!(state(&e.g), state(&scanned), "seed {seed}, node {node}");
                        marked += pruned(&e.g).len() - before;
                        // The rest of a merge, into a node that stays.
                        let left = live.iter().find(|&&n| n != node && e.g.live(n));
                        if let Some(&into) = left {
                            let flags = e.g.nodes[node as usize].flags | flag::MERGED;
                            e.g.set_flags(node, flags);
                            e.g.set_representative(node, into, DepSetId::EMPTY);
                        }
                    }
                    _ => {}
                }
            }
        });
    }
    assert!(
        marked > 1_000 && cuts > 1_000 && retracted > 1_000,
        "too little happened: {marked} pruned, {cuts} cuts, {retracted} retracted"
    );
}
