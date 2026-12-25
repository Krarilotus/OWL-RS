//! Size-tiered compaction: which runs to merge (policy) and how (merge).
//!
//! Policy (ADR-0002): starting from the newest run, the merge window extends to the next
//! older run while `older.entries <= fanout * window.entries`. After compaction, each run is
//! therefore more than `fanout` times larger than all newer runs together, which bounds the
//! run count at O(log_fanout n) and keeps scans at O(log n) k-way merges. Each entry is
//! rewritten O(log n) times, i.e. write cost is O(log n) amortised per quad.
//!
//! Windows up to [`CompactionPolicy::inline_entry_limit`] entries are merged inside the
//! commit (microseconds to a few milliseconds); larger ones go to the engine's background
//! compactor, so commit latency never includes a rewrite of the base run.

use std::ops::{Deref, Range};
use std::sync::Arc;

use nrese_exec::{Budget, BudgetExceeded, ChargedVec, Reservation};

use super::Layout;
use super::keys::{BLOCK, BLOCK_META_BYTES, HEADER_BYTES, current_encoding};
use super::merge::{SignedMerge, scan_bytes, scan_bytes_checked};
use super::run::{PermutationRun, Run, build_all, build_bounded};
use crate::quad::{Key, Permutation};
use crate::term::ChargedArc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionPolicy {
    /// Size ratio between neighbouring runs; higher means fewer merges and more runs.
    pub fanout: u64,
    /// Largest window (in entries) merged synchronously inside a commit.
    pub inline_entry_limit: u64,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            fanout: 4,
            inline_entry_limit: 32 * 1024,
        }
    }
}

/// A window of runs to merge and its total entry count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionPlan {
    pub window: Range<usize>,
    pub entries: u64,
}

impl CompactionPolicy {
    /// The window of runs (a suffix of `runs`) that should be merged, if any.
    pub(crate) fn plan(&self, runs: &[impl Deref<Target = Run>]) -> Option<CompactionPlan> {
        let newest = runs.len().checked_sub(1)?;
        let mut start = newest;
        let mut entries = runs[newest].entries();
        while start > 0 && runs[start - 1].entries() <= self.fanout.saturating_mul(entries) {
            start -= 1;
            entries += runs[start].entries();
        }
        (start < newest).then_some(CompactionPlan {
            window: start..runs.len(),
            entries,
        })
    }

    pub(crate) fn is_inline(&self, plan: &CompactionPlan) -> bool {
        plan.entries <= self.inline_entry_limit
    }
}

/// Merges a contiguous window of runs into one. Entries whose signs cancel are dropped, so
/// a window that includes the oldest run leaves no tombstones. O(e log k) for e entries.
///
/// Each order's merged keys stream into packed blocks through a chunk of at most 65,536
/// keys ([`PermutationRun::from_signed`]): no list of entries grows with the window.
/// Beyond the run it builds, its working memory grows with that run's size: the run's
/// arrays grow geometrically. The encoding is read once, for every order.
pub(crate) fn merge_runs(runs: &[Arc<Run>]) -> Run {
    let layout = runs
        .first()
        .map_or_else(Default::default, |run| run.layout());
    debug_assert!(
        runs.iter().all(|run| run.layout() == layout),
        "merging runs of different stacks"
    );
    let total = runs
        .iter()
        .try_fold(0u64, |total, run| total.checked_add(run.entries()))
        .and_then(|total| usize::try_from(total).ok())
        .unwrap_or(usize::MAX);
    let encoding = current_encoding();
    let perms = build_all(layout, total, |p| {
        PermutationRun::from_signed(signed_entries(runs, p), total, encoding)
    });
    Run::from_permutations(layout, perms)
}

/// What a merge of a window of `entries` input entries over `runs` runs may hold beside the
/// run it builds, by conservative planning bounds computed before the build
/// (`budgets.compaction_memory`), on heap payload. `None` where a bound isn't representable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeBounds {
    /// An order built in one pass (`P1`): its arrays, grown geometrically, hold at most
    /// twice their final size beside it (a growth or the final shrink holds the old array
    /// beside the new), and its constant.
    pub(crate) one_pass: Option<u64>,
    /// An order built in two passes (`P2`): its headers and first keys, reserved for the
    /// input's blocks and shrunk at the end, and its constant. Its data and tombstone marks
    /// are made at their exact size: they are the run.
    pub(crate) two_passes: Option<u64>,
    /// The pool's scratch (`S`): 1 KiB a thread, a compact block's distinct values.
    pub(crate) scratch: Option<u64>,
}

impl MergeBounds {
    pub(crate) fn of(entries: u64, runs: usize, threads: usize) -> Self {
        let blocks = entries.div_ceil(BLOCK as u64);
        let constant = order_constant(entries, runs);
        Self {
            one_pass: one_pass(entries, blocks, constant),
            two_passes: blocks
                .checked_mul(2 * BLOCK_META_BYTES as u64)
                .zip(constant)
                .and_then(|(meta, constant)| meta.checked_add(constant)),
            scratch: (threads as u64).checked_mul(1024),
        }
    }
}

