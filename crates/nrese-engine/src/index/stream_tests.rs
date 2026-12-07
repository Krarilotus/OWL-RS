//! A compaction's merge ([`merge_runs`], and within `budgets.compaction_memory`,
//! [`merge_runs_within`]): the run it builds, against an independent oracle, and the memory
//! it holds beside that run while it builds it.
//!
//! The tests that set the process's index encoding, or count the orders being built, run
//! alone in a process of their own ([`nrese_exec::measure::alone`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use super::Layout;
use super::compaction::{Build, MergeBounds, active, merge_runs, merge_runs_within};
use super::keys::{IndexEncoding, PackedKeys, set_index_encoding};
use super::merge::{scan_bytes, scan_bytes_checked};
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

/// `C(N, k)` of contract §3c, for a window of `n` entries in `k` runs: the merge's state
/// (`scan_bytes(k)`), a chunk of `c = min(N, 65,536)` keys (32 bytes each) with its blocks'
/// header scratch and slice list (72 + 16 bytes a block of 128), the arrays' first
/// capacities (4 × (72 + 32 + 8 + 8)) and the driver's slot. `None` where it can't be stated.
fn order_constant(n: u64, k: usize) -> Option<u64> {
    let c = n.min(1 << 16);
    (scan_bytes(k) as u64)
        .checked_add(32 * c + (72 + 16) * c.div_ceil(128) + 4 * (72 + 32 + 8 + 8))?
        .checked_add(size_of::<PermutationRun>() as u64)
}

/// Contract §3b, worked out here and not taken from the planner, for a window of `n` entries
/// in `k` runs on `threads` threads, with `B = ⌈N/128⌉` blocks and `W = ⌈N/64⌉` tombstone
/// words: `P1 = 2 × (32N + 104B + 8 + 8W) + C(N, k)`, `P2 = 2 × 104B + C(N, k)` (each `None`
/// where it can't be stated) and `S = T × 1 KiB`.
fn contract_bounds(n: u64, k: usize, threads: usize) -> (Option<u64>, Option<u64>, u64) {
    let (b, w) = (n.div_ceil(128), n.div_ceil(64));
    let c = order_constant(n, k);
    let p1 = n
        .checked_mul(32)
        .and_then(|keys| keys.checked_add(b.checked_mul(104)?))
        .and_then(|arrays| arrays.checked_add(8)?.checked_add(w.checked_mul(8)?))
        .and_then(|arrays| arrays.checked_mul(2)?.checked_add(c?));
    let p2 = b
        .checked_mul(2 * 104)
        .and_then(|metadata| metadata.checked_add(c?));
    (p1, p2, threads as u64 * 1024)
}

/// The bounds of a merge of `runs` on this pool ([`contract_bounds`]): `P1`, `P2` and `S`.
fn bounds_of(runs: &[Arc<Run>]) -> (u64, u64, u64) {
    let entries = runs.iter().map(|run| run.entries()).sum();
    let (p1, p2, s) = contract_bounds(entries, runs.len(), rayon::current_num_threads());
    (p1.unwrap(), p2.unwrap(), s)
}

/// Settings of `budgets.compaction_memory` that take each path of a merge of `runs`, each
/// with the build it must take: one pass (every order fits), two passes with every order
/// at once, two passes one at a time, and one byte below the floor.
fn settings(runs: &[Arc<Run>]) -> Vec<(u64, Build)> {
    let orders = runs[0].layout().permutations().len();
    let (p1, p2, s) = bounds_of(runs);
    vec![
        (orders as u64 * p1 + s, Build::OnePass),
        (orders as u64 * p2 + s, Build::TwoPasses { at_once: orders }),
        (p2 + s, Build::TwoPasses { at_once: 1 }),
        (
            p2 + s - 1,
            Build::BelowFloor {
                floor: Some(p2 + s),
            },
        ),
    ]
}

/// Merges `runs` in `encoding` and checks every order of the result against the oracle:
/// the keys byte for byte as an independent packing of the oracle's keys in that encoding,
/// the tombstone marks apart. Unset, the merge takes the release path; at each setting
/// ([`settings`]) it takes the build it must and makes the same run, byte for byte.
/// Returns the merged run.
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
    let assert_same = |set: &Run, build: Build| {
        for &p in layout.permutations() {
            assert_eq!(
                bytes_of(&set.permutation(p).keys),
                bytes_of(&merged.permutation(p).keys),
                "{context}, {p:?}, {encoding:?}, {build:?}: the keys"
            );
            assert_eq!(
                set.permutation(p).tombstones,
                merged.permutation(p).tombstones,
                "{context}, {p:?}, {encoding:?}, {build:?}: the tombstone marks"
            );
        }
    };
    let (unset, build) = merge_runs_within(runs, None);
    assert_eq!(build, Build::Unset, "{context}: unset, the release path");
    assert_same(&unset, build);
    for (memory, expected) in settings(runs) {
        let (set, build) = merge_runs_within(runs, Some(memory));
        assert_eq!(build, expected, "{context}, {memory} bytes");
        assert_same(&set, build);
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
/// keys byte for byte as an independent packing of them and its tombstone marks apart,
/// unset and at every setting of `budgets.compaction_memory`, each path the one it must
/// take; and a small window's visible entries are the ones worked out by hand.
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
    let entries = runs.iter().map(|run| run.entries()).sum();
    let per_order = order_constant(entries, runs.len()).unwrap() as usize;
    let orders = runs[0].layout().permutations().len();
    2 * out + orders * per_order + rayon::current_num_threads() * 1024
}

