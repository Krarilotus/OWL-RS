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
/// [`nrese_exec::POLL_UNITS`] of them.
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

    /// A poll of a task that nothing stops.
    pub fn unstopped() -> Poll<'static> {
        static NEVER: fn() -> bool = || false;
        Poll::new(&NEVER).expect("never stops")
    }

    /// The units counted so far.
    pub fn units(&self) -> u64 {
        self.units
    }
}
