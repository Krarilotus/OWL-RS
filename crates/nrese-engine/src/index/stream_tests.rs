//! A compaction's merge ([`merge_runs`]): the run it builds, against an independent oracle,
//! and the memory it holds beside that run while it builds it.
//!
//! Both tests set the process's index encoding, so each runs alone in a process of its own
//! ([`nrese_exec::measure::alone`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use super::Layout;
use super::compaction::merge_runs;
use super::keys::{IndexEncoding, PackedKeys, set_index_encoding};
use super::run::{PermutationRun, Run};
use crate::quad::{EncodedQuad, Key, Permutation};
use crate::term::{TermId, TermKind};

fn iri(value: u64) -> TermId {
    TermId::new(TermKind::Iri, value)
}

/// Statement `s` of a family sharing its predicate: its object one of six identifiers far
/// apart (so the compact encoding stores objects as palettes), in graph `graph` (0 the
/// default graph).
fn statement(s: u64, graph: u64) -> EncodedQuad {
    let object = iri(10 + (s % 6) * 40_000_000_000);
    let graph = match graph {
        0 => TermId::DEFAULT_GRAPH,
        g => iri(g),
    };
    EncodedQuad::new(iri(1_000 + s), iri(1), object, graph)
}

/// The graph of every statement of a window in `layout`.
fn graph_of(layout: Layout) -> u64 {
    match layout {
        Layout::Quads => 7,
        Layout::DefaultGraph => 0,
    }
}

fn statements(layout: Layout, range: impl Iterator<Item = u64>) -> Vec<EncodedQuad> {
    range.map(|s| statement(s, graph_of(layout))).collect()
}

fn base(layout: Layout, range: impl Iterator<Item = u64>) -> Arc<Run> {
    Arc::new(Run::from_quads(layout, statements(layout, range)))
}

fn delta(
    layout: Layout,
    inserts: impl Iterator<Item = u64>,
    deletes: impl Iterator<Item = u64>,
) -> Arc<Run> {
    Arc::new(Run::from_delta(
        layout,
        &statements(layout, inserts),
        &statements(layout, deletes),
    ))
}

/// The visible entries of a window in order `p`, from first principles: every entry of
/// every run, its signs summed per key (+1 an insert, -1 a tombstone), the keys whose sum
/// is not 0, a negative sum a tombstone.
fn oracle(runs: &[Arc<Run>], p: Permutation) -> Vec<(Key, bool)> {
    let mut signs: BTreeMap<Key, i64> = BTreeMap::new();
    for run in runs {
        let perm = run.permutation(p);
        for (i, key) in perm.keys.iter().enumerate() {
            *signs.entry(key).or_default() += if perm.is_tombstone(i) { -1 } else { 1 };
        }
    }
    signs
        .into_iter()
        .filter(|&(_, sign)| sign != 0)
        .map(|(key, sign)| (key, sign < 0))
        .collect()
}

/// The bytes a checkpoint stores for `keys`.
fn bytes_of(keys: &PackedKeys) -> Vec<u8> {
    let mut bytes = Vec::new();
    keys.write(Some(0), &mut |piece| {
        bytes.extend_from_slice(piece);
        Ok(())
    })
    .unwrap();
    bytes
}

/// The tombstone marks of `entries`: none where no entry is a tombstone, else one bit a
/// position, in words.
fn marks(entries: &[(Key, bool)]) -> Box<[u64]> {
    if !entries.iter().any(|&(_, tombstone)| tombstone) {
        return Box::default();
    }
    let mut words = vec![0u64; entries.len().div_ceil(64)];
    for (i, &(_, tombstone)) in entries.iter().enumerate() {
        if tombstone {
            words[i / 64] |= 1 << (i % 64);
        }
    }
    words.into_boxed_slice()
}

