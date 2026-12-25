//! A task's stop, polled by the work the walks over expressions do ([`Poll`]).
//!
//! A unit is an expression visited or an element cloned, hashed or sorted (an operand of
//! an intersection, a member of an enumeration), so a wide expression is as many units as
//! it has operands, not one. The task's stop is polled every [`nrese_exec::POLL_UNITS`]
//! units.

use nrese_exec::{Stop, StopCheck, Ticker};

/// A task's stop condition: true once it should stop.
struct Check<'s>(&'s dyn Fn() -> bool);

impl StopCheck for Check<'_> {
    fn check(&self) -> Result<(), Stop> {
        match (self.0)() {
            true => Err(Stop::Cancelled),
            false => Ok(()),
        }
    }
}

/// The units of work a task has done, its stop polled every
/// [`nrese_exec::POLL_UNITS`] of them; what may lie between two polls is the rule stated
/// there.
pub struct Poll<'s> {
    ticker: Ticker<Check<'s>>,
    units: u64,
}

impl<'s> Poll<'s> {
    /// A poll of `stop`, checked at once.
    pub fn new(stop: &'s dyn Fn() -> bool) -> Result<Self, Stop> {
        Ok(Self {
            ticker: Ticker::new(Check(stop))?,
            units: 0,
        })
    }

    /// Counts `units` of work; [`Stop::Cancelled`] once the stop holds at a poll.
    #[inline]
    pub fn tick(&mut self, units: usize) -> Result<(), Stop> {
        let units = u32::try_from(units).unwrap_or(u32::MAX);
        self.units = self.units.saturating_add(u64::from(units));
        self.ticker.tick(units)
    }

    pub(crate) fn check(&self) -> Result<(), Stop> {
        self.ticker.check()
    }

