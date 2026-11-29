//! Planner statistics (XC4): how many distinct values a pattern position takes.
//!
//! Exact counts of a pattern's matches are cheap (O(r log n)); distinct counts are not
//! (O(d log n) for d values). The first request for a pattern computes its distinct count
//! exactly from the index ([`Snapshot::distinct_in`]); the engine then keeps it across
//! revisions until the pattern's match count drifts by more than a quarter. Values may
//! therefore be slightly stale: they serve cost estimates, never results.
//!
//! The default graph's characteristic sets ([`super::characteristic`]) are kept likewise,
//! per read model, until its size drifts by a quarter. Built on every core over slices
//! of the subjects, and saved beside the checkpoint (`derived/`), so that a restart reads
//! them instead of scanning the store again; a load builds them before it returns
//! ([`Statistics::prepare_sets`]). No query plans on a half-built state, and no build
//! takes every core beside the queries (DBpedia core q02 ran 3.3-7.5 ms beside one, 2.0
//! ms after it):
//!
//! - Sets kept or saved but drifted: every planner goes on with them, while one rebuild
//!   on a thread of its own, scanning on that thread alone, replaces them when done.
//! - None at all (a first use without a load's build): the first planner builds them and
//!   every planner that arrives meanwhile, on a Rayon worker or not, plans with them too.
//!   No lock is held while they build: a sliced build of [`nrese_exec::cell`], each scan
//!   a queue of subject slices run by the builder, by lanes it spawns, and by every planner
//!   that waits, slice by slice, each slice alone (no Rayon inside it).
//!
//! The sets kept are charged to the budget the engine's owner gives it
//! ([`Statistics::set_budget`]; none: unlimited), for as long as they are kept: built into
//! charged vectors ([`Gathered::kept`]), so that the charge is what they hold. A rebuild
//! builds and charges the new sets while the old are still kept, then replaces them: while
//! a rebuild ends the budget must hold the old sets, the new ones and the build's charged
//! scratch (its sort keys), not only two copies. Where it can't take the new ones, the
//! old stay, and the next drift tries again; a refusal never leaves fewer sets than before.
//!
//! A scan stops once the slices have found more than
//! [`MAX_SETS`](super::characteristic::MAX_SETS) sets between them.
//!
//! Only a published snapshot admits (published-only admission): every claim, rebuild,
//! build, save, load and kept entry here takes its [`SharedState`] and works on that
//! token's snapshot alone. An unpublished one (a writer's pending state, a speculative or
//! private one, a view of them) reads what published snapshots kept and computes the rest
//! for itself, keeping nothing: with no sets kept it plans without them. A restricted view
//! of a published snapshot keeps its own statistics ([`Statistics::for_view`]), which have
//! no directory. A closed store's statistics write and read its directory no more
//! ([`Statistics::close_dir`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use nrese_exec::budget::{Budget, BudgetExceeded, ChargedVec};
use nrese_exec::cell::{self, Build, BuildCell, Builder, Claim, Kind, Scan};
use parking_lot::Mutex;

use super::characteristic::{CharacteristicSets, Gathered, PairCounts, Partial, SetCount};
use super::snapshot::{HeavyGroups, SnapshotIdentity};
use super::{ReadModel, SharedState, Snapshot, Version};
use crate::quad::{GraphSelector, Permutation, QuadPattern};
use crate::term::{TermId, TermKind};
use crate::visit::{Stopped, Visitor};

/// The characteristic sets of one read model as built at a size (`None`: there were too
/// many to keep, or the budget couldn't take them), and whether a rebuild is under way.
struct Sets {
    built: Option<cell::Kept<CharacteristicSets>>,
    at: u64,
    rebuilding: bool,
}

/// The size of a model whose default graph is read expanded (`Statistics::ineligible`): it
/// fits none, so the first view that can scan rebuilds.
const INELIGIBLE: u64 = u64::MAX;

impl Sets {
    /// Whether sets built at its size serve `size`: within a quarter; an ineligible mark
    /// serves none.
    fn fits(&self, size: u64) -> bool {
        self.at != INELIGIBLE && size.abs_diff(self.at) <= self.at / 4
    }

    fn sets(&self) -> Option<Arc<CharacteristicSets>> {
        self.built.as_ref().map(|kept| Arc::clone(kept.value()))
    }
}

/// A model's rebuild asked for, reset where its thread unwinds or never runs (a failed
/// spawn drops the closure that holds it), so the next drifted planner asks again. Disarmed
/// where the thread returns, which resets the flag itself: then it can't clear a later
/// rebuild's. It takes `sets`: never made or dropped while they are held.
struct ResetRebuilding {
    statistics: Arc<Statistics>,
    model: ReadModel,
    armed: bool,
}

