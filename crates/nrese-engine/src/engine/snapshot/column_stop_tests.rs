//! A column read asks its query's stop as it decodes and as it merges two stacks: stopped, it
//! gives no columns and holds nothing.

use nrese_exec::{Budget, NEVER_CANCELLED, POLL_UNITS, PartStop};
use nrese_rdf::NamedNode;

use crate::quad::{Permutation, QuadPattern};
use crate::witness::{self, Site};
use crate::{EncodedTriple, Engine, EngineConfig, ReadModel, TermId};

/// Spec: a column read asks its stop at least once per `POLL_UNITS` rows it decodes or merges,
/// and a stopped read answers the stop, never the columns so far.
///
/// - Input: 5 x `POLL_UNITS` statements asserted and as many inferred, read whole; a stop set
///   after the first row decoded, inside a later piece, inside the second stack's, and after
///   the first row the merge writes.
/// - Expected: [`PartStop::Cancelled`] with at most `POLL_UNITS` rows decoded or merged after
///   the stop was set, and nothing left charged; never stopped, every row.
#[test]
fn a_stopped_column_read_ends_within_a_piece() {
    let piece = u64::from(POLL_UNITS);
    let stack = 5 * piece;
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    let ids: Vec<TermId> = (0..2 * stack)
        .map(|n| tx.intern(NamedNode::new_unchecked(format!("urn:{n}")).as_ref().into()))
        .collect();
    for (n, &id) in ids.iter().enumerate() {
        let triple = EncodedTriple::new(id, ids[0], ids[1]);
        assert!(match n % 2 {
            0 => tx.insert_encoded(triple.in_default_graph()),
            _ => tx.insert_inferred(triple),
        });
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let budget = Budget::unlimited();
    // The rows of the answer, and the rows decoded and merged for it.
    let read = |model, set_after: Option<u64>| {
        let before = witness::get(Site::ColumnRows);
        let done = || witness::get(Site::ColumnRows) - before;
        let set = || set_after.is_some_and(|rows| done() >= rows);
        let stop: &(dyn Fn() -> bool + Sync) = match set_after {
            Some(_) => &set,
            None => NEVER_CANCELLED,
        };
        let (all, order) = (QuadPattern::all(), Permutation::Spog);
        let answer = snapshot
            .scan_columns_in(model, &all, order, &[0, 1, 2, 3], &budget, stop)
            .map(|columns| columns.expect("one run a stack").columns()[0].len() as u64);
        assert_eq!(budget.used(), 0, "{model:?}, set after {set_after:?}");
        (answer, done())
    };
    let (one, both) = (ReadModel::Asserted, ReadModel::Materialised);
    assert_eq!(read(one, None), (Ok(stack), stack));
    assert_eq!(read(both, None), (Ok(2 * stack), 4 * stack));
    for (model, set_after) in [
        (one, 1),
        (one, 2 * piece + 1),
        (both, stack + 1),
        (both, 2 * stack + 1),
    ] {
        let (answer, done) = read(model, Some(set_after));
        assert_eq!(
            answer,
            Err(PartStop::Cancelled),
            "{model:?}, set after {set_after}"
        );
        assert!(
            done - set_after <= piece,
            "{model:?}, set after {set_after}: {} rows more",
            done - set_after
        );
    }
}
