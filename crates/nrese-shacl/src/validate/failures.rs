//! A validation's failures, and which of them a change brought: a failure at a focus node is the
//! same in both states by its shape, focus node, constraint and parameters.

use std::sync::{Arc, OnceLock};

use nrese_engine::TermId;
use nrese_exec::Reservation;
use nrese_sparql::{QueryEvaluationError, Resources};

use crate::model::Component;

/// A validation's failures with their charge, which goes where they go: the report takes
/// both, nothing is charged twice. The fields drop in this order: the strings are freed,
/// then their charge returned.
pub(crate) struct Failures {
    pub(crate) list: Vec<String>,
    /// The key of each focus-node failure, `list[graph_wide..]`'s, in its order, where the
    /// validator was keyed ([`Validator::keyed`](super::Validator::keyed)); else none.
    pub(crate) keys: Vec<FailureKey>,
    pub(crate) held: Reservation,
    /// How many of `list`'s first entries are graph-wide (an unsupported `sh:entailment`):
    /// they have no focus node. The rest are each at a focus node.
    pub(crate) graph_wide: usize,
}

/// A focus-node failure as it is compared across two compilations (design 9a §6.3): the
/// shape's node, the focus node and the constraint, its `sh:sourceConstraint` or, for a
/// component's validator, the component with its parameters' predicates and values
/// ([`crate::model::SparqlCheck::constraint`]). Its text is not part of it: two constraints
/// can fail with the same words. Terms by id, of the one dictionary both states share.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FailureKey {
    pub(super) shape: TermId,
    pub(super) focus: TermId,
    pub(super) source: Option<TermId>,
    pub(super) component: Component,
    pub(super) parameters: Box<[(TermId, TermId)]>,
}

/// The size a failure's text is charged at where it is kept ([`charge_to`](super::charge_to)), and released
/// at: its slot twice (for the vector's growth), and the text.
pub(super) fn failure_bytes(failure: &str) -> usize {
    2 * std::mem::size_of::<String>() + failure.len()
}

/// The size a failure's key is charged at, where one is kept for a comparison
/// ([`KeptFailures::Keyed`]), and released at when it is freed ([`subtract`]): its slot
/// twice, and its parameters.
pub(super) fn key_bytes(key: &FailureKey) -> usize {
    2 * std::mem::size_of::<FailureKey>() + std::mem::size_of_val(&*key.parameters)
}

/// How many entries the indexing and the subtraction of failures take between checks of
/// their resources.
const CHECK_EVERY: usize = 1024;

/// A later validation's focus-node failures by key, each taken by at most one earlier
/// failure with its key, so what the earlier side matches doesn't depend on the order its
/// evaluations run in. Indexed once every later failure is made ([`Matches::index`]); the
/// earlier side's evaluations match only while it is open ([`Matches::open`]).
pub(crate) struct Matches {
    index: OnceLock<Index>,
    open: std::sync::atomic::AtomicBool,
    held: std::sync::Mutex<Reservation>,
}

/// The later failures' keys, the positions of the keys in key order, and at the first
/// position of each run of equal keys how many of the run are taken (the run's first ones).
struct Index {
    keys: Vec<FailureKey>,
    order: Vec<usize>,
    taken: Vec<std::sync::atomic::AtomicUsize>,
}

impl Matches {
    pub(crate) fn new(resources: &Resources) -> Self {
        Self {
            index: OnceLock::new(),
            open: std::sync::atomic::AtomicBool::new(true),
            held: std::sync::Mutex::new(Reservation::new(Arc::new(resources.memory.part()))),
        }
    }

