//! The number module (docs/design/owl2-dl.md#number-reasoning-layers): class sizes the
//! axioms fix, reasoned about by arithmetic before any search. The pigeonhole cases (W3C
//! DL-906, 907, 910: integer multiplication through a nominal and functional properties)
//! are hard for merges, which are resolution, and trivial for counting.
//!
//! The layers, each with the trust its type carries:
//! 1. [`problem`]: the ontology as a [`problem::NumberProblem`], within a fragment; what
//!    lies outside is kept, with the reason.
//! 2. [`closure`]: the sizes and edge counts the problem fixes, or a [`Refutation`]. Sound
//!    for any problem: its axioms are a subset of the ontology's.
//! 3. [`candidate`]: a compressed model built from the counts, untrusted.
//! 4. [`validate`]: an independent check of a candidate against the ontology's axioms,
//!    the only way to [`Validated`] and so to "consistent".
//!
//! Anything else (a problem outside the fragment, no candidate, a candidate the validator
//! declines) answers nothing: the search decides.

pub mod candidate;
pub mod closure;
mod edges;
pub mod problem;
pub mod validate;

pub use closure::Refutation;
use nrese_exec::Stop;
use nrese_owl::{Ontology, Poll};
pub use validate::Validated;

/// Whether the counts the axioms fix refute `ontology` (layers 1 and 2), each axiom,
/// fact and equation read a unit of `poll`'s ([`nrese_exec::POLL_UNITS`]'s rule).
pub fn refute(ontology: &Ontology, poll: &mut Poll<'_>) -> Result<Option<Refutation>, Stop> {
    let p = problem::extract_within(ontology, poll)?;
    Ok(closure::close_within(&p, poll)?.err())
}

/// A model of `ontology` from its counts, checked (layers 1 to 4); `None` where the module
/// can't show one.
pub fn model(ontology: &Ontology) -> Option<Validated> {
    model_within(ontology, &mut Poll::unstopped()).expect("never stops")
}

/// [`model`], each layer's work a unit of `poll`'s ([`nrese_exec::POLL_UNITS`]'s rule).
pub fn model_within(ontology: &Ontology, poll: &mut Poll<'_>) -> Result<Option<Validated>, Stop> {
    let p = problem::extract_within(ontology, poll)?;
    if !p.complete() {
        return Ok(None);
    }
    let Ok(counts) = closure::close_within(&p, poll)? else {
        return Ok(None);
    };
    let Some(candidate) = candidate::construct_within(&p, &counts, poll)? else {
        return Ok(None);
    };
    Ok(validate::validate_within(ontology, &candidate, poll)?.ok())
}

/// A poll for a walk that ends with `None` or a refusal: a stop ends it so, and is kept
/// for [`Ticks::end`] to give back.
pub(crate) struct Ticks<'p, 's> {
    poll: &'p mut Poll<'s>,
    stopped: Option<Stop>,
}

impl<'p, 's> Ticks<'p, 's> {
    pub(crate) fn new(poll: &'p mut Poll<'s>) -> Self {
        Self {
            poll,
            stopped: None,
        }
    }

    /// [`Poll::tick`]; `None` once stopped.
    pub(crate) fn tick(&mut self, units: usize) -> Option<()> {
        let r = self.poll.tick(units);
        self.kept(r)
    }

    /// [`Poll::sort`]; `None` once stopped.
    pub(crate) fn sort<T: Ord + Copy>(&mut self, items: &mut Vec<T>) -> Option<()> {
        let r = self.poll.sort(items);
        self.kept(r)
    }

    fn kept(&mut self, r: Result<(), Stop>) -> Option<()> {
        r.map_err(|stop| self.stopped = Some(stop)).ok()
    }

    /// `value`, or the stop that ended the walk.
    pub(crate) fn end<T>(self, value: T) -> Result<T, Stop> {
        self.stopped.map_or(Ok(value), Err)
    }
}
