//! Parts of a parallel operator that charge the query's memory budget: the one way such an
//! operator runs them ([`Parts`]).
//!
//! Inside parallel parts, a charge is judged against what the siblings hold at that moment,
//! so a refusal there can follow the schedule. Here a query is refused only where its parts,
//! run one at a time in index order, are refused:
//! - the parts run in parallel, charging a budget beside the operator's that records no
//!   refusal ([`Budget::unrecorded_beside`]): a refusal there marks nothing refused, so it
//!   changes neither what is published of the query's answer nor its credit at the server;
//! - on a refusal by the query's own limit inside them, everything they made is let go (their
//!   outputs, with the charges they hold, and the rows they counted), and the parts run again
//!   one at a time, in index order, on the calling thread, charging the operator's budget;
//!   that run's verdict is final, and its refusal is recorded as any charge's is;
//! - cancellation wins; a refusal by a level shared between queries (the server's) and a
//!   part's own stop ([`PartStop::Other`]) are final, the shared refusal recorded.
//!
//! A part reads nothing of the pool it runs on: its boundaries and the share it takes of a
//! grant's or a cache's spare ([`PartRun::shares`]) come from the operator. So the run one
//! at a time is the run on one worker.

use std::cell::Cell;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::{Budget, BudgetExceeded, Reservation};

/// What a part's grant or cache divides its budget's spare by ([`PartRun::shares`]) where an
/// operator has more parts: as many as run at once on a pool of that many threads.
const MOST_SHARES: usize = 64;

/// Why a part, or its operator, ended without its output: refused for memory, cancelled, or
/// stopped for a reason of the operator's own (`E`), which is final.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartStop<E = Infallible> {
    Refused(BudgetExceeded),
    Cancelled,
    Other(E),
}

impl<E> From<BudgetExceeded> for PartStop<E> {
    fn from(refused: BudgetExceeded) -> Self {
        Self::Refused(refused)
    }
}

/// The cancellation of an operator that is never cancelled ([`Parts::new`]).
pub const NEVER_CANCELLED: &(dyn Fn() -> bool + Sync) = &|| false;

/// A parallel operator's parts: `count` of them, cut from its input, charging `operator`.
pub struct Parts<'c> {
    count: usize,
    operator: &'c Budget,
    /// What the parallel phase charges ([`Budget::unrecorded_beside`]), held here.
    beside: Option<Budget>,
    /// Or held shared ([`Self::sharing`]), with the charge of its allocation on `operator`.
    shared: Option<(Arc<Budget>, Reservation<&'c Budget>)>,
    cancelled: &'c (dyn Fn() -> bool + Sync),
    /// The rows the parts counted ([`PartRun::count_rows`]), of the run under way.
    rows: AtomicUsize,
}

/// What one part sees of its operator while it runs.
pub struct PartRun<'p> {
    index: usize,
    shares: usize,
    budget: &'p Budget,
    /// `budget` as a shared handle, where it is the parallel phase's ([`Parts::sharing`]).
    beside: Option<&'p Arc<Budget>>,
    rows: &'p AtomicUsize,
    /// What this part added to `rows`.
    counted: Cell<usize>,
}

impl<'p> PartRun<'p> {
    /// Its place among the parts, from 0.
    pub fn index(&self) -> usize {
        self.index
    }

    /// What a part's grant or cache divides its budget's spare by
    /// ([`crate::Grant::with_workers`]): the number of parts, up to 64, whatever the pool, so
    /// that at most one grant's cap of spare is held while up to 64 parts run at once.
    pub fn shares(&self) -> usize {
        self.shares
    }

    /// The budget this run of the part charges: the parallel phase's, or the operator's.
    pub fn budget(&self) -> &'p Budget {
        self.budget
    }

    /// [`Self::budget`] as a shared handle, for holders that keep one: the parallel phase's,
    /// or `operator`, the operator's own (the one [`Parts::sharing`] was given).
    pub fn shared_budget(&self, operator: &Arc<Budget>) -> Arc<Budget> {
        match self.beside {
            Some(beside) => Arc::clone(beside),
            None => {
                debug_assert!(
                    std::ptr::eq(&**operator, self.budget),
                    "the operator's budget"
                );
                Arc::clone(operator)
            }
        }
    }

    /// Adds `rows` to the operator's count; the count then.
    pub fn count_rows(&self, rows: usize) -> usize {
        self.counted.set(self.counted.get() + rows);
        self.rows.fetch_add(rows, Ordering::Relaxed) + rows
    }
}

impl<'c> Parts<'c> {
    /// `count` parts charging `operator`, stopped once `cancelled` says so.
    pub fn new(
        count: usize,
        operator: &'c Budget,
        cancelled: &'c (dyn Fn() -> bool + Sync),
    ) -> Self {
        Self {
            count,
            operator,
            beside: operator.unrecorded_beside(),
            shared: None,
            cancelled,
            rows: AtomicUsize::new(0),
        }
    }

    /// [`Self::new`] for parts whose holders keep their budget as a shared handle
    /// ([`PartRun::shared_budget`]): the parallel phase's budget is then allocated, that
    /// allocation charged to `operator` first.
    pub fn sharing(
        count: usize,
        operator: &'c Arc<Budget>,
        cancelled: &'c (dyn Fn() -> bool + Sync),
    ) -> Result<Self, BudgetExceeded> {
        let mut parts = Self::new(count, operator, cancelled);
        if let Some(beside) = parts.beside.take() {
            // An `Arc`'s allocation: its two counts and the budget.
            let mut held = Reservation::new(&**operator);
            held.charge(size_of::<Budget>() + 2 * size_of::<usize>())?;
            parts.shared = Some((Arc::new(beside), held));
        }
        Ok(parts)
    }

