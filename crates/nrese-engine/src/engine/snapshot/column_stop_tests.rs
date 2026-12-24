//! A column read asks its query's stop as it decodes and as it merges two stacks: stopped, it
//! gives no columns and holds nothing.

use nrese_exec::{Budget, ChargedVec, NEVER_CANCELLED, POLL_UNITS, PartStop};
use nrese_rdf::NamedNode;

use crate::quad::{Permutation, QuadPattern};
use crate::witness::{self, Site};
use crate::{EncodedTriple, Engine, EngineConfig, ReadModel, Snapshot, TermId};

/// Spec: a column read asks its stop at least once per `POLL_UNITS` rows it decodes or merges,
/// and a stopped read answers the stop, never the columns so far.
///
/// - Input: 5 x `POLL_UNITS` statements asserted and as many inferred, read whole; a stop set
///   after the first row decoded, inside a later piece, and inside the last one. Then a store
///   without statements, read already stopped and never stopped. Both stacks, which are merged
///   as they are decoded: a stop set after the first row, and far into the merge; with the
///   asserted statements all before the inferred ones, there and among the rows that are left
///   of the second stack alone. Every read with a stop set also as a range of the subjects.
/// - Expected: [`PartStop::Cancelled`] with at most `POLL_UNITS` rows decoded or merged after
///   the stop was set, and nothing left charged. Set inside the last piece, or never, every
///   row. Of the empty store the stop, and no row.
#[test]
fn a_stopped_column_read_ends_within_a_piece() {
    let piece = u64::from(POLL_UNITS);
    let stack = 5 * piece;
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let empty = engine.snapshot();
    // `2 * stack` statements, asserted where `asserted` says so of their place in the order.
    let store = |asserted: &dyn Fn(u64) -> bool| {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let ids: Vec<TermId> = (0..2 * stack)
            .map(|n| tx.intern(NamedNode::new_unchecked(format!("urn:{n}")).as_ref().into()))
            .collect();
        for (n, &id) in (0..).zip(&ids) {
            let triple = EncodedTriple::new(id, ids[0], ids[1]);
            assert!(match asserted(n) {
                true => tx.insert_encoded(triple.in_default_graph()),
                false => tx.insert_inferred(triple),
            });
        }
        tx.commit().unwrap();
        engine.snapshot()
    };
    let snapshot = store(&|n| n.is_multiple_of(2));
    let one_after_the_other = store(&|n| n < stack);
    let budget = Budget::unlimited();
    // The rows of the answer, the rows decoded and merged for it, and what stays charged.
    let read_as = |ranged, snapshot: &Snapshot, model, set_after: Option<u64>| {
        let before = witness::get(Site::ColumnRows);
        let done = || witness::get(Site::ColumnRows) - before;
        let set = || set_after.is_some_and(|rows| done() >= rows);
        let stop: &(dyn Fn() -> bool + Sync) = match set_after {
            Some(_) => &set,
            None => NEVER_CANCELLED,
        };
        let (all, order) = (QuadPattern::all(), Permutation::Spog);
        let whole = [0, 1, 2, 3];
        let answer = if ranged {
            let (low, high) = TermId::kind_range(crate::TermKind::Iri);
            let mut table = whole.map(|_| ChargedVec::new(&budget));
            let written = snapshot.scan_range_columns_into(
                model,
                &all,
                order,
                low,
                high,
                &whole,
                |rows| table.iter_mut().map(|column| column.room(rows)).collect(),
                stop,
            );
            written.map(|written| {
                assert!(written, "one run a stack");
                table[0].len() as u64
            })
        } else {
            snapshot
                .scan_columns_in(model, &all, order, &whole, 0..usize::MAX, &budget, stop)
                .map(|columns| columns.expect("one run a stack").columns()[0].len() as u64)
        };
        (answer, done(), budget.used())
    };
    let read = |snapshot: &Snapshot, model, set_after| read_as(false, snapshot, model, set_after);
    let (one, both) = (ReadModel::Asserted, ReadModel::Materialised);
    let cancelled = Err(PartStop::Cancelled);
    assert_eq!(read(&empty, both, Some(0)), (cancelled, 0, 0));
    assert_eq!(read(&empty, both, None), (Ok(0), 0, 0));
    assert_eq!(read(&snapshot, one, None), (Ok(stack), stack, 0));
    // Decoded once and merged once, but for the last row, which is left alone.
    let all = (Ok(2 * stack), 4 * stack - 1, 0);
    assert_eq!(read(&snapshot, both, None), all);
    let last_piece = Some(stack - piece + 1);
    assert_eq!(read(&snapshot, one, last_piece), (Ok(stack), stack, 0));
    // Of the first stack each row counts twice, decoded and merged; then the second's once.
    let left_alone = 2 * stack + 2 * piece + 1;
    for (snapshot, model, set_after) in [
        (&snapshot, one, 1),
        (&snapshot, one, 2 * piece + 1),
        (&snapshot, both, 1),
        (&snapshot, both, 3 * stack + 1),
        (&one_after_the_other, both, stack + 1),
        (&one_after_the_other, both, left_alone),
    ] {
        for ranged in [false, true] {
            let case = format!("{model:?}, ranged {ranged}, set after {set_after}");
            let (answer, done, held) = read_as(ranged, snapshot, model, Some(set_after));
            assert_eq!(answer, cancelled, "{case}");
            assert_eq!(held, 0, "{case}");
            let more = done - set_after;
            assert!(more <= piece, "{case}: {more} rows more");
        }
    }
}