impl ResetRebuilding {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ResetRebuilding {
    fn drop(&mut self) {
        if self.armed
            && let Some(kept) = self.statistics.sets.lock().get_mut(&self.model)
        {
            kept.rebuilding = false;
        }
    }
}

/// How a planner came by the sets ([`Statistics::kept_sets`]).
enum Kept {
    /// Kept for its size, or kept and drifted (a rebuild started if none was).
    Sets(Option<Arc<CharacteristicSets>>),
    /// None kept or saved.
    Cold,
}

/// Slots of the distinct-count cache: direct-mapped by the key's hash, an entry replacing
/// the one in its slot. Allocated in full at the first entry kept, so what it holds is what
/// is charged, and never more.
const DISTINCT_SLOTS: usize = 1 << 14;

/// Patterns with more matches get no distinct count (`None`): computing it would hold up
/// the first query that plans with them.
const MAX_MATCHES: u64 = 1 << 22;

type Key = (ReadModel, QuadPattern, Permutation);

/// A distinct-count cache slot: the key, its distinct count, the match count it was
/// computed at, and the published snapshot that last counted the key's matches here with
/// that count: the same snapshot asks again without counting them again.
type Slot = Option<(Key, u64, u64, Option<(SnapshotIdentity, u64)>)>;

/// The engine's distinct-count cache, shared by all snapshots.
#[derive(Default)]
pub(crate) struct Statistics {
    /// Per key, in its slot: the distinct count and the match count it was computed at.
    /// `None` before the first entry kept, where the budget refused the slots, and always in
    /// a view's statistics (`view`), which keep none.
    distinct: Mutex<Option<ChargedVec<Slot>>>,
    /// A view's statistics ([`Self::for_view`]): they keep no distinct count, so a view's
    /// planning query walks for itself and nothing of it outlives the query.
    view: bool,
    /// Node counts (distinct subjects and objects) of versions, exact. An entry holds its
    /// version weakly: while it does, the allocation can't be reused, so a pointer match
    /// is the same version (a transaction's pending snapshot shares its base's revision
    /// number, not its content).
    nodes: Mutex<Vec<NodeCount>>,
    /// Heavy groups of patterns at versions, exact, held as the node counts are.
    heavy: Mutex<Vec<HeavyEntry>>,
    /// Walks for heavy groups begun: what the tests count.
    heavy_walks: AtomicU64,
    /// Per read model, the default graph's characteristic sets.
    sets: Mutex<HashMap<ReadModel, Sets>>,
    /// Per read model, the build of its sets under way: one at a time, and planners that
    /// need the sets meanwhile help it and wait for it.
    building: BuildCell<ReadModel, CharacteristicSets>,
    /// What the sets kept are charged to (`None`: an unlimited budget of their own).
    budget: Mutex<Option<Arc<Budget>>>,
    /// Where they are saved and read back (`derived/` of a durable engine), while its store
    /// is open: held across every save and load, so that [`Self::close_dir`] waits for one
    /// under way and none starts after it.
    dir: Mutex<Option<std::path::PathBuf>>,
    /// Scans of the store for the sets begun: what the tests count.
    scans: AtomicU64,
    /// Ineligible marks made ([`Self::ineligible`]): a build decided before the latest
    /// neither saves nor installs its sets, so an older snapshot's sets never replace it.
    marks: AtomicU64,
    /// The corpora of reader-scoped searches and their lineage ([`super::corpora`]): made
    /// by the first such search, so an engine whose searches are all global holds none and
    /// its commits record nothing. The engine's, shared with the views made from its
    /// snapshots ([`Self::for_view`]): corpora are kept by the statements' identity, which
    /// a view has of its own.
    pub(crate) corpora: super::corpora::Corpora,
    /// Called once by the next build, its first scan published and not begun: what the
    /// tests hold a build with.
    #[cfg(test)]
    hook: Mutex<Option<Hook>>,
    /// Rebuild threads asked for ([`Self::spawn`]): what the tests count.
    #[cfg(test)]
    spawns: AtomicU64,
    /// Fails every rebuild thread's spawn as the OS fails one: what the tests set.
    #[cfg(test)]
    fail_spawns: std::sync::atomic::AtomicBool,
}

/// What a test runs at the next build's first scan ([`Statistics::hook`]).
#[cfg(test)]
type Hook = Box<dyn FnOnce(&Build<CharacteristicSets>) + Send>;

/// Slices of the subject ids for scanning a graph by subject on every core: the
/// dictionary's IRIs and blank nodes each cut into `slices` (their payloads are dictionary
/// indexes), then every other kind at once. In id order, together all ids.
fn subject_ranges(entries: u64, slices: u64) -> Vec<(TermId, TermId)> {
    let mut starts = vec![0u64];
    for kind in [TermKind::Iri, TermKind::BlankNode] {
        let (first, last) = TermId::kind_range(kind);
        for i in 0..slices {
            starts.push(
                TermId::new(kind, entries * i / slices)
                    .raw()
                    .max(first.raw()),
            );
        }
        starts.push(last.raw() + 1);
    }
    starts.sort_unstable();
    starts.dedup();
    let mut ranges: Vec<(TermId, TermId)> = starts
        .windows(2)
        .map(|w| (TermId::from_raw(w[0]), TermId::from_raw(w[1] - 1)))
        .collect();
    ranges.push((
        TermId::from_raw(*starts.last().unwrap_or(&0)),
        TermId::from_raw(u64::MAX),
    ));
    ranges
}

/// A version (held weakly), what was read of it, and its node count.
type NodeCount = (Weak<Version>, ReadModel, GraphSelector, u64);

/// Node counts kept; the cache is cleared when it fills up.
const NODE_ENTRIES: usize = 64;

/// A version (held weakly), what was read of it (the pattern as read, in a permutation, the
/// groups past a match count), and those groups as kept, charged (`None`: the budget
/// couldn't take them, so the version's readers get none without walking again).
type HeavyEntry = (
    Weak<Version>,
    ReadModel,
    QuadPattern,
    Permutation,
    u64,
    Option<cell::Kept<ChargedVec<(TermId, u64)>>>,
);

/// What a heavy-group read asks for: the pattern as read, in a permutation, the groups past a
/// match count.
type HeavyRead = (QuadPattern, Permutation, u64);

/// Heavy-group lists kept; the cache is cleared when it fills up. Entries, not bytes: each
/// list's bytes are charged to the statistics' budget.
const HEAVY_ENTRIES: usize = 256;

impl Statistics {
    /// Statistics of a view of this engine's snapshots: its own, but this engine's corpora
    /// of reader-scoped searches.
    pub(crate) fn for_view(&self) -> Self {
        Self {
            corpora: self.corpora.clone(),
            view: true,
            ..Self::default()
        }
    }

    /// Statistics of an engine: with the cell its corpora of reader-scoped searches are
    /// made in ([`super::corpora::Corpora::engine`]).
    pub(crate) fn for_engine() -> Self {
        Self {
            corpora: super::corpora::Corpora::engine(),
            ..Self::default()
        }
    }

    /// The number of distinct subjects and objects of `graphs` in `model` at `snapshot`'s
    /// version as `model` reads it: cached, or computed by `count` (`None`: it can't be, and
    /// nothing is kept). Kept for a published snapshot alone; an unpublished one's is
    /// computed for it each time.
    pub(crate) fn node_count(
        &self,
        snapshot: &Snapshot,
        model: ReadModel,
        graphs: GraphSelector,
        count: impl FnOnce() -> Option<u64>,
    ) -> Option<u64> {
        let version = snapshot.data(model);
        let found = self.nodes.lock().iter().find_map(|(weak, m, g, n)| {
            (*m == model && *g == graphs && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(version)))
                .then_some(*n)
        });
        if found.is_some() {
            return found;
        }
        let n = count()?;
        if let Some(state) = snapshot.shared_state() {
            self.keep_node_count(&state, model, graphs, n);
        }
        Some(n)
    }

    /// Keeps `n` as the node count of `graphs` in `model` at the token's version.
    fn keep_node_count(
        &self,
        state: &SharedState<'_>,
        model: ReadModel,
        graphs: GraphSelector,
        n: u64,
    ) {
        let version = state.snapshot().data(model);
        let mut nodes = self.nodes.lock();
        nodes.retain(|(weak, ..)| weak.strong_count() > 0);
        if nodes.len() >= NODE_ENTRIES {
            nodes.clear();
        }
        nodes.push((Arc::downgrade(version), model, graphs, n));
    }

    /// The groups of `pattern` (as read) in `permutation` at `snapshot`'s version as `model`
    /// reads it that more than `min` quads match: kept, or walked by `walk` into vectors
    /// charged to the budget it is given (the one [`Self::set_budget`] set, else an unlimited
    /// one), and kept so. `None` where the budget can't take them: then nothing of them stays
    /// charged, and the version's readers get none without a walk each. An unpublished
    /// snapshot's are walked for it each time and kept for no one, charged to `reader` (its
    /// reader's budget) where it brought one, else as kept ones are, while it holds them.
    pub(crate) fn heavy_groups(
        &self,
        snapshot: &Snapshot,
        model: ReadModel,
        read: HeavyRead,
        reader: Option<Arc<Budget>>,
        walk: impl FnOnce(&Arc<Budget>) -> Result<ChargedVec<(TermId, u64)>, BudgetExceeded>,
    ) -> Option<HeavyGroups> {
        let (pattern, permutation, min) = read;
        let version = snapshot.data(model);
        let found = self
            .heavy
            .lock()
            .iter()
            .find_map(|(weak, m, p, perm, n, groups)| {
                (*m == model
                    && *p == pattern
                    && *perm == permutation
                    && *n == min
                    && std::ptr::eq(weak.as_ptr(), Arc::as_ptr(version)))
                .then(|| groups.as_ref().map(|kept| Arc::clone(kept.value())))
            });
        if let Some(found) = found {
            return found;
        }
        self.heavy_walks.fetch_add(1, Ordering::Relaxed);
        let kept_budget = || {
            let budget = self.budget.lock().clone();
            budget.unwrap_or_else(|| Arc::new(Budget::unlimited()))
        };
        let Some(state) = snapshot.shared_state() else {
            let budget = reader.unwrap_or_else(kept_budget);
            return walk(&budget).ok().map(Arc::new);
        };
        let budget = kept_budget();
        let kept = walk(&budget)
            .and_then(|groups| cell::Kept::new(groups, Arc::clone(&budget)))
            .ok();
        let groups = kept.as_ref().map(|kept| Arc::clone(kept.value()));
        self.keep_heavy(&state, model, read, kept);
        groups
    }

    /// Keeps `kept` as the heavy groups of `read` at the token's version.
    fn keep_heavy(
        &self,
        state: &SharedState<'_>,
        model: ReadModel,
        read: HeavyRead,
        kept: Option<cell::Kept<ChargedVec<(TermId, u64)>>>,
    ) {
        let (pattern, permutation, min) = read;
        let version = state.snapshot().data(model);
        let mut heavy = self.heavy.lock();
        heavy.retain(|(weak, ..)| weak.strong_count() > 0);
        if heavy.len() >= HEAVY_ENTRIES {
            heavy.clear();
        }
        heavy.push((
            Arc::downgrade(version),
            model,
            pattern,
            permutation,
            min,
            kept,
        ));
    }