    /// The rows the parts counted: once [`Self::run`] answered, those of the run it kept.
    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::Relaxed)
    }

    /// Every part's output, in index order. A part's output holds its charges, released when
    /// it drops (it may borrow the budget its run charged, [`PartRun::budget`]); a part that
    /// stops has let go of what it charged.
    pub fn run<'s, T: Send, E: Send>(
        &'s self,
        part: impl Fn(&PartRun<'s>) -> Result<T, PartStop<E>> + Sync,
    ) -> Result<Vec<T>, PartStop<E>> {
        let this = self;
        let shares = this.count.clamp(1, MOST_SHARES);
        let attempt = |index: usize, budget: &'s Budget, beside: Option<&'s Arc<Budget>>| {
            let run = PartRun {
                index,
                shares,
                budget,
                beside,
                rows: &this.rows,
                counted: Cell::new(0),
            };
            let out = if (this.cancelled)() {
                Err(PartStop::Cancelled)
            } else {
                part(&run)
            };
            (out, run.counted.get())
        };
        let beside = this.shared.as_ref().map(|(shared, _)| shared);
        let phase = match (beside, &this.beside) {
            (Some(shared), _) => &**shared,
            (None, Some(beside)) => beside,
            (None, None) => this.operator,
        };
        let first: Vec<(Result<T, PartStop<E>>, usize)> = match order::forced(this.count) {
            Some(order) => {
                let mut slots: Vec<Option<_>> = (0..this.count).map(|_| None).collect();
                for index in order {
                    slots[index] = Some(attempt(index, phase, beside));
                }
                slots
                    .into_iter()
                    .map(|slot| slot.expect("every part"))
                    .collect()
            }
            None => (0..this.count)
                .into_par_iter()
                .map(|index| attempt(index, phase, beside))
                .collect(),
        };
        let counted: usize = first.iter().map(|(_, rows)| rows).sum();
        // Cancellation wins; then the first final stop, in index order: a shared level's
        // refusal, or the operator's own; a refusal by the query's own limit runs the parts
        // again.
        let (mut cancelled, mut last, mut own) = (false, None, false);
        for (index, (out, _)) in first.iter().enumerate() {
            match out {
                Ok(_) => {}
                Err(PartStop::Cancelled) => cancelled = true,
                Err(PartStop::Refused(refused)) if !refused.shared => own = true,
                Err(_) => {
                    last.get_or_insert(index);
                }
            }
        }
        if !cancelled && last.is_none() && !own {
            return first.into_iter().map(|(out, _)| out).collect();
        }
        // Let go of everything the parts made, then of the rows they counted.
        let mut first = first;
        let stop = if cancelled {
            Some(PartStop::Cancelled)
        } else {
            last.map(|index| match first.swap_remove(index).0 {
                Err(stop) => stop,
                Ok(_) => unreachable!("a stop"),
            })
        };
        drop(first);
        this.rows.fetch_sub(counted, Ordering::Relaxed);
        if let Some(stop) = stop {
            if let PartStop::Refused(_) = stop {
                // As the operator's budget would have recorded it.
                this.operator.record_refusal();
            }
            return Err(stop);
        }
        // One at a time, in index order, on this thread, charging the operator's budget: the
        // verdict of one worker.
        let mut kept = Vec::with_capacity(this.count);
        for index in 0..this.count {
            match attempt(index, this.operator, None) {
                (Ok(out), _) => kept.push(out),
                (Err(stop), _) => {
                    drop(kept);
                    this.rows.store(0, Ordering::Relaxed);
                    return Err(stop);
                }
            }
        }
        Ok(kept)
    }
}

/// The parallel phase of the [`Parts::run`]s on this thread with `order.len()` parts runs
/// them in `order`, one after another on this thread; `None` ends it. For tests, here and in
/// other crates (the `forced-order` feature of a dev-dependency; never in product builds,
/// `scripts/check-features.sh`).
#[cfg(any(test, feature = "forced-order"))]
pub fn force_order(order: Option<Vec<usize>>) {
    order::force(order);
}

/// The order a test runs the parallel phase's parts in, one after another on its thread.
mod order {
    #[cfg(any(test, feature = "forced-order"))]
    thread_local! {
        static FORCED: std::cell::RefCell<Option<Vec<usize>>> = const {
            std::cell::RefCell::new(None)
        };
    }

    #[cfg(any(test, feature = "forced-order"))]
    pub(super) fn force(order: Option<Vec<usize>>) {
        FORCED.with(|forced| *forced.borrow_mut() = order);
    }

    /// The forced order of `count` parts, if a test set one for so many.
    #[cfg(any(test, feature = "forced-order"))]
    pub(super) fn forced(count: usize) -> Option<Vec<usize>> {
        FORCED.with(|forced| forced.borrow().clone().filter(|order| order.len() == count))
    }

    #[cfg(not(any(test, feature = "forced-order")))]
    #[inline(always)]
    pub(super) fn forced(_: usize) -> Option<Vec<usize>> {
        None
    }
}

#[cfg(test)]
#[path = "parts_tests.rs"]
mod tests;
