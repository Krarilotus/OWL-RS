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
//! - cancellation wins, wherever it is seen, also as what the parts made is let go; a refusal
//!   by a level shared between queries (the server's) is final, and recorded; a part's own
//!   stop ([`PartStop::Other`]) is final where no part was refused by the query's own limit
//!   (beside such a refusal the parts run again: the stop may follow from the refused part's
//!   rows, which one at a time it would not have counted);
//! - a site neither records nor turns a stop into an answer: a part returns the first stop it
//!   met (a read its reader refused, before what it met after), its operator's finish charges
//!   only through [`Finish`], and the operator returns the verdict typed.
//!
//! A part reads nothing of the pool it runs on: its boundaries and the share it takes of a
//! grant's or a cache's spare ([`PartRun::shares`]) come from the operator. So the run one
//! at a time is the run on one worker.

use std::cell::Cell;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::{Budget, BudgetExceeded, ChargedVec, Reservation};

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
pub struct Parts<'c, 'k> {
    count: usize,
    operator: &'c Budget,
    /// What the parallel phase charges ([`Budget::unrecorded_beside`]), held here.
    beside: Option<Budget>,
    /// Or held shared ([`Self::sharing`]), with the charge of its allocation on `operator`.
    shared: Option<(Arc<Budget>, Reservation<&'c Budget>)>,
    cancelled: &'k (dyn Fn() -> bool + Sync),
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

impl<'c, 'k> Parts<'c, 'k> {
    /// `count` parts charging `operator`, stopped once `cancelled` says so.
    pub fn new(
        count: usize,
        operator: &'c Budget,
        cancelled: &'k (dyn Fn() -> bool + Sync),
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
        cancelled: &'k (dyn Fn() -> bool + Sync),
    ) -> Result<Self, BudgetExceeded> {
        let mut parts = Self::new(count, operator, cancelled);
        if let Some(beside) = parts.beside.take() {
            // An `Arc`'s allocation: its two counts and the budget, with any alignment padding.
            let mut held = Reservation::new(&**operator);
            held.charge(crate::budget::arc_bytes::<Budget>())?;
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
        self.run_and(part, |_, outputs| Ok(outputs))
    }

    /// [`Self::run`], then `finish` on the parts' outputs, in index order: what the operator
    /// makes of them, judged with them. Where `finish` is refused by the query's own limit
    /// after a parallel phase, the parts run again one at a time and `finish` again on theirs.
    /// It charges the operator's budget through [`Finish::charge`].
    ///
    /// The operator ends cancelled wherever a cancellation is seen: before a part starts, once
    /// the parts have ended, and once `finish` has.
    pub fn run_and<'s, T: Send, U, E: Send>(
        &'s self,
        part: impl Fn(&PartRun<'s>) -> Result<T, PartStop<E>> + Sync,
        finish: impl Fn(Finish<'c>, Vec<T>) -> Result<U, PartStop<E>>,
    ) -> Result<U, PartStop<E>> {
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
                    order::after(index);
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
        let cancelled = || (this.cancelled)();
        // The phase's verdict: cancellation, seen in a part or now, wins; then a refusal by a
        // shared level (final, and recorded as the operator's budget would have recorded it);
        // a refusal by the query's own limit runs the parts again, also beside one of the
        // operator's own stops, which the refused part's rows may have brought on; else the
        // first of those stops in index order.
        let (mut stopped, mut shared, mut other, mut own) = (cancelled(), None, None, false);
        for (index, (out, _)) in first.iter().enumerate() {
            match out {
                Ok(_) => {}
                Err(PartStop::Cancelled) => stopped = true,
                Err(PartStop::Refused(refused)) if refused.shared => {
                    shared.get_or_insert(index);
                }
                Err(PartStop::Refused(_)) => own = true,
                Err(PartStop::Other(_)) => {
                    other.get_or_insert(index);
                }
            }
        }
        let quiet = Finish {
            operator: this.operator,
            record: false,
        };
        let last = match (shared, own) {
            (Some(index), _) => Some(index),
            (None, true) => None,
            (None, false) => other,
        };
        let stop = match (stopped, last, own) {
            (true, ..) => {
                drop(first);
                Some(PartStop::Cancelled)
            }
            (false, Some(index), _) => {
                let mut first = first;
                let stop = match first.swap_remove(index).0 {
                    Err(stop) => stop,
                    Ok(_) => unreachable!("a stop"),
                };
                drop(first);
                Some(stop)
            }
            (false, None, true) => {
                drop(first);
                None
            }
            (false, None, false) => {
                let outputs = first.into_iter().filter_map(|(out, _)| out.ok()).collect();
                match finish(quiet, outputs) {
                    Ok(_) if cancelled() => Some(PartStop::Cancelled),
                    Ok(done) => return Ok(done),
                    Err(_) if cancelled() => Some(PartStop::Cancelled),
                    Err(PartStop::Refused(refused)) if !refused.shared => None,
                    Err(stop) => Some(stop),
                }
            }
        };
        // Everything the parts made is let go by now; then the rows they counted.
        this.rows.fetch_sub(counted, Ordering::Relaxed);
        if let Some(stop) = stop {
            // A cancellation that came as they were let go wins too, as after the run one at a
            // time: nothing recorded.
            if cancelled() {
                return Err(PartStop::Cancelled);
            }
            if let PartStop::Refused(_) = stop {
                this.operator.record_refusal();
            }
            return Err(stop);
        }
        // One at a time, in index order, on this thread, charging the operator's budget: the
        // verdict of one worker.
        let ended = |stop: PartStop<E>| {
            this.rows.store(0, Ordering::Relaxed);
            Err(if cancelled() {
                PartStop::Cancelled
            } else {
                stop
            })
        };
        let mut kept = Vec::with_capacity(this.count);
        for index in 0..this.count {
            match attempt(index, this.operator, None) {
                (Ok(out), _) => kept.push(out),
                (Err(stop), _) => {
                    drop(kept);
                    return ended(stop);
                }
            }
        }
        if cancelled() {
            drop(kept);
            return ended(PartStop::Cancelled);
        }
        let recorded = Finish {
            operator: this.operator,
            record: true,
        };
        match finish(recorded, kept) {
            Ok(done) if !cancelled() => Ok(done),
            Ok(done) => {
                drop(done);
                ended(PartStop::Cancelled)
            }
            Err(stop) => ended(stop),
        }
    }
}

/// What [`Parts::run_and`]'s finishing step charges: the operator's budget, a refusal recorded
/// only where it is final (after the parts' run one at a time). It hands out no budget: every
/// charge of the finish goes through it, so none records a refusal of an attempt let go.
#[derive(Clone, Copy)]
pub struct Finish<'f> {
    operator: &'f Budget,
    record: bool,
}

impl<'f> Finish<'f> {
    /// A reservation of `bytes` on the operator's budget.
    pub fn reserve(&self, bytes: usize) -> Result<Reservation<&'f Budget>, BudgetExceeded> {
        let mut held = Reservation::new(self.operator);
        self.charge(&mut held, bytes)?;
        Ok(held)
    }

    /// Charges `bytes` to `held`, a reservation on the operator's budget ([`Self::reserve`]).
    pub fn charge(
        &self,
        held: &mut Reservation<&'f Budget>,
        bytes: usize,
    ) -> Result<(), BudgetExceeded> {
        match self.record {
            true => held.charge(bytes),
            false => held.charge_unrecorded(bytes),
        }
    }

    /// Room for `capacity` items on the operator's budget, charged before it is allocated.
    pub fn vec_with_capacity<T>(
        &self,
        capacity: usize,
    ) -> Result<ChargedVec<T, &'f Budget>, BudgetExceeded> {
        match self.record {
            true => ChargedVec::with_capacity(self.operator, capacity),
            false => ChargedVec::with_capacity_unrecorded(self.operator, capacity),
        }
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

/// `hook` called with each part's index once it has run in a forced order
/// ([`force_order`]), on this thread; `None` ends it. For tests, as [`force_order`].
#[cfg(any(test, feature = "forced-order"))]
pub fn after_forced_part(hook: Option<Box<dyn Fn(usize)>>) {
    order::after_each(hook);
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

    /// A test's hook after each part run in a forced order, given the part's index.
    #[cfg(any(test, feature = "forced-order"))]
    pub(super) type Hook = Box<dyn Fn(usize)>;

    #[cfg(any(test, feature = "forced-order"))]
    thread_local! {
        static AFTER: std::cell::RefCell<Option<Hook>> = const {
            std::cell::RefCell::new(None)
        };
    }

    #[cfg(any(test, feature = "forced-order"))]
    pub(super) fn after_each(hook: Option<Hook>) {
        AFTER.with(|after| *after.borrow_mut() = hook);
    }

    /// The test's hook after part `index` ran in a forced order, if it set one.
    #[cfg(any(test, feature = "forced-order"))]
    pub(super) fn after(index: usize) {
        AFTER.with(|after| {
            if let Some(hook) = &*after.borrow() {
                hook(index);
            }
        });
    }

    #[cfg(not(any(test, feature = "forced-order")))]
    #[inline(always)]
    pub(super) fn after(_: usize) {}
}

#[cfg(test)]
#[path = "parts_tests.rs"]
mod tests;