/// A merge holds beside the run it builds at most twice that run and a constant per order
/// ([`allowance`]): it keeps no list of entries that grows with its window. Within
/// `budgets.compaction_memory` it holds at most the setting, on each path it takes, or below
/// the floor at most the floor. Measured on a window whose entries all cancel, one with one
/// block left, a compact one whose palettes grow its arrays past a chunk, and one with
/// 200,000 survivors.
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
        let (_, p2, s) = bounds_of(&runs);
        let two_at_once = (2 * p2 + s, Build::TwoPasses { at_once: 2 });
        for (memory, expected) in settings(&runs).into_iter().chain([two_at_once]) {
            let ((merged, build), held) =
                nrese_exec::measure::measure(|| merge_runs_within(&runs, Some(memory)));
            assert_eq!(build, expected, "{name}, {memory} bytes");
            let out = merged.memory_bytes() as usize;
            let beside = held.saturating_sub(out);
            let allowed = match build {
                Build::BelowFloor { floor } => floor.unwrap(),
                _ => memory,
            } as usize;
            eprintln!("{name}, {build:?}: beside the run {beside}, allowed {allowed}");
            assert!(
                beside <= allowed,
                "{name}, {build:?}: {beside} bytes held beside a run of {out}, more than {allowed}"
            );
        }
    }
    set_index_encoding(IndexEncoding::Fast);
}

/// A set merge builds at most as many orders at once as its setting lets fit (`J`), and,
/// on a pool of at least that many threads with each build waiting until that many are
/// under way, exactly that many.
#[test]
fn a_set_merge_builds_at_most_the_orders_that_fit_at_once() {
    if !nrese_exec::measure::alone() {
        return;
    }
    let layout = Layout::Quads;
    let runs = [
        base(layout, 0..200_000),
        delta(layout, 200_000..202_000, 0..2_000),
    ];
    let orders = layout.permutations().len();
    let (_, p2, s) = bounds_of(&runs);
    for at_once in [1, 2, orders] {
        let memory = at_once as u64 * p2 + s;
        active::reset();
        let (_, build) = merge_runs_within(&runs, Some(memory));
        assert_eq!(build, Build::TwoPasses { at_once });
        assert!(
            active::most() <= at_once,
            "{} orders at once, {at_once} allowed",
            active::most()
        );
        if rayon::current_num_threads() >= at_once {
            active::reset();
            active::hold(at_once);
            merge_runs_within(&runs, Some(memory));
            active::hold(0);
            assert_eq!(active::most(), at_once, "{at_once} orders held at once");
        }
    }
}

/// The plan's arithmetic is checked. A window too large for one pass over every order to
/// be stated (2^56 entries) goes to two passes, and twice the floor gives two orders at once,
/// not a report below the floor; a window whose floor can't be stated is below it, its
/// floor unstated. The settings come from contract §3 ([`contract_bounds`]).
#[test]
fn a_plan_past_what_can_be_stated_takes_two_passes_or_reports_an_unstated_floor() {
    let threads = 8;
    let (p1, p2, s) = contract_bounds(1 << 56, 2, threads);
    assert_eq!(
        p1.and_then(|p1| p1.checked_mul(7)),
        None,
        "the case: one pass over seven orders can't be stated"
    );
    assert_eq!(
        Build::plan(MergeBounds::of(1 << 56, 2, threads), 7, 2 * p2.unwrap() + s),
        Build::TwoPasses { at_once: 2 }
    );
    assert_eq!(
        contract_bounds(u64::MAX, 2, threads).1,
        None,
        "the case: the floor can't be stated"
    );
    assert_eq!(
        Build::plan(MergeBounds::of(u64::MAX, 2, threads), 7, u64::MAX),
        Build::BelowFloor { floor: None }
    );
}

/// The scan allowance a compaction's bound counts is the one charged reads reserve, where
/// it is representable, and unstated where it isn't.
#[test]
fn the_checked_scan_allowance_is_the_scan_allowance() {
    for runs in 1..=64 {
        assert_eq!(
            scan_bytes_checked(runs),
            Some(scan_bytes(runs) as u64),
            "{runs} runs"
        );
    }
    assert_eq!(scan_bytes_checked(usize::MAX), None);
}