/// Merges `runs` in `encoding` and checks every order of the result against the oracle:
/// the keys byte for byte as an independent packing of the oracle's keys in that encoding,
/// the tombstone marks apart. Returns the merged run.
fn assert_merges_as_the_oracle(runs: &[Arc<Run>], encoding: IndexEncoding, context: &str) -> Run {
    set_index_encoding(encoding);
    let merged = merge_runs(runs);
    let layout = runs[0].layout();
    assert_eq!(merged.layout(), layout, "{context}");
    for &p in layout.permutations() {
        let entries = oracle(runs, p);
        let keys: Vec<Key> = entries.iter().map(|&(key, _)| key).collect();
        let built = merged.permutation(p);
        assert_eq!(
            bytes_of(&built.keys),
            bytes_of(&PackedKeys::from_sorted_as(&keys, encoding)),
            "{context}, {p:?}, {encoding:?}: the keys"
        );
        assert_eq!(
            built.tombstones,
            marks(&entries),
            "{context}, {p:?}, {encoding:?}: the tombstone marks"
        );
    }
    merged
}

/// `run`, its keys used in place from a mapped file of their bytes in `dir`.
fn mapped(run: &Run, dir: &Path, name: &str) -> Arc<Run> {
    let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
    for &p in run.layout().permutations() {
        let source = run.permutation(p);
        let path = dir.join(format!("{name}-{p:?}"));
        std::fs::write(&path, bytes_of(&source.keys)).unwrap();
        let map = crate::mapped::map(&path).unwrap();
        let (keys, _) = PackedKeys::read(&map, Some(0), Some(&map), false).unwrap();
        assert_eq!(keys.memory_bytes(), 0, "{name}, {p:?}: not in place");
        perms[p as usize] = PermutationRun {
            keys,
            tombstones: source.tombstones.clone(),
        };
    }
    Arc::new(Run::from_permutations(run.layout(), perms))
}

/// Windows whose results fall on and beside the edges of a block (128 keys) and of a chunk
/// of the build (65,536 keys, 512 blocks), with and without surviving tombstones.
fn windows(layout: Layout) -> Vec<(String, Vec<Arc<Run>>)> {
    let mut windows = Vec::new();
    for n in [63, 64, 65, 127, 128, 129, 65_535, 65_536, 65_537] {
        // n survivors, all inserts: a base and one new statement.
        windows.push((
            format!("{n} inserts"),
            vec![base(layout, 0..n - 1), delta(layout, n..n + 1, 0..0)],
        ));
    }
    // Statements deleted on both sides of a block's edge and of a chunk's, and two added:
    // the survivors after them shift across those edges.
    let deleted = [126, 127, 128, 129, 65_534, 65_535, 65_536, 65_537];
    windows.push((
        "cancelled across block and chunk edges".into(),
        vec![
            base(layout, 0..70_000),
            delta(layout, 80_000..80_002, deleted.into_iter()),
        ],
    ));
    // Two newer runs over an older one: their tombstones survive. 65,536 inserts, then
    // the first tombstone, at position 65,536 in the orders that lead with the subject,
    // then one more insert.
    windows.push((
        "the first tombstone at 65,536".into(),
        vec![
            delta(layout, 0..65_536, 1_000_000..1_000_001),
            delta(layout, 2_000_000..2_000_001, 0..0),
        ],
    ));
    // A tombstone first, then more than a chunk of inserts (in the orders that lead with
    // the subject): the last chunk has no tombstone.
    windows.push((
        "a last chunk of inserts only".into(),
        vec![
            delta(layout, 1..70_001, 0..1),
            delta(layout, 100_000..100_001, 0..0),
        ],
    ));
    windows.push((
        "everything cancelled".into(),
        vec![delta(layout, 0..300, 0..0), delta(layout, 0..0, 0..300)],
    ));
    windows.push((
        "only tombstones".into(),
        vec![delta(layout, 0..0, 0..300), delta(layout, 0..0, 300..600)],
    ));
    windows
}

