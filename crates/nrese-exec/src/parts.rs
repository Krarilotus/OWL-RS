//! Parts of a parallel operator that charge the query's memory budget: the one way such an
//! operator runs them ([`Parts`]).
//!
//! Inside parallel parts, a charge is judged against what the siblings hold at that moment,
//! so a refusal there can follow the schedule. Here a query is refused only where its parts,
//! run one at a time in index order, are refused:
//! - the parts run in parallel;
//! - on a refusal by the query's own limit inside them, everything they made is let go (their
//!   outputs, with the charges they hold, and the rows they counted), and the parts run again
//!   one at a time, in index order, on the calling thread; that run's verdict is final;
//! - cancellation wins; a refusal by a level shared between queries (the server's) is final.
//!
//! A part reads nothing of the pool it runs on: its boundaries and the share it takes of a
//! grant's or a cache's spare ([`PartRun::shares`]) come from the operator's input. So the
//! run one at a time is the run on one worker.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use crate::BudgetExceeded;

/// Why a part, or its operator, ended without its output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartStop {
    Refused(BudgetExceeded),
    Cancelled,
}

impl From<BudgetExceeded> for PartStop {
    fn from(refused: BudgetExceeded) -> Self {
        Self::Refused(refused)
    }
}

/// A parallel operator's parts: `count` of them, cut from its input.
pub struct Parts<'c> {
    count: usize,
    cancelled: &'c (dyn Fn() -> bool + Sync),
    /// The rows the parts counted ([`PartRun::count_rows`]), of the run under way.
    rows: AtomicUsize,
}

/// What one part sees of its operator while it runs.
pub struct PartRun<'p> {
    index: usize,
    shares: usize,
    rows: &'p AtomicUsize,
    /// What this part added to `rows`.
    counted: Cell<usize>,
}

impl PartRun<'_> {
    /// Its place among the parts, from 0.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The most parts live at once: what a part's grant or cache divides its budget's
    /// spare by ([`crate::Grant::with_workers`]). The number of parts, whatever the pool.
    pub fn shares(&self) -> usize {
        self.shares
    }

    /// Adds `rows` to the operator's count; the count then.
    pub fn count_rows(&self, rows: usize) -> usize {
        self.counted.set(self.counted.get() + rows);
        self.rows.fetch_add(rows, Ordering::Relaxed) + rows
    }
}

impl<'c> Parts<'c> {
    /// `count` parts, stopped once `cancelled` says so.
    pub fn new(count: usize, cancelled: &'c (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            count,
            cancelled,
            rows: AtomicUsize::new(0),
        }
    }

    /// The rows the parts counted: once [`Self::run`] answered, those of the run it kept.
    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::Relaxed)
    }

    /// Every part's output, in index order. A part's output holds its charges, released when
    /// it drops; a part that stops has let go of what it charged.
    pub fn run<T: Send>(
        &self,
        part: impl Fn(&PartRun<'_>) -> Result<T, PartStop> + Sync,
    ) -> Result<Vec<T>, PartStop> {
        let attempt = |index: usize| {
            let run = PartRun {
                index,
                shares: self.count,
                rows: &self.rows,
                counted: Cell::new(0),
            };
            let out = if (self.cancelled)() {
                Err(PartStop::Cancelled)
            } else {
                part(&run)
            };
            (out, run.counted.get())
        };
        let first: Vec<(Result<T, PartStop>, usize)> = match order::forced(self.count) {
            Some(order) => {
                let mut slots: Vec<Option<_>> = (0..self.count).map(|_| None).collect();
                for index in order {
                    slots[index] = Some(attempt(index));
                }
                slots
                    .into_iter()
                    .map(|slot| slot.expect("every part"))
                    .collect()
            }
            None => (0..self.count).into_par_iter().map(attempt).collect(),
        };
        let counted: usize = first.iter().map(|(_, rows)| rows).sum();
        let (mut cancelled, mut shared, mut own) = (false, None, false);
        for (out, _) in &first {
            match out {
                Ok(_) => {}
                Err(PartStop::Cancelled) => cancelled = true,
                Err(PartStop::Refused(refused)) if refused.shared => {
                    shared = shared.or(Some(*refused));
                }
                Err(PartStop::Refused(_)) => own = true,
            }
        }
        // Cancellation wins; then a shared level's refusal is final.
        let stop = if cancelled {
            Some(PartStop::Cancelled)
        } else {
            shared.map(PartStop::Refused)
        };
        if stop.is_none() && !own {
            return first.into_iter().map(|(out, _)| out).collect();
        }
        // Let go of everything the parts made, then of the rows they counted.
        drop(first);
        self.rows.fetch_sub(counted, Ordering::Relaxed);
        if let Some(stop) = stop {
            return Err(stop);
        }
        // One at a time, in index order, on this thread: the verdict of one worker.
        let mut kept = Vec::with_capacity(self.count);
        for index in 0..self.count {
            match attempt(index) {
                (Ok(out), _) => kept.push(out),
                (Err(stop), _) => {
                    drop(kept);
                    self.rows.store(0, Ordering::Relaxed);
                    return Err(stop);
                }
            }
        }
        Ok(kept)
    }
}

/// The order a test runs the parallel phase's parts in, one after another on its thread.
mod order {
    #[cfg(test)]
    thread_local! {
        static FORCED: std::cell::RefCell<Option<Vec<usize>>> = const {
            std::cell::RefCell::new(None)
        };
    }

    /// The parallel phase of [`super::Parts::run`]s on this thread runs its parts in `order`.
    #[cfg(test)]
    pub(super) fn force(order: Option<Vec<usize>>) {
        FORCED.with(|forced| *forced.borrow_mut() = order);
    }

    /// The forced order of `count` parts, if a test set one.
    #[cfg(test)]
    pub(super) fn forced(count: usize) -> Option<Vec<usize>> {
        FORCED.with(|forced| {
            forced.borrow().clone().inspect(|order| {
                assert_eq!(order.len(), count, "a forced order names every part once");
            })
        })
    }

    #[cfg(not(test))]
    #[inline(always)]
    pub(super) fn forced(_: usize) -> Option<Vec<usize>> {
        None
    }
}

#[cfg(test)]
#[path = "parts_tests.rs"]
mod tests;