/// `P1`: twice the arrays of `entries` keys in `blocks` blocks at their largest (four words
/// a key, a block's header and first key, the spare word, a tombstone word per 64 keys),
/// and the order's constant.
fn one_pass(entries: u64, blocks: u64, constant: Option<u64>) -> Option<u64> {
    let arrays = entries
        .checked_mul(size_of::<Key>() as u64)?
        .checked_add(blocks.checked_mul(BLOCK_META_BYTES as u64)?)?
        .checked_add(8)?
        .checked_add(entries.div_ceil(64).checked_mul(8)?)?;
    arrays.checked_mul(2)?.checked_add(constant?)
}

/// `C(N, k)`: what an order being built holds beside its arrays: the merge's state, a chunk
/// of at most 65,536 keys with its blocks' header scratch and slice list, the arrays' first
/// capacities, and its result slot.
fn order_constant(entries: u64, runs: usize) -> Option<u64> {
    let chunk = entries.min(1 << 16);
    scan_bytes_checked(runs)?
        .checked_add(chunk * size_of::<Key>() as u64)?
        .checked_add(
            chunk.div_ceil(BLOCK as u64) * (HEADER_BYTES + size_of::<&mut [u64]>()) as u64,
        )?
        .checked_add(4 * (BLOCK_META_BYTES as u64 + 8 + 8))?
        .checked_add(size_of::<PermutationRun>() as u64)
}

/// How a merge built its run ([`merge_runs_within`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Build {
    /// `budgets.compaction_memory` unset: [`merge_runs`].
    Unset,
    /// Every order at once, in one pass, as unset: `L × P1 + S` fits.
    OnePass,
    /// Two passes, at most `at_once` orders at once: `at_once × P2 + S` fits.
    TwoPasses { at_once: usize },
    /// Two passes, one order at a time, though `P2 + S` doesn't fit: below the floor, which
    /// is `P2 + S` (`None`: too large to state).
    BelowFloor { floor: Option<u64> },
}

impl Build {
    /// The build of a window of `orders` orders within `memory` bytes, by its bounds.
    pub(crate) fn plan(bounds: MergeBounds, orders: usize, memory: u64) -> Self {
        let all = bounds
            .one_pass
            .and_then(|p1| p1.checked_mul(orders as u64))
            .and_then(|all| all.checked_add(bounds.scratch?));
        if all.is_some_and(|need| need <= memory) {
            return Self::OnePass;
        }
        let floor = bounds
            .two_passes
            .and_then(|p2| p2.checked_add(bounds.scratch?));
        match (floor, bounds.two_passes, bounds.scratch) {
            (Some(floor), Some(p2), Some(scratch)) if floor <= memory => Self::TwoPasses {
                at_once: ((memory - scratch) / p2).clamp(1, orders as u64) as usize,
            },
            _ => Self::BelowFloor { floor },
        }
    }
}

/// [`merge_runs`] within `budgets.compaction_memory`, `memory` (`None` unset), and how it
/// built the run. Unset, [`merge_runs`] itself. Set: every order at once in one pass where
/// their planning bounds fit ([`MergeBounds`], [`Build::plan`]); else two passes, as many
/// orders at once as fit, and one at a time where even one doesn't (below the floor). It
/// never refuses or waits, and builds the same run at every setting.
pub(crate) fn merge_runs_within(runs: &[Arc<Run>], memory: Option<u64>) -> (Run, Build) {
    let Some(memory) = memory else {
        return (merge_runs(runs), Build::Unset);
    };
    let layout = runs
        .first()
        .map_or_else(Default::default, |run| run.layout());
    let entries = runs
        .iter()
        .try_fold(0u64, |total, run| total.checked_add(run.entries()))
        .unwrap_or(u64::MAX);
    let capacity = usize::try_from(entries).unwrap_or(usize::MAX);
    let bounds = MergeBounds::of(entries, runs.len(), rayon::current_num_threads());
    let build = Build::plan(bounds, layout.permutations().len(), memory);
    let encoding = current_encoding();
    let twice = |p| {
        active::during(|| {
            PermutationRun::from_signed_twice(|| signed_entries(runs, p), capacity, encoding)
        })
    };
    let perms = match build {
        Build::Unset | Build::OnePass => build_all(layout, capacity, |p| {
            active::during(|| {
                PermutationRun::from_signed(signed_entries(runs, p), capacity, encoding)
            })
        }),
        Build::TwoPasses { at_once } => build_bounded(layout, capacity, at_once, twice),
        Build::BelowFloor { .. } => build_bounded(layout, capacity, 1, twice),
    };
    (Run::from_permutations(layout, perms), build)
}