/// Every window, in both layouts and both encodings, merges into the oracle's entries, its
/// keys byte for byte as an independent packing of them and its tombstone marks apart; and
/// a small window's visible entries are the ones worked out by hand.
#[test]
fn a_merge_builds_the_run_of_its_windows_visible_entries() {
    if !nrese_exec::measure::alone() {
        return;
    }
    for encoding in [IndexEncoding::Fast, IndexEncoding::Compact] {
        for layout in [Layout::Quads, Layout::DefaultGraph] {
            for (name, runs) in windows(layout) {
                assert_merges_as_the_oracle(&runs, encoding, &format!("{layout:?}, {name}"));
            }
        }
        // An owned run and a mapped one: a statement of each cancels against the other's,
        // and one of the mapped run's survives.
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::Quads;
        let older = mapped(&delta(layout, 0..2, 5..6), dir.path(), "older");
        let newer = delta(layout, 5..6, 1..2);
        assert_merges_as_the_oracle(&[older, newer], encoding, "an owned and a mapped run");
        // By hand: inserts 1 and 2 and a tombstone of 10, then an insert of 3 and a
        // tombstone of 2. Visible: 1 and 3 inserted, 10 a tombstone.
        let runs = [delta(layout, 1..3, 10..11), delta(layout, 3..4, 2..3)];
        let merged = assert_merges_as_the_oracle(&runs, encoding, "by hand");
        let spog = merged.permutation(Permutation::Spog);
        let visible: Vec<(Key, bool)> = spog
            .keys
            .iter()
            .enumerate()
            .map(|(i, key)| (key, spog.is_tombstone(i)))
            .collect();
        let key = |s: u64| Permutation::Spog.to_key(&statement(s, graph_of(layout)));
        assert_eq!(
            visible,
            vec![(key(1), false), (key(3), false), (key(10), true)],
            "{encoding:?}"
        );
    }
    set_index_encoding(IndexEncoding::Fast);
}

/// What a merge of `runs` may hold beside the run it builds, `out` bytes: twice that run
/// (its arrays grow geometrically, and a growth or the final shrink holds the old array
/// beside the new one), per order its constant (the merge's state, a chunk of at most
/// 65,536 keys with its blocks' header scratch and slice list, the arrays' first
/// capacities, its result slot), and 1 KiB a thread of the pool (a compact block's
/// distinct values).
fn allowance(runs: &[Arc<Run>], out: usize) -> usize {
    let entries: usize = runs.iter().map(|run| run.entries() as usize).sum();
    let chunk = entries.min(1 << 16);
    let per_order = super::merge::scan_bytes(runs.len())
        + 32 * chunk
        + (72 + 16) * chunk.div_ceil(128)
        + 4 * (72 + 32 + 8 + 8)
        + size_of::<PermutationRun>();
    let orders = runs[0].layout().permutations().len();
    2 * out + orders * per_order + rayon::current_num_threads() * 1024
}

/// A merge holds beside the run it builds at most twice that run and a constant per order
/// ([`allowance`]): it keeps no list of entries that grows with its window. Measured on a
/// window whose entries all cancel, one with one block left, a compact one whose palettes
/// grow its arrays past a chunk, and one with 200,000 survivors.
#[test]
fn a_merge_holds_beside_its_run_at_most_twice_the_run_and_a_chunk_per_order() {
    if !nrese_exec::measure::alone() {
        return;
    }
    let layout = Layout::Quads;
    let cases = [
        (
            "all cancelled",
            IndexEncoding::Fast,
            vec![
                delta(layout, 0..20_000, 0..0),
                delta(layout, 0..0, 0..20_000),
            ],
        ),
        (
            "one block left",
            IndexEncoding::Fast,
            vec![base(layout, 0..20_000), delta(layout, 0..0, 0..19_900)],
        ),
        (
            "compact, palettes past a chunk",
            IndexEncoding::Compact,
            vec![
                base(layout, 0..150_000),
                delta(layout, 150_000..150_100, 0..100),
            ],
        ),
        (
            "200,000 survivors",
            IndexEncoding::Fast,
            vec![
                base(layout, 0..200_000),
                delta(layout, 200_000..202_000, 0..2_000),
            ],
        ),
    ];
    for (name, encoding, runs) in cases {
        set_index_encoding(encoding);
        let (merged, held) = nrese_exec::measure::measure(|| merge_runs(&runs));
        let out = merged.memory_bytes() as usize;
        let beside = held.saturating_sub(out);
        let allowed = allowance(&runs, out);
        eprintln!(
            "{name}: {held} bytes held, the run {out}, beside it {beside}, allowed {allowed}"
        );
        assert!(
            beside <= allowed,
            "{name}: {beside} bytes held beside a run of {out}, more than {allowed}"
        );
    }
    set_index_encoding(IndexEncoding::Fast);
}