    /// A poll of a task that nothing stops.
    pub fn unstopped() -> Poll<'static> {
        static NEVER: fn() -> bool = || false;
        Poll::new(&NEVER).expect("never stops")
    }

    /// The units counted so far.
    pub fn units(&self) -> u64 {
        self.units
    }

    /// Each of `from` made into `out` by `make`, a chunk of at most
    /// [`nrese_exec::POLL_UNITS`] at a time, each counted before it is made: a stop ends it
    /// before the next chunk.
    pub fn extend<T: Copy, U>(
        &mut self,
        out: &mut Vec<U>,
        from: &[T],
        make: impl FnMut(T) -> U,
    ) -> Result<(), Stop> {
        let mut make = make;
        out.reserve(from.len());
        for part in from.chunks(CHUNK) {
            self.tick(part.len())?;
            out.extend(part.iter().map(|&x| make(x)));
        }
        Ok(())
    }

    /// A copy of `from` (as `to_vec`, its capacity its length), a chunk of at most
    /// [`nrese_exec::POLL_UNITS`] elements at a time, each counted before it is copied.
    pub fn cloned<T: Clone>(&mut self, from: &[T]) -> Result<Vec<T>, Stop> {
        let mut out = Vec::with_capacity(from.len());
        for part in from.chunks(CHUNK) {
            self.tick(part.len())?;
            out.extend_from_slice(part);
        }
        Ok(out)
    }

    /// `items` collected, each a unit counted before it is taken: a stop ends it at a poll.
    pub fn collect<T, C: Default + Extend<T>>(
        &mut self,
        items: impl IntoIterator<Item = T>,
    ) -> Result<C, Stop> {
        let mut out = C::default();
        for item in items {
            self.tick(1)?;
            out.extend(std::iter::once(item));
        }
        Ok(out)
    }

    /// `items` sorted, its work counted as it goes: runs of 256 sorted one at a time, each
    /// counted at its comparisons, then merged a pass at a time, each element a merge moves
    /// a unit, so the stop is polled within [`nrese_exec::POLL_UNITS`] units however long
    /// `items` is. A stop ends it at once, `items` then in no order. Already in order (an
    /// interned list's operands are), it is one pass, a unit an element.
    pub fn sort<T: Ord + Copy>(&mut self, items: &mut Vec<T>) -> Result<(), Stop> {
        // The order checked first, each comparison a unit, counted a chunk at a time and the
        // rest when it ends, so a list of any length counts every comparison.
        let (mut at, mut compared) = (1, 0);
        while at < items.len() && items[at - 1] <= items[at] {
            compared += 1;
            if compared == CHUNK {
                self.tick(compared)?;
                compared = 0;
            }
            at += 1;
        }
        self.tick(compared)?;
        if at >= items.len() {
            return Ok(());
        }
        for run in items.chunks_mut(RUN) {
            self.tick(run.len() * RUN.ilog2() as usize)?;
            run.sort_unstable();
        }
        // One run is sorted in place: no merge, and nothing allocated.
        if items.len() <= RUN {
            return Ok(());
        }
        let mut from = std::mem::take(items);
        let mut to = Vec::with_capacity(from.len());
        let mut width = RUN;
        let mut moved = 0;
        let mut merged = Ok(());
        'passes: while width < from.len() {
            to.clear();
            for start in (0..from.len()).step_by(2 * width) {
                let mid = (start + width).min(from.len());
                let end = (start + 2 * width).min(from.len());
                let (mut i, mut j) = (start, mid);
                while i < mid || j < end {
                    if moved == CHUNK {
                        merged = self.tick(moved);
                        if merged.is_err() {
                            break 'passes;
                        }
                        moved = 0;
                    }
                    if j == end || (i < mid && from[i] <= from[j]) {
                        to.push(from[i]);
                        i += 1;
                    } else {
                        to.push(from[j]);
                        j += 1;
                    }
                    moved += 1;
                }
            }
            std::mem::swap(&mut from, &mut to);
            width *= 2;
        }
        *items = from;
        merged?;
        self.tick(moved)
    }

    /// `items` sorted ([`Self::sort`]) and deduplicated, each duplicate dropped a unit.
    pub fn canonical<T: Ord + Copy>(&mut self, items: &mut Vec<T>) -> Result<(), Stop> {
        self.sort(items)?;
        let (mut kept, mut at) = (0, 0);
        while at < items.len() {
            if at % CHUNK == 0 {
                self.tick(CHUNK.min(items.len() - at))?;
            }
            if kept == 0 || items[at] != items[kept - 1] {
                items[kept] = items[at];
                kept += 1;
            }
            at += 1;
        }
        items.truncate(kept);
        Ok(())
    }
}

/// The most units of work a chunk of bulk work counts at once.
const CHUNK: usize = nrese_exec::POLL_UNITS as usize;

/// The length of the runs [`Poll::sort`] sorts on their own, few enough that a run's
/// comparisons stay within a chunk.
const RUN: usize = 256;

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::{CHUNK, Poll, Stop};

    /// A list already in order counts each comparison, at the chunk's length too, so
    /// consecutive sorted lists of that length reach a poll.
    ///
    /// - Input: eight sorted lists of 4,095, 4,096, 4,097 and 8,192 elements; then sorted
    ///   lists of 4,096 under a stop that holds from its second poll on.
    /// - Expected: `len - 1` units a list; the stop ends the second list.
    #[test]
    fn sorted_lists_at_the_chunk_count_their_comparisons() {
        for len in [CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK] {
            let mut poll = Poll::unstopped();
            for _ in 0..8 {
                let mut items: Vec<u32> = (0..len as u32).collect();
                poll.sort(&mut items).expect("never stops");
            }
            assert_eq!(poll.units(), 8 * (len as u64 - 1), "lists of {len}");
        }
        let polls = Cell::new(0);
        let stop = || {
            polls.set(polls.get() + 1);
            polls.get() > 1
        };
        let mut poll = Poll::new(&stop).expect("the first poll passes");
        let mut sorted = 0;
        let ended = (0..8).try_for_each(|_| {
            let mut items: Vec<u32> = (0..CHUNK as u32).collect();
            poll.sort(&mut items)?;
            sorted += 1;
            Ok(())
        });
        assert_eq!(ended, Err(Stop::Cancelled));
        assert_eq!(sorted, 1, "the stop ends the second list");
    }
}