    /// Takes `keys`, the later side's, and sorts their positions by key, each position
    /// charged first; checks `resources` as it goes and around the sort.
    pub(crate) fn index(
        &self,
        keys: Vec<FailureKey>,
        resources: &Resources,
    ) -> Result<(), QueryEvaluationError> {
        let position = 2 * std::mem::size_of::<usize>();
        lock(&self.held).charge(keys.len() * position)?;
        let (mut order, mut taken) = (
            Vec::with_capacity(keys.len()),
            Vec::with_capacity(keys.len()),
        );
        for at in 0..keys.len() {
            if at % CHECK_EVERY == 0 {
                resources.check()?;
            }
            order.push(at);
            taken.push(std::sync::atomic::AtomicUsize::new(0));
        }
        resources.check()?;
        order.sort_unstable_by(|&a, &b| keys[a].cmp(&keys[b]));
        resources.check()?;
        let indexed = self.index.set(Index { keys, order, taken });
        assert!(indexed.is_ok(), "the later failures are indexed once");
        Ok(())
    }

    /// Whether the earlier side's evaluations match: only those whose failures count.
    pub(crate) fn open(&self, open: bool) {
        self.open.store(open, std::sync::atomic::Ordering::Release);
    }

    /// An earlier failure with `key`: it takes a later one with the same key not yet taken,
    /// the run of equal keys found by two binary searches and counted at its first position.
    pub(super) fn matched(&self, key: &FailureKey) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        if !self.open.load(Acquire) {
            return;
        }
        let Some(index) = self.index.get() else {
            return;
        };
        let first = index.order.partition_point(|&at| index.keys[at] < *key);
        let run = index.order[first..].partition_point(|&at| index.keys[at] == *key);
        if run > 0 {
            let _ = index.taken[first]
                .fetch_update(AcqRel, Acquire, |taken| (taken < run).then_some(taken + 1));
        }
    }
}

pub(super) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Takes from `failures` each focus-node failure an earlier one took: what is left is the
/// change's, the graph-wide failures whole. Every key is freed, with the texts it removes,
/// then their charge returned; it polls `resources` as it goes, then frees `matches` and
/// returns its charge.
pub(crate) fn subtract(
    failures: &mut Failures,
    matches: Matches,
    resources: &Resources,
) -> Result<(), QueryEvaluationError> {
    let Matches { index, held, .. } = matches;
    let mut held = held
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Which failures were taken, in their own order.
    let (keys, taken) = match index.into_inner() {
        Some(Index { keys, order, taken }) => {
            held.charge(keys.len() * std::mem::size_of::<bool>())?;
            let mut removed = vec![false; keys.len()];
            // A run's taken count is at its first position: its first ones are removed.
            let mut left = 0;
            for (position, (&at, taken)) in order.iter().zip(&taken).enumerate() {
                if position % CHECK_EVERY == 0 {
                    resources.check()?;
                }
                left = left.max(taken.load(std::sync::atomic::Ordering::Acquire));
                if left > 0 {
                    removed[at] = true;
                    left -= 1;
                }
            }
            (keys, removed)
        }
        None => (std::mem::take(&mut failures.keys), Vec::new()),
    };
    let wide = failures.graph_wide;
    let (mut kept, mut released) = (wide, 0);
    for at in wide..failures.list.len() {
        if at % CHECK_EVERY == 0 {
            resources.check()?;
        }
        released += keys.get(at - wide).map_or(0, key_bytes);
        if taken.get(at - wide).copied().unwrap_or(false) {
            released += failure_bytes(&failures.list[at]);
            continue;
        }
        failures.list.swap(kept, at);
        kept += 1;
    }
    failures.list.truncate(kept);
    failures.list.shrink_to_fit();
    drop((keys, taken));
    failures.held.release(released);
    drop(held);
    resources.check()
}

/// Which failures a validator keeps.
#[derive(Clone, Copy)]
pub(super) enum KeptFailures<'a> {
    /// Every failure's text, and no key: nothing compares them.
    All,
    /// Every failure's text, and each focus-node one's key, for a comparison with another
    /// state's ([`Validator::keyed`](super::Validator::keyed)).
    Keyed,
    /// None is made or charged ([`validate_raw_results`](super::validate_raw_results)).
    None,
    /// None is kept: each focus-node failure is matched against the later side's, by key,
    /// with no text made; no graph-wide one is made.
    Matching(&'a Matches),
}
