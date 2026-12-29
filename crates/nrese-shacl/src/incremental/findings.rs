//! When two results are the same finding, in two states and two compilations of the shapes.

use std::cmp::Ordering;
use std::sync::Arc;

use nrese_engine::TermId;
use nrese_exec::Reservation;
use nrese_rdf::Term;
use nrese_sparql::{QueryEvaluationError, Resources};

use super::CHECK_EVERY;
use crate::model::{Shape, Shapes};
use crate::validate::{RawResult, ResultTerm};

/// `results` with one witness for each finding ([`Key`]: SHACL 1.0 §2.1.3 makes a shape's
/// focus nodes a set, so a result reached from two targets is one), in raw result order.
pub(super) fn unique(
    mut results: Vec<RawResult>,
    shapes: &Shapes,
    resources: &Resources,
) -> Result<Vec<RawResult>, QueryEvaluationError> {
    fn order(a: &RawResult, b: &RawResult, shapes: &Shapes) -> Ordering {
        Key { result: a, shapes }.order(&Key { result: b, shapes })
    }
    resources.check()?;
    results.sort_unstable_by(|a, b| order(a, b, shapes));
    resources.check()?;
    results.dedup_by(|a, b| order(a, b, shapes).is_eq());
    results.sort_unstable();
    resources.check()?;
    Ok(results)
}

/// A message in effect, borrowed, as it is compared: a stored one by id, before any a query
/// computed, which compare by their term (a message is a literal: it holds no blank node, so
/// its term is its comparison form).
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum MessageKey<'r> {
    Stored(TermId),
    Computed(&'r Term),
}

/// A result as the same finding in any compilation of the shapes ([`validate_shapes_change`](super::validate_shapes_change)):
/// borrowed, so comparing copies nothing.
struct Key<'r> {
    result: &'r RawResult,
    shapes: &'r Shapes,
}

impl<'r> Key<'r> {
    fn shape(&self) -> &'r Shape {
        &self.shapes.shapes[self.result.shape]
    }

    /// The messages in effect: the result's own, else its shape's (stored ones), in the
    /// order [`ResultTerm`] compares them.
    fn messages(&self) -> impl Iterator<Item = MessageKey<'r>> {
        let (own, shape) = match &self.result.messages {
            Some(own) => (own.as_slice(), &[][..]),
            None => (&[][..], self.shape().messages.as_slice()),
        };
        own.iter()
            .map(|message| match message {
                ResultTerm::Stored(id) => MessageKey::Stored(*id),
                ResultTerm::Computed(computed) => MessageKey::Computed(&computed.term),
            })
            .chain(shape.iter().map(|&id| MessageKey::Stored(id)))
    }

    fn order(&self, other: &Self) -> Ordering {
        let (a, b) = (self.result, other.result);
        a.focus
            .cmp(&b.focus)
            .then_with(|| a.component.cmp(&b.component))
            .then_with(|| self.shape().node.cmp(&other.shape().node))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.value.cmp(&b.value))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| self.shape().severity.cmp(&other.shape().severity))
            .then_with(|| self.messages().cmp(other.messages()))
    }
}

/// The results of `later` (validated against `shapes_after`) that no result of `earlier`
/// (against `shapes_before`) is the same finding as ([`Key`]); the others are freed. The
/// earlier keys' storage is charged before it is filled; `resources` is checked every
/// [`CHECK_EVERY`] keys. A refusal or a cancellation is the outcome.
pub(super) fn introduced(
    earlier: &[RawResult],
    shapes_before: &Shapes,
    mut later: Vec<RawResult>,
    shapes_after: &Shapes,
    resources: &Resources,
) -> Result<Vec<RawResult>, QueryEvaluationError> {
    let mut held = Reservation::new(Arc::new(resources.memory.part()));
    held.charge(earlier.len() * std::mem::size_of::<Key<'_>>())?;
    let mut keys: Vec<Key<'_>> = Vec::with_capacity(earlier.len());
    for (i, result) in earlier.iter().enumerate() {
        if i % CHECK_EVERY == 0 {
            resources.check()?;
        }
        keys.push(Key {
            result,
            shapes: shapes_before,
        });
    }
    resources.check()?;
    keys.sort_unstable_by(Key::order);
    resources.check()?;
    // In place: the later results kept stay where they are, the others are freed.
    let mut checked = 0;
    let mut stop = None;
    later.retain(|result| {
        if stop.is_some() {
            return false;
        }
        if checked % CHECK_EVERY == 0
            && let Err(error) = resources.check()
        {
            stop = Some(error);
            return false;
        }
        checked += 1;
        let key = Key {
            result,
            shapes: shapes_after,
        };
        keys.binary_search_by(|earlier| earlier.order(&key))
            .is_err()
    });
    // The keys go before their charge.
    drop(keys);
    drop(held);
    match stop {
        Some(stop) => Err(stop),
        None => Ok(later),
    }
}