    /// Walks for heavy groups begun ([`Self::heavy_groups`]).
    #[cfg(test)]
    pub(crate) fn heavy_walks(&self) -> u64 {
        self.heavy_walks.load(Ordering::Relaxed)
    }

    /// The characteristic sets of the default graph in `model` (see the module docs): kept
    /// (drifted ones while one rebuild replaces them), read from their file (written
    /// after a build, read at the first use after a start), or built now, the first
    /// time, by one planner while the others help with it and wait, on Rayon workers
    /// too ([`Build`]); none where that build failed (the next caller builds again). An
    /// unpublished snapshot gets the sets kept, drifted or not, and starts nothing: none if
    /// none are kept.
    pub(crate) fn characteristic_sets(
        self: &Arc<Self>,
        snapshot: &Snapshot,
        model: ReadModel,
    ) -> Option<Arc<CharacteristicSets>> {
        let Some(state) = snapshot.shared_state() else {
            return self.sets.lock().get(&model).and_then(Sets::sets);
        };
        // Read before the snapshot is found eligible: a mark made after it is newer.
        let marks = self.marks.load(Ordering::SeqCst);
        let Some(size) = Self::set_size(snapshot, model) else {
            self.ineligible(&state, model);
            return None;
        };
        if let Kept::Sets(sets) = self.kept_sets(&state, model, size, marks) {
            return sets;
        }
        let kept = || self.sets.lock().get(&model).map(Sets::sets);
        match self.building.claim(model, Kind::Sliced, kept) {
            Claim::Build(builder) => self.build_sets(&builder, &state, model, size, true, marks),
            // Another planner's build: helped with and waited for (a sliced build turns no
            // waiter away).
            Claim::Wait(build) => build.wait().ok().flatten(),
        }
    }

    /// The size `model`'s sets are built over, the default graph's statements as stored:
    /// their held count, no copy made, the one measure of a lookup, a preparation and a
    /// rebuild alike. `None` where the default graph is read expanded: its range scan reads
    /// no slice ([`Snapshot::reads_expanded`]), so it builds no sets and is not counted.
    /// Decided once, before any slice is scheduled.
    fn set_size(snapshot: &Snapshot, model: ReadModel) -> Option<u64> {
        let pattern = QuadPattern::in_graph(TermId::DEFAULT_GRAPH);
        (!snapshot.reads_expanded(model, &pattern))
            .then(|| snapshot.count_in(model, &pattern).at_least())
    }

    /// `model`'s default graph is read expanded in the token's snapshot: none of its sets
    /// are kept and none saved, so that a view whose last class goes builds them again (a
    /// size kept from before would still fit). Not a failed build: a view that can scan
    /// again finds this mark, which fits no size, and rebuilds.
    fn ineligible(&self, state: &SharedState<'_>, model: ReadModel) {
        let (replaced, marks) = {
            let mut sets = self.sets.lock();
            if sets.get(&model).is_some_and(|kept| kept.at == INELIGIBLE) {
                return;
            }
            let ineligible = Sets {
                built: None,
                at: INELIGIBLE,
                rebuilding: false,
            };
            (
                sets.insert(model, ineligible),
                self.marks.fetch_add(1, Ordering::SeqCst) + 1,
            )
        };
        // The old sets let go outside the lock.
        drop(replaced);
        self.save_sets(state, model, INELIGIBLE, None, marks);
    }