/// The orders a set merge builds at once, and the most since [`active::reset`]: for the
/// tests of its bound. Nothing outside the tests.
#[cfg(test)]
pub(crate) mod active {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NOW: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);
    static HOLD: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn reset() {
        MOST.store(0, Ordering::SeqCst);
    }

    pub(crate) fn most() -> usize {
        MOST.load(Ordering::SeqCst)
    }

    /// From now on, each build waits before it begins until `builds` were under way at
    /// once (at most 10 seconds); 0 none.
    pub(crate) fn hold(builds: usize) {
        HOLD.store(builds, Ordering::SeqCst);
    }

    pub(super) fn during<T>(build: impl FnOnce() -> T) -> T {
        MOST.fetch_max(NOW.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while MOST.load(Ordering::SeqCst) < HOLD.load(Ordering::SeqCst)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let built = build();
        NOW.fetch_sub(1, Ordering::SeqCst);
        built
    }
}

#[cfg(not(test))]
mod active {
    #[inline(always)]
    pub(super) fn during<T>(build: impl FnOnce() -> T) -> T {
        build()
    }
}

fn signed_entries(
    runs: &[impl Deref<Target = Run>],
    permutation: Permutation,
) -> impl Iterator<Item = (Key, bool)> {
    let parts = runs.iter().map(|run| {
        let perm = run.permutation(permutation);
        (perm, 0, perm.keys.len())
    });
    SignedMerge::new(parts)
        .filter(|&(_, sign)| sign != 0)
        .map(|(key, sign)| (key, sign < 0))
}

/// The same signed merge, charged to the budget for a derived triple index.
pub(super) fn merge_triples(
    runs: &[ChargedArc<Run>],
    budget: &Arc<Budget>,
) -> Result<Option<ChargedArc<Run>>, BudgetExceeded> {
    let mut held = Reservation::new(Arc::clone(budget));
    let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
    let layout = Layout::DefaultGraph;
    for &p in layout.permutations() {
        let mut scratch = Reservation::new(Arc::clone(budget));
        scratch.charge(scan_bytes(runs.len()))?;
        let mut entries = ChargedVec::new(Arc::clone(budget));
        for entry in signed_entries(runs, p) {
            entries.push(entry)?;
        }
        drop(scratch);
        // Both signs cancel in every permutation if they cancel in the first.
        if entries.is_empty() {
            return Ok(None);
        }
        let (entries, scratch) = entries.into_parts();
        perms[p as usize] = PermutationRun::from_sorted_within(entries, &mut held, false)?;
        drop(scratch);
    }
    let mut run = Run::from_permutations(layout, perms);
    run.keep_triples(budget, &mut held)?;
    ChargedArc::new(run, budget).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Layout;
    use crate::quad::EncodedQuad;
    use crate::term::{TermId, TermKind};

    fn quad(n: u64) -> EncodedQuad {
        let id = |v| TermId::new(TermKind::Iri, v);
        EncodedQuad::new(id(n), id(1), id(2), TermId::DEFAULT_GRAPH)
    }

    fn run_of(size: u64) -> Arc<Run> {
        Arc::new(Run::from_quads(
            Layout::Quads,
            (0..size).map(quad).collect(),
        ))
    }

    #[test]
    fn plan_merges_the_suffix_of_comparable_runs() {
        let policy = CompactionPolicy::default();
        let window = |runs: &[Arc<Run>]| policy.plan(runs).map(|plan| plan.window);
        assert_eq!(window(&[]), None);
        assert_eq!(window(&[run_of(10)]), None);
        assert_eq!(window(&[run_of(100), run_of(1)]), None);
        assert_eq!(window(&[run_of(100), run_of(3), run_of(1)]), Some(1..3));
        assert_eq!(window(&[run_of(8), run_of(1), run_of(1)]), Some(0..3));
        let plan = policy.plan(&[run_of(8), run_of(1), run_of(1)]).unwrap();
        assert_eq!(plan.entries, 10);
        assert!(policy.is_inline(&plan));
    }

    #[test]
    fn merging_into_the_oldest_run_drops_tombstones() {
        let base = run_of(4);
        let delta = Arc::new(Run::from_delta(
            Layout::Quads,
            &[quad(9)],
            &[quad(0), quad(1)],
        ));
        let merged = merge_runs(&[base, delta]);
        assert_eq!((merged.inserts(), merged.deletes()), (3, 0));
    }

    #[test]
    fn merging_newer_runs_keeps_unmatched_tombstones() {
        let a = Arc::new(Run::from_delta(Layout::Quads, &[quad(9)], &[quad(0)]));
        let b = Arc::new(Run::from_delta(Layout::Quads, &[], &[quad(9)]));
        let merged = merge_runs(&[a, b]);
        // quad(9) cancels out; the tombstone for quad(0) still shadows an older run.
        assert_eq!((merged.inserts(), merged.deletes()), (0, 1));
    }
}