    /// The build of `model`'s sets for a caller that must build whatever is kept: a build
    /// under way is waited for first.
    fn claim_anyway(&self, model: ReadModel) -> Builder<'_, ReadModel, CharacteristicSets> {
        match self.building.claim_anyway(model, Kind::Sliced) {
            Ok(builder) => builder,
            Err(_) => unreachable!("a sliced build turns no waiter away"),
        }
    }

    /// What the sets kept are charged to from now on (a store's own envelope within its
    /// catalog's budget).
    pub(crate) fn set_budget(&self, budget: Arc<Budget>) {
        *self.budget.lock() = Some(budget);
        // Made again, charged to this budget, at the next entry kept.
        *self.distinct.lock() = None;
    }

    /// The sets of `model` kept, or read from their file if none are; drifted ones by more
    /// than a quarter from `size` too, with one rebuild started for them.
    fn kept_sets(
        self: &Arc<Self>,
        state: &SharedState<'_>,
        model: ReadModel,
        size: u64,
        marks: u64,
    ) -> Kept {
        // Decided under `sets`, started after it is let go: the start takes `sets` again
        // where it fails (D16-1039).
        let (found, rebuild) = {
            let mut sets = self.sets.lock();
            let kept = match sets.entry(model) {
                std::collections::hash_map::Entry::Occupied(kept) => kept.into_mut(),
                std::collections::hash_map::Entry::Vacant(vacant) => {
                    let Some((built, at)) = self.load_sets(state, model) else {
                        return Kept::Cold;
                    };
                    // Over the budget: none until the next build (there were none before).
                    vacant.insert(Sets {
                        built: built.and_then(|sets| self.keep(sets).ok()),
                        at,
                        rebuilding: false,
                    })
                }
            };
            let rebuild = !kept.fits(size) && !kept.rebuilding;
            if rebuild {
                kept.rebuilding = true;
            }
            (kept.sets(), rebuild)
        };
        if rebuild {
            // First thing after `sets` is let go: no unwind falls between the flag and it.
            let reset = ResetRebuilding {
                statistics: Arc::clone(self),
                model,
                armed: true,
            };
            self.rebuild(state, model, size, marks, reset);
        }
        Kept::Sets(found)
    }

    /// `sets` as kept, built into vectors charged to the budget ([`Gathered::kept`]); an
    /// error, nothing charged, where it can't take them.
    fn keep(
        &self,
        sets: Gathered,
    ) -> Result<cell::Kept<CharacteristicSets>, nrese_exec::BudgetExceeded> {
        let budget = self.budget.lock().clone();
        let budget = budget.unwrap_or_else(|| Arc::new(Budget::unlimited()));
        cell::Kept::new(sets.kept(&budget)?, budget)
    }

    /// Rebuilds the drifted sets of `model` on a thread of its own, scanning on that
    /// thread alone, and replaces them when done; planners go on with the old ones. The
    /// thread owns a clone of the token's snapshot and takes its own token from it for
    /// every later stage: the sets are that snapshot's, whatever
    /// is published meanwhile, built at `size`, the size its lookup measured. `reset` goes
    /// with the thread: it asks for the rebuild again at the next drifted use where the
    /// thread unwinds, or never starts. Called with no lock held.
    fn rebuild(
        self: &Arc<Self>,
        state: &SharedState<'_>,
        model: ReadModel,
        size: u64,
        marks: u64,
        reset: ResetRebuilding,
    ) {
        let (statistics, snapshot) = (Arc::clone(self), state.snapshot().clone());
        let started = self.spawn(move || {
            // A clone keeps its publication: never `None`, so never left asked for.
            let Some(state) = snapshot.shared_state() else {
                if let Some(kept) = statistics.sets.lock().get_mut(&model) {
                    kept.rebuilding = false;
                }
                reset.disarm();
                return;
            };
            let builder = statistics.claim_anyway(model);
            statistics.build_sets(&builder, &state, model, size, false, marks);
            // `build_sets` reset the flag: a later rebuild's may be set by now.
            reset.disarm();
        });
        if let Err(error) = started {
            // `reset` went with the closure, unrun: asked again at the next drifted use.
            tracing::warn!(%error, ?model, "characteristic sets not rebuilt: no thread");
        }
    }

    /// Starts `run` on a thread of its own: the rebuild's. In the tests it is counted, and
    /// fails where they ask as the OS fails one: the closure dropped unrun, as std drops it.
    fn spawn(&self, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        #[cfg(test)]
        {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            if self.fail_spawns.load(Ordering::SeqCst) {
                drop(run);
                return Err(std::io::Error::other("the test's failed spawn"));
            }
        }
        std::thread::Builder::new()
            .name("nrese-statistics".to_owned())
            .spawn(run)
            .map(drop)
    }

    /// Builds the characteristic sets of `model` now, whatever the size, keeps and saves
    /// them: for a store that has just been loaded, so that no query after a start waits
    /// for them or competes with their build.
    pub(crate) fn prepare_sets(self: &Arc<Self>, state: &SharedState<'_>, model: ReadModel) {
        let marks = self.marks.load(Ordering::SeqCst);
        let Some(size) = Self::set_size(state.snapshot(), model) else {
            self.ineligible(state, model);
            return;
        };
        let builder = self.claim_anyway(model);
        self.build_sets(&builder, state, model, size, true, marks);
    }

    /// The sets of `model` scanned (on every core or on this thread alone), kept as built
    /// at `size` and saved, and given to the planners that wait for `builder`'s build; kept
    /// and saved only if no ineligible mark was made since `marks`, read before the
    /// token's snapshot was found eligible.
    fn build_sets(
        &self,
        builder: &Builder<'_, ReadModel, CharacteristicSets>,
        state: &SharedState<'_>,
        model: ReadModel,
        size: u64,
        every_core: bool,
        marks: u64,
    ) -> Option<Arc<CharacteristicSets>> {
        let started = std::time::Instant::now();
        self.scans.fetch_add(1, Ordering::Relaxed);
        let built = self.scan_sets(builder.build(), state, model, every_core);
        tracing::debug!(
            ?model,
            statements = size,
            sets = built.as_ref().map_or(0, |s| s.len()),
            pairs = built.as_ref().is_some_and(|s| s.has_pairs()),
            every_core,
            ms = started.elapsed().as_millis() as u64,
            "characteristic sets built"
        );
        self.save_sets(state, model, size, built.as_ref(), marks);
        // Built and charged while the old sets are still kept, then put in their place.
        let kept = match built.map(|sets| self.keep(sets)) {
            Some(Ok(kept)) => Some(kept),
            // Too many sets: none kept at this size.
            None => None,
            // Over the budget: the old sets stay (none if there were none); the next
            // drift tries again.
            Some(Err(error)) => {
                tracing::warn!(%error, ?model, "characteristic sets not replaced: over the budget");
                let mut sets = self.sets.lock();
                let old = match sets.get_mut(&model) {
                    Some(old) => {
                        old.rebuilding = false;
                        old.sets()
                    }
                    None => {
                        sets.insert(
                            model,
                            Sets {
                                built: None,
                                at: size,
                                rebuilding: false,
                            },
                        );
                        None
                    }
                };
                builder.finish(old.clone());
                return old;
            }
        };
        let built = kept.as_ref().map(|kept| Arc::clone(kept.value()));
        let entry = Sets {
            built: kept,
            at: size,
            rebuilding: false,
        };
        let replaced = {
            let mut sets = self.sets.lock();
            if self.marks.load(Ordering::SeqCst) != marks {
                // A newer snapshot marked the model ineligible since the build began: these
                // sets are an older snapshot's, and the mark stays.
                if let Some(mark) = sets.get_mut(&model) {
                    mark.rebuilding = false;
                }
                Some(entry)
            } else {
                sets.insert(model, entry)
            }
        };
        // The old sets let go after the swap, outside the lock.
        drop(replaced);
        builder.finish(built.clone());
        built
    }

    /// What the sets of `model` kept are charged (their vectors' and their `Arc`'s).
    #[cfg(test)]
    fn charged(&self, model: ReadModel) -> usize {
        self.sets
            .lock()
            .get(&model)
            .and_then(|s| s.built.as_ref())
            .map_or(0, |kept| kept.bytes() + kept.value().charged())
    }

    /// Scans of the store for the characteristic sets begun so far.
    #[cfg(test)]
    pub(crate) fn scans(&self) -> u64 {
        self.scans.load(Ordering::Relaxed)
    }

    /// The sets of `model` from two scans in subject order over slices of the subjects, on
    /// every core (lanes on the current Rayon pool, and the planners that wait for
    /// `build`) or on this thread alone; the first stops once the slices have found more
    /// than [`MAX_SETS`](super::characteristic::MAX_SETS) between them.
    fn scan_sets(
        &self,
        build: &Build<CharacteristicSets>,
        state: &SharedState<'_>,
        model: ReadModel,
        every_core: bool,
    ) -> Option<Gathered> {
        let snapshot = state.snapshot();
        let ranges: Arc<[(TermId, TermId)]> = subject_ranges(
            snapshot.dictionary_len(),
            rayon::current_num_threads() as u64 * 4,
        )
        .into();
        // As many lanes as the pool has threads beside this one.
        let lanes = match every_core {
            true => {
                rayon::current_num_threads() - usize::from(rayon::current_thread_index().is_some())
            }
            false => 0,
        };
        // Slice `i` of the default graph, in subject order.
        fn slice<'s>(
            snapshot: &'s Snapshot,
            model: ReadModel,
            ranges: &[(TermId, TermId)],
            i: usize,
        ) -> Option<impl Iterator<Item = crate::quad::EncodedQuad> + 's> {
            let (low, high) = ranges[i];
            let pattern = QuadPattern::in_graph(TermId::DEFAULT_GRAPH);
            snapshot.scan_range_in(model, &pattern, Permutation::Gspo, low, high)
        }
        let count = Arc::new(SetCount::default());
        let parts = Scan::new(ranges.len(), {
            let (snapshot, ranges) = (snapshot.clone(), Arc::clone(&ranges));
            move |i| {
                slice(&snapshot, model, &ranges, i).and_then(|quads| Partial::of(quads, &count))
            }
        });
        #[cfg(test)]
        let hook = self.hook.lock().take();
        #[cfg(test)]
        if let Some(hook) = hook {
            parts.publish_on(build);
            hook(build);
        }
        let mut sets = Gathered::merge(parts.run(build, lanes, every_core)?)?;
        // The pairs need each subject's set first: a second scan.
        let subjects: Arc<[(u64, u32)]> = sets.take_subjects().into();
        if subjects.is_empty() {
            return Some(sets);
        }
        let snapshot = snapshot.clone();
        let pairs: Arc<Scan<PairCounts>> = Scan::new(ranges.len(), move |i| {
            slice(&snapshot, model, &ranges, i)
                .and_then(|quads| Gathered::pair_counts(&subjects, quads))
        });
        Some(sets.with_pair_counts(pairs.run(build, lanes, every_core)))
    }

    /// Where the derived files are (a durable engine's `derived/`).
    pub(crate) fn set_dir(&self, dir: std::path::PathBuf) {
        *self.dir.lock() = Some(dir);
    }

    fn sets_name(model: ReadModel) -> String {
        format!("statistics-{model:?}").to_ascii_lowercase()
    }

    /// Their store's directory is no more theirs (the store closes): no save or load starts
    /// after this, and one under way has ended when it returns.
    pub(crate) fn close_dir(&self) {
        *self.dir.lock() = None;
    }

    /// Saves `sets` of the token's snapshot, under the directory's lock (see `dir`), unless
    /// a newer ineligible mark than `marks` was made: its record is the one saved.
    fn save_sets(
        &self,
        state: &SharedState<'_>,
        model: ReadModel,
        size: u64,
        sets: Option<&Gathered>,
        marks: u64,
    ) {
        let snapshot = state.snapshot();
        let dir = self.dir.lock();
        let Some(dir) = dir.as_deref() else {
            return;
        };
        if self.marks.load(Ordering::SeqCst) != marks {
            return;
        }
        let covered = snapshot.dictionary_len();
        // A private snapshot's sets name ids the dictionary doesn't have: never saved.
        let Some(fingerprint) = snapshot
            .shared_dictionary()
            .and_then(|dictionary| dictionary.fingerprint(covered))
        else {
            return;
        };
        let written =
            crate::term::derived::save(dir, &Self::sets_name(model), covered, fingerprint, |w| {
                w.u64(size)?;
                match sets {
                    Some(sets) => {
                        w.u32(1)?;
                        sets.write(w)
                    }
                    None => w.u32(0),
                }
            });
        if let Err(error) = written {
            tracing::warn!(%error, "characteristic sets not saved; they are built again after a restart");
        }
    }

    /// The sets of `model` saved for the token's dictionary: (`None` for the ineligible
    /// mark, the size they were built at). Read under the directory's lock (see `dir`). A
    /// record of no sets at any other size is read as none saved: a file from before the
    /// mark may have saved an expanded size so, and its view rebuilds.
    fn load_sets(
        &self,
        state: &SharedState<'_>,
        model: ReadModel,
    ) -> Option<(Option<Gathered>, u64)> {
        let dir = self.dir.lock();
        let dir = dir.as_deref()?;
        let dictionary = state.snapshot().shared_dictionary()?;
        let (_, loaded) = crate::term::derived::load(dir, &Self::sets_name(model), |covered| {
            dictionary.fingerprint(covered)
        })?;
        let mut reader = loaded.reader();
        let size = reader.u64()?;
        let sets = match reader.u32()? {
            0 if size == INELIGIBLE => None,
            0 => return None,
            _ => Some(Gathered::read(&mut reader)?),
        };
        Some((sets, size))
    }

    /// The number of distinct values of `permutation`'s first unbound component among the
    /// matches of `pattern` in `model`: cached, or computed now (see the module docs), and
    /// kept for a published snapshot of the engine alone (a view's statistics keep none).
    /// `Ok(None)` where [`Snapshot::distinct_in`] can't answer. The match count that gates
    /// the walk and the walk are counted on `visit`: `Err` once it has stopped, nothing kept.
    /// The gate's count is taken once per published snapshot that asks: one with the same
    /// [identity](Snapshot::identity) reads every count alike, so it gets the count kept.
    pub(crate) fn distinct(
        &self,
        snapshot: &Snapshot,
        model: ReadModel,
        pattern: &QuadPattern,
        permutation: Permutation,
        visit: Visitor<'_>,
    ) -> Result<Option<u64>, Stopped> {
        let key = (model, *pattern, permutation);
        let slot = Self::distinct_slot(&key);
        // Only a published snapshot records the gate's count (below), so only one can find
        // its own: any other asks as before, with no identity to make and no lookup.
        let state = snapshot.shared_state().filter(|_| !self.view);
        let identity = state.as_ref().map(|_| snapshot.identity());
        let kept = identity.and_then(|identity| {
            self.distinct
                .lock()
                .as_ref()
                .and_then(|slots| match slots[slot] {
                    Some((kept, distinct, _, Some((seen, count))))
                        if kept == key && seen == identity =>
                    {
                        Some(distinct.min(count))
                    }
                    _ => None,
                })
        });
        if let Some(distinct) = kept {
            // No count to visit, but a stopped reader still gets no value.
            return match crate::visit::stopped(visit) {
                true => Err(Stopped),
                false => Ok(Some(distinct)),
            };
        }
        let count = snapshot
            .count_visited(model, pattern, visit)
            .ok_or(Stopped)?
            .at_least();
        if let Some(slots) = &mut *self.distinct.lock()
            && let Some((kept, distinct, at, seen)) = &mut slots[slot]
            && *kept == key
            && count.abs_diff(*at) <= *at / 4
        {
            if let Some(identity) = identity {
                *seen = Some((identity, count));
            }
            return Ok(Some((*distinct).min(count)));
        }
        if count > MAX_MATCHES {
            return Ok(None);
        }
        // Computed without the lock: concurrent planners may both compute it once.
        let Some(distinct) = snapshot.distinct_in(model, pattern, permutation, visit)? else {
            return Ok(None);
        };
        if let Some(state) = state {
            self.keep_distinct(&state, slot, key, distinct, count);
        }
        // Capped as a kept one is: a pattern has no more distinct values than matches, and
        // the walk counts more only for values deleted quads still shadow. So the first ask
        // and a repeated one get the same number.
        Ok(Some(distinct.min(count)))
    }

    /// The cache slot of `key`.
    fn distinct_slot(key: &Key) -> usize {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(key);
        (hash % DISTINCT_SLOTS as u64) as usize
    }

    /// Keeps `distinct` for `key` in its `slot`, as computed at `count` matches, replacing
    /// what the slot held. The slots are allocated in full at the first entry, charged to
    /// the budget at their capacity; where it can't take them, nothing is kept (the next
    /// entry asks again). The key has no snapshot dimension: the token proves that a
    /// published snapshot computed it, and names the snapshot that counted `count`.
    fn keep_distinct(
        &self,
        state: &SharedState<'_>,
        slot: usize,
        key: Key,
        distinct: u64,
        count: u64,
    ) {
        let mut cache = self.distinct.lock();
        if cache.is_none() {
            let budget = self.budget.lock().clone();
            let budget = budget.unwrap_or_else(|| Arc::new(Budget::unlimited()));
            let Ok(mut slots) = ChargedVec::with_capacity(budget, DISTINCT_SLOTS) else {
                return;
            };
            slots
                .resize(DISTINCT_SLOTS, None)
                .expect("the capacity is reserved");
            *cache = Some(slots);
        }
        if let Some(slots) = cache.as_mut() {
            let seen = (state.snapshot().identity(), count);
            slots[slot] = Some((key, distinct, count, Some(seen)));
        }
    }

    /// The bytes the distinct-count cache holds, charged (`None`: no slots): what the tests
    /// read.
    #[cfg(test)]
    pub(crate) fn distinct_bytes(&self) -> Option<usize> {
        self.distinct.lock().as_ref().map(ChargedVec::charged)
    }

    /// The distinct counts kept: what the tests read.
    #[cfg(test)]
    pub(crate) fn distinct_entries(&self) -> usize {
        self.distinct
            .lock()
            .as_ref()
            .map_or(0, |slots| slots.iter().flatten().count())
    }
}

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod distinct_tests;

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::*;
    use crate::{Engine, EngineConfig};
    use nrese_rdf::{GraphName, Literal, NamedNode, Quad};

    /// Subjects `s{i}` with one to three of three predicates.
    fn add(engine: &Engine, subjects: std::ops::Range<u32>) {
        let mut tx = engine.transaction();
        for i in subjects {
            let subject = NamedNode::new_unchecked(format!("http://example.com/s{i}"));
            for p in 0..1 + i % 3 {
                let predicate = NamedNode::new_unchecked(format!("http://example.com/p{p}"));
                let object = Literal::new_simple_literal(format!("{i}"));
                let quad = Quad::new(subject.clone(), predicate, object, GraphName::DefaultGraph);
                tx.insert(quad.as_ref());
            }
        }
        tx.commit().unwrap();
    }

    /// Heavy groups are kept within the statistics' budget, as the characteristic sets are:
    /// H complete graphs of 66 nodes give 66 H objects with 65 predecessors each, past a
    /// minimum of 64. Kept, they are charged, for as long as any holder keeps them (an
    /// entry gone with its version, a planner's list still charged until it lets go);
    /// where the budget can't take them, nothing is kept, nothing stays charged and the
    /// planner gets none, never a part (PR #81).
    #[test]
    fn heavy_groups_are_kept_within_the_statistics_budget() {
        const H: u32 = 4;
        let list_bytes = 66 * H as usize * std::mem::size_of::<(TermId, u64)>();
        let pair = |a: u32, b: u32| {
            let node = |n: u32| NamedNode::new_unchecked(format!("http://example.com/n{n}"));
            let p = NamedNode::new_unchecked("http://example.com/p");
            Quad::new(node(a), p, node(b), GraphName::DefaultGraph)
        };
        for limit in [0, list_bytes / 2, 1 << 20] {
            let engine = Engine::new(EngineConfig::default()).unwrap();
            let budget = Arc::new(Budget::new(limit));
            engine.charge_statistics_to(Arc::clone(&budget));
            let mut tx = engine.transaction();
            for g in 0..H {
                for (a, b) in (0..66).flat_map(|a| (0..66).map(move |b| (a, b))) {
                    if a != b {
                        tx.insert(pair(g * 66 + a, g * 66 + b).as_ref());
                    }
                }
            }
            tx.commit().unwrap();
            let snapshot = engine.snapshot();
            let p = snapshot
                .lookup(
                    NamedNode::new_unchecked("http://example.com/p")
                        .as_ref()
                        .into(),
                )
                .expect("interned");
            let objects = QuadPattern {
                predicate: Some(p),
                ..QuadPattern::all()
            };
            let heavy = |snapshot: &Snapshot| {
                snapshot.heavy_groups_in(ReadModel::default(), &objects, Permutation::Posg, 64)
            };
            let kept = heavy(&snapshot);
            if limit < list_bytes {
                assert!(kept.is_none(), "limit {limit}: no part of a list");
                assert_eq!(budget.used(), 0, "limit {limit}: nothing stays charged");
                continue;
            }
            let kept = kept.expect("within the budget");
            assert_eq!(kept.len(), 66 * H as usize);
            assert!(kept.iter().all(|&(_, n)| n == 65));
            let charged = budget.used();
            assert!(charged >= list_bytes, "{charged} bytes charged");
            // A commit's version, with the old snapshot gone: its entry goes, the
            // planner's list stays charged until it is dropped.
            drop(snapshot);
            let mut tx = engine.transaction();
            tx.insert(pair(10_000, 10_001).as_ref());
            tx.commit().unwrap();
            assert!(heavy(&engine.snapshot()).is_some());
            let before = budget.used();
            drop(kept);
            assert!(
                before - budget.used() >= list_bytes,
                "{before} charged before the list was dropped, {} after",
                budget.used()
            );
        }
    }

    /// Spec (the sets are built over the stored statements; a view whose default graph is
    /// read expanded builds none): preparing the sets of such a view counts no copies. One
    /// class of 300 identities, `c0 sameAs ci` with its diagonal `c0 sameAs c0`, and one
    /// statement in a named graph (each copy then asked whether it is shown, a probe each):
    /// the preparation searches fewer runs than the class has identities. An expanded size
    /// makes each of the diagonal's 90,000 pairs a copy and probes it.
    #[test]
    fn preparing_the_sets_of_a_view_read_expanded_counts_no_copies() {
        use crate::witness::{self, Site};
        let n = 300;
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let node = |name: &str| NamedNode::new_unchecked(format!("http://example.com/{name}"));
        let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
        let mut tx = engine.transaction();
        for i in 0..n {
            let edge = Quad::new(
                node("c0"),
                same_as.clone(),
                node(&format!("c{i}")),
                GraphName::DefaultGraph,
            );
            tx.insert(edge.as_ref());
        }
        let named = Quad::new(node("p"), node("p"), node("o"), node("g"));
        tx.insert(named.as_ref());
        let id = tx.intern(same_as.as_ref().into());
        tx.commit().unwrap();
        engine.transaction().install(Some(id), None);
        let before = witness::get(Site::RunProbes);
        engine.prepare_statistics();
        let probes = witness::get(Site::RunProbes) - before;
        assert!(
            probes < n,
            "{probes} run searches preparing the sets of a view read expanded"
        );
    }

    /// A read that expands equality classes has no heavy groups (its groups aren't the
    /// index's), also where a read of the same version as stored walked and kept them: a
    /// kept list answered both, and an empty one turned an expanding count's budget
    /// off.
    #[test]
    fn an_expanding_read_has_no_heavy_groups_kept_for_a_stored_one() {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let node = |name: &str| NamedNode::new_unchecked(format!("http://example.com/{name}"));
        let mut tx = engine.transaction();
        let rep = tx.intern(node("rep").as_ref().into());
        let same_as = tx.intern(node("sameAs").as_ref().into());
        let alias = tx.intern(node("alias").as_ref().into());
        tx.insert_inferred(crate::EncodedTriple {
            subject: alias,
            predicate: same_as,
            object: rep,
        });
        for i in 0..3 {
            let object = node(&format!("o{i}"));
            tx.insert(Quad::new(node("rep"), node("p"), object, GraphName::DefaultGraph).as_ref());
        }
        tx.commit().unwrap();
        engine.transaction().install(Some(same_as), None);
        let snapshot = engine.snapshot();
        let heavy = |snapshot: &Snapshot| {
            snapshot.heavy_groups_in(
                ReadModel::Materialised,
                &QuadPattern::all(),
                Permutation::Spog,
                1,
            )
        };
        assert!(heavy(&snapshot.stored()).is_some_and(|groups| !groups.is_empty()));
        assert!(
            heavy(&snapshot).is_none(),
            "an expanding read walks no index groups"
        );
    }

    /// A pattern's heavy groups are walked once per version: asked again, of the same
    /// snapshot or another of the same version, they are the ones kept; a commit's version
    /// walks again and finds what it holds. Walked per query, they made counting uniform
    /// triangles 0.3 % more instructions than without them (fleet pm-p2-count-2, 31 Oct
    /// 2026).
    #[test]
    fn heavy_groups_are_walked_once_per_version() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        // Subjects with three quads: every third, those past a minimum of two.
        add(&engine, 0..300);
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let heavy = |snapshot: &Snapshot| {
            snapshot
                .heavy_groups_in(model, &QuadPattern::all(), Permutation::Spog, 2)
                .expect("the default graph's subjects can be walked")
        };
        let snapshot = engine.snapshot();
        let first = heavy(&snapshot);
        assert_eq!(first.len(), 100);
        assert!(first.iter().all(|&(_, n)| n == 3));
        assert!(Arc::ptr_eq(&first, &heavy(&snapshot)));
        assert!(Arc::ptr_eq(&first, &heavy(&engine.snapshot())));
        assert_eq!(statistics.heavy_walks(), 1);
        add(&engine, 300..330);
        assert_eq!(heavy(&engine.snapshot()).len(), 110);
        assert_eq!(statistics.heavy_walks(), 2);
        assert_eq!(heavy(&snapshot).len(), 100, "the old version keeps its own");
        assert_eq!(statistics.heavy_walks(), 2);
    }

    /// Holds the caller until `event`; past 15 s the test fails with `what`.
    fn until(event: impl Fn() -> bool, what: &str) {
        let started = std::time::Instant::now();
        while !event() {
            assert!(started.elapsed().as_secs() < 15, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Whether a rebuild of `model`'s sets is asked for.
    fn rebuilding(statistics: &Statistics, model: ReadModel) -> bool {
        statistics
            .sets
            .lock()
            .get(&model)
            .is_some_and(|kept| kept.rebuilding)
    }

    /// The default graph's statements in `model` at `snapshot`: what sets built of it are at.
    fn size(snapshot: &Snapshot, model: ReadModel) -> u64 {
        snapshot
            .count_in(model, &QuadPattern::in_graph(TermId::DEFAULT_GRAPH))
            .at_least()
    }

    /// Spec (the module docs: drifted sets get one rebuild on a thread of its own): a rebuild
    /// whose thread panics leaves no rebuild asked for, so the next drifted planner starts one
    /// again and it replaces the sets. Before, the flag stayed set and the model was never
    /// rebuilt again until a restart (D16-1039).
    #[test]
    fn a_panicking_rebuild_clears_rebuilding_so_later_reads_retry() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        add(&engine, 0..300);
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let first = engine
            .snapshot()
            .characteristic_sets_in(model)
            .expect("built");
        assert_eq!(statistics.scans(), 1);
        add(&engine, 300..900);
        let snapshot = engine.snapshot();
        *statistics.hook.lock() = Some(Box::new(|_| panic!("the rebuild's injected panic")));
        let stale = snapshot
            .characteristic_sets_in(model)
            .expect("the old sets while the rebuild runs");
        assert!(Arc::ptr_eq(&stale, &first));
        // The reset runs on the rebuild's thread as it unwinds: polled, never read once.
        until(
            || !rebuilding(&statistics, model),
            "the panicked rebuild left its rebuild asked for",
        );
        let _ = snapshot.characteristic_sets_in(model);
        assert_eq!(
            statistics.spawns.load(Ordering::SeqCst),
            2,
            "the next drifted planner started no rebuild"
        );
        let at = size(&snapshot, model);
        until(
            || {
                statistics
                    .sets
                    .lock()
                    .get(&model)
                    .is_some_and(|s| s.at == at)
            },
            "the second rebuild replaced nothing",
        );
        let rebuilt = snapshot.characteristic_sets_in(model).expect("rebuilt");
        assert_eq!(rebuilt.subjects(), 900);
    }

    /// Spec (the module docs: planners go on with the old sets while a rebuild runs): a rebuild
    /// whose thread can't be started leaves its planner, and the next, with the old sets, and
    /// no rebuild asked for: each drifted planner asks again, and once a thread starts it
    /// replaces them. Before, the failed spawn took the sets' lock its caller held, and every
    /// planner hung (D16-1039). Planned on a thread of its own with a bounded receive, so the
    /// hang fails this test, not the run.
    #[test]
    fn spawn_failure_clears_rebuilding_without_deadlocking() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        add(&engine, 0..300);
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let first = engine
            .snapshot()
            .characteristic_sets_in(model)
            .expect("built");
        add(&engine, 300..900);
        let snapshot = engine.snapshot();
        statistics.fail_spawns.store(true, Ordering::SeqCst);
        let (planned, returned) = std::sync::mpsc::channel();
        {
            let snapshot = snapshot.clone();
            std::thread::spawn(move || {
                let one = snapshot.characteristic_sets_in(model);
                let two = snapshot.characteristic_sets_in(model);
                let _ = planned.send((one, two));
            });
        }
        let (one, two) = returned
            .recv_timeout(std::time::Duration::from_secs(15))
            .expect("the planners never returned from a failed spawn");
        assert!(one.is_some_and(|sets| Arc::ptr_eq(&sets, &first)));
        assert!(two.is_some_and(|sets| Arc::ptr_eq(&sets, &first)));
        assert!(!rebuilding(&statistics, model));
        assert_eq!(statistics.spawns.load(Ordering::SeqCst), 2);
        statistics.fail_spawns.store(false, Ordering::SeqCst);
        let _ = snapshot.characteristic_sets_in(model);
        let at = size(&snapshot, model);
        until(
            || {
                statistics
                    .sets
                    .lock()
                    .get(&model)
                    .is_some_and(|s| s.at == at)
            },
            "no rebuild after the failed spawns",
        );
        let rebuilt = snapshot.characteristic_sets_in(model).expect("rebuilt");
        assert!(!Arc::ptr_eq(&rebuilt, &first));
        assert_eq!(rebuilt.subjects(), 900);
    }

    /// Holds the next build once its first scan is published: `planners` start, and the
    /// build goes on once `asleep` of them sleep on it.
    fn holding(statistics: &Statistics, asleep: usize, planners: impl FnOnce() + Send + 'static) {
        *statistics.hook.lock() = Some(Box::new(move |build: &Build<CharacteristicSets>| {
            planners();
            let started = std::time::Instant::now();
            while build.waiting() < asleep {
                assert!(
                    started.elapsed().as_secs() < 30,
                    "the planners never waited"
                );
                std::thread::yield_now();
            }
        }));
    }

    /// Planners on Rayon workers (SHACL-SPARQL checks) that arrive during the first build
    /// plan with the complete sets, as every other planner does (q02: no plan by when a
    /// query came), and the build stays one scan: 64 planners on a pool of two threads,
    /// nested in its joins, each asleep on the build or helping it. Workers planned
    /// without the sets before. After a drift by more than a quarter every planner goes on
    /// with the old sets at once, and one rebuild on a thread of its own scans once more.
    /// The sets kept are charged to the owner's budget, the rebuilt ones in place of the old.
    #[test]
    fn planners_during_a_build_plan_with_the_complete_sets() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let budget = Arc::new(Budget::unlimited());
        engine.charge_statistics_to(Arc::clone(&budget));
        add(&engine, 0..3_000);
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let workers = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(2)
                .build()
                .unwrap(),
        );
        let planners = move |workers: &rayon::ThreadPool, snapshot: &Snapshot| {
            workers.install(|| {
                (0..64)
                    .into_par_iter()
                    .map(|_| snapshot.characteristic_sets_in(model))
                    .collect::<Vec<_>>()
            })
        };
        let same = |found: &[Option<Arc<CharacteristicSets>>], sets: &Arc<CharacteristicSets>| {
            found
                .iter()
                .all(|s| s.as_ref().is_some_and(|s| Arc::ptr_eq(s, sets)))
        };
        let snapshot = engine.snapshot();
        let (found, during) = std::sync::mpsc::channel();
        holding(&statistics, 2, {
            let (workers, snapshot) = (Arc::clone(&workers), snapshot.clone());
            move || {
                std::thread::spawn(move || {
                    let _ = found.send(planners(&workers, &snapshot));
                });
            }
        });
        let first = snapshot.characteristic_sets_in(model).expect("built");
        let during = during
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the planners finished");
        assert!(same(&during, &first));
        assert_eq!(statistics.scans(), 1);
        assert_eq!(budget.used(), statistics.charged(model));
        assert!(same(&planners(&workers, &snapshot), &first));
        // Drifted, the rebuild held back: every planner has the old sets, none waits.
        add(&engine, 3_000..6_000);
        let snapshot = engine.snapshot();
        let held = statistics.claim_anyway(model);
        assert!(same(&planners(&workers, &snapshot), &first));
        assert!(same(&[snapshot.characteristic_sets_in(model)], &first));
        // One rebuild asked for, and still asked for while its thread waits for `held`:
        // its reset goes with that thread, never with the call that started it.
        assert_eq!(statistics.spawns.load(Ordering::SeqCst), 1);
        assert!(rebuilding(&statistics, model));
        until(
            || held.build().waiting() >= 1,
            "the rebuild never waited for the held build",
        );
        drop(held);
        // One rebuild replaces them.
        let started = std::time::Instant::now();
        let size = snapshot
            .count_in(model, &QuadPattern::in_graph(TermId::DEFAULT_GRAPH))
            .at_least();
        while statistics
            .sets
            .lock()
            .get(&model)
            .is_none_or(|s| s.at != size)
        {
            assert!(started.elapsed().as_secs() < 30, "no rebuild");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(statistics.scans(), 2);
        let rebuilt = snapshot.characteristic_sets_in(model).expect("rebuilt");
        assert!(!Arc::ptr_eq(&rebuilt, &first));
        assert_eq!(rebuilt.subjects(), 6_000);
        // The old sets' vectors stay charged while anyone holds them: here, until now.
        drop((first, during));
        assert_eq!(budget.used(), statistics.charged(model));
        assert!(same(&planners(&workers, &snapshot), &rebuilt));
        assert_eq!(statistics.scans(), 2);
    }

    /// A rebuild of the same sets under a budget that holds one copy keeps the old ones,
    /// charged as before; one that holds two replaces them, and the old ones' charge goes
    /// with them. The rebuild that didn't fit dropped the kept sets
    /// and left none (and nothing charged).
    #[test]
    fn a_rebuild_the_budget_cannot_take_keeps_the_old_sets() {
        let model = ReadModel::default();
        let engine = |budget: &Arc<Budget>| {
            let engine = Engine::new(EngineConfig::default()).unwrap();
            add(&engine, 0..300);
            engine.charge_statistics_to(Arc::clone(budget));
            engine.prepare_statistics();
            engine
        };
        let unlimited = Arc::new(Budget::unlimited());
        let _measured = engine(&unlimited);
        let one = unlimited.used();
        assert!(one > 0);
        for (copies, replaced) in [(1, false), (2, true)] {
            let budget = Arc::new(Budget::new(copies * one));
            let engine = engine(&budget);
            let first = engine
                .snapshot()
                .characteristic_sets_in(model)
                .expect("kept");
            engine.prepare_statistics();
            let after = engine
                .snapshot()
                .characteristic_sets_in(model)
                .expect("still kept after the rebuild");
            assert_eq!(!Arc::ptr_eq(&first, &after), replaced, "{copies} copies");
            // Replaced, the old sets' vectors stay charged while anyone holds them.
            drop(first);
            assert_eq!(budget.used(), one, "{copies} copies");
        }
    }

    /// What the kept sets hold is what they are charged, at any number of predicates: they
    /// are built into charged vectors, and their `Arc`'s block is charged before it is
    /// allocated. A charge estimated from the maps' capacities,
    /// and the `Arc` charged after it was allocated, left 81,968 bytes uncharged at 4,096
    /// predicates.
    #[test]
    fn kept_sets_hold_no_more_than_they_charge() {
        if !nrese_exec::measure::alone() {
            return;
        }
        for predicates in [16u64, 256, 4096] {
            let statistics = Statistics::default();
            let budget = Arc::new(Budget::unlimited());
            statistics.set_budget(Arc::clone(&budget));
            // A chain over `predicates` subjects, each with a predicate of its own: as many
            // sets as predicates, and as many pairs.
            let id = |raw| TermId::from_raw(raw);
            let quads: Vec<crate::quad::EncodedQuad> = (0..predicates)
                .map(|i| {
                    let (s, o) = (id(1 + i), id(1 + (i + 1) % predicates));
                    crate::quad::EncodedQuad::new(s, id(1_000_000 + i), o, TermId::DEFAULT_GRAPH)
                })
                .collect();
            let gathered = Gathered::build(quads.clone().into_iter())
                .unwrap()
                .with_pairs(quads.into_iter());
            let (kept, excess) =
                nrese_exec::measure::measure_within(&budget, || statistics.keep(gathered).unwrap());
            assert_eq!(kept.value().len(), predicates as usize);
            assert!(kept.value().has_pairs());
            assert_eq!(
                excess, 0,
                "{predicates} predicates: {excess} bytes beyond the charge"
            );
            drop(kept);
            assert_eq!(budget.used(), 0);
        }
    }

    /// A slice that panics on a lane leaves no build stuck: the lane goes on with the queue,
    /// the builder outside the pool (which only waits for its lanes) gets the panic, the
    /// planners asleep on the build wake without sets, and the next caller builds again.
    /// Before, the panic left the lane (Rayon aborts the process on it, or with a handler
    /// that returns the queue stays unclaimed) and the builder waited for good.
    #[test]
    fn a_panicking_slice_fails_the_build_and_wakes_its_planners() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        add(&engine, 0..300);
        // The builder's thread borrows the statistics for good (a test's leak).
        let statistics: &'static Statistics =
            Box::leak(Box::new(Arc::clone(&engine.inner.shared.statistics)));
        let Claim::Build(builder) = statistics.building.claim(model, Kind::Sliced, || None) else {
            panic!("no build yet");
        };
        let Claim::Wait(build) = statistics.building.claim(model, Kind::Sliced, || None) else {
            panic!("one build at a time");
        };
        let (woke, planner) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = woke.send(build.wait().ok().flatten());
        });
        let (over, failed) = std::sync::mpsc::channel();
        let scanned = {
            std::thread::spawn(move || {
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let scan = Scan::new(2, |i| -> Option<u8> {
                        assert!(i != 0, "the injected slice panic");
                        Some(1)
                    });
                    // Not published: the planner sleeps, the lane alone runs the slices.
                    let ran = scan.run(builder.build(), 1, false);
                    drop(builder);
                    ran
                }));
                let _ = over.send(ran.is_err());
            })
        };
        let patience = std::time::Duration::from_secs(10);
        assert_eq!(
            failed.recv_timeout(patience),
            Ok(true),
            "the builder got the panic"
        );
        scanned.join().unwrap();
        assert!(matches!(planner.recv_timeout(patience), Ok(None)));
        assert!(statistics.building.is_idle());
        assert!(statistics.sets.lock().get(&model).is_none());
        assert!(engine.snapshot().characteristic_sets_in(model).is_some());
    }

    /// A planner off the pool that plans during the first build helps with its slices, then
    /// sleeps on it, and has the complete sets: the one build's, after one scan.
    #[test]
    fn an_off_pool_planner_helps_a_sliced_build_s_slices_and_gets_its_sets() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        add(&engine, 0..3_000);
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let snapshot = engine.snapshot();
        let (found, planned) = std::sync::mpsc::channel();
        // The build holds back until the planner sleeps on it.
        holding(&statistics, 1, {
            let snapshot = snapshot.clone();
            move || {
                std::thread::spawn(move || {
                    let _ = found.send(snapshot.characteristic_sets_in(model));
                });
            }
        });
        let built = snapshot.characteristic_sets_in(model).expect("built");
        let planned = planned
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the planner finished")
            .expect("the planner has the sets");
        assert!(Arc::ptr_eq(&planned, &built));
        assert_eq!(statistics.scans(), 1);
    }

    /// Spec (`characteristic.rs`: a graph with more than `MAX_SETS` sets gets none): a build
    /// that finds too many keeps none at its size, so the next planner at that size gets none
    /// at once and starts no build. Statistics' own kept failure, before any claim.
    #[test]
    fn too_many_sets_are_kept_as_none_and_the_next_planner_starts_no_build() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        // A predicate of its own per subject: one set each, one past the most kept.
        let mut tx = engine.transaction();
        let node = |name: String| NamedNode::new_unchecked(format!("http://example.com/{name}"));
        for i in 0..=super::super::characteristic::MAX_SETS {
            let quad = Quad::new(
                node(format!("s{i}")),
                node(format!("p{i}")),
                node("o".to_owned()),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let snapshot = engine.snapshot();
        assert!(
            snapshot.characteristic_sets_in(model).is_none(),
            "too many sets"
        );
        assert_eq!(statistics.scans(), 1);
        assert!(snapshot.characteristic_sets_in(model).is_none());
        assert_eq!(statistics.scans(), 1, "the next planner built again");
        assert!(statistics.building.is_idle());
    }

    /// A pool's only thread that plans during a build started outside it, with no lanes
    /// beside the builder, scans the whole first scan itself and then has the complete
    /// sets: a planner that waits never needs a thread of its own pool to get on.
    #[test]
    fn a_pools_only_thread_runs_the_build_it_waits_for() {
        let model = ReadModel::default();
        let engine = Engine::new(EngineConfig::default()).unwrap();
        add(&engine, 0..3_000);
        let statistics = Arc::clone(&engine.inner.shared.statistics);
        let one = || {
            rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap()
        };
        let (planners, builders) = (Arc::new(one()), one());
        let snapshot = engine.snapshot();
        let (found, planned) = std::sync::mpsc::channel();
        // The builder holds back until the planner sleeps: it has scanned every slice.
        holding(&statistics, 1, {
            let snapshot = snapshot.clone();
            move || {
                planners.spawn(move || {
                    let _ = found.send(snapshot.characteristic_sets_in(model));
                });
            }
        });
        // On a pool of one thread the builder spawns no lanes.
        let built = builders
            .install(|| snapshot.characteristic_sets_in(model))
            .expect("built");
        let planned = planned
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the planner finished")
            .expect("the planner has the sets");
        assert!(Arc::ptr_eq(&planned, &built));
        assert_eq!(statistics.scans(), 1);
    }
}
