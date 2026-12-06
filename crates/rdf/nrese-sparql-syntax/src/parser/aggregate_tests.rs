//! What a query's aggregates are charged: the index of their hashes is built as the list
//! outgrows the scan, charged for the entries it is built with.

use std::sync::Mutex;

use super::*;

/// A charge that grants every take and keeps their sizes.
#[derive(Debug, Default)]
struct Takes(Mutex<Vec<usize>>);

impl Charge for Takes {
    fn take(&self, bytes: usize) -> Result<(), Refused> {
        self.0.lock().expect("takes").push(bytes);
        Ok(())
    }

    fn release(&self, _: usize) {}
}

/// The sizes taken by a charged parse of a query with `n` distinct aggregates, sorted.
fn takes(n: usize) -> Vec<usize> {
    let condition: Vec<String> = (0..n).map(|i| format!("COUNT(?f{i}) > 0")).collect();
    let text = format!(
        "SELECT ?u WHERE {{ ?u <urn:p> ?f }} GROUP BY ?u HAVING ({})",
        condition.join(" && ")
    );
    let charge = Arc::new(Takes::default());
    SparqlParser::charged(Arc::clone(&charge) as _)
        .parse_query(&text)
        .expect("parses");
    let mut taken = charge.0.lock().expect("takes").clone();
    taken.sort_unstable();
    taken
}

/// What `parser.room` charges for a table of `entries` index entries, as a parse takes it.
fn room(entries: usize) -> usize {
    let entry = size_of::<(u64, smallvec::SmallVec<[usize; 1]>)>();
    // `Parser::charge` takes twice the bytes it is given.
    2 * entries * 3 * (entry + 1)
}

/// Up to [`SCANNED`] distinct aggregates, no index is charged; the aggregate past them builds
/// the index, charged for the entries it is built with, [`SCANNED`] and that one, and not for
/// a table of [`SCANNED`] grown to twice its size; once.
#[test]
fn the_index_is_charged_for_the_aggregates_it_is_built_with() {
    let (scanned, built) = (takes(SCANNED), takes(SCANNED + 1));
    for size in [room(SCANNED + 1), room(2 * SCANNED)] {
        assert!(
            !scanned.contains(&size),
            "{SCANNED} aggregates charged {size}: {scanned:?}"
        );
    }
    assert_eq!(
        built
            .iter()
            .filter(|&&size| size == room(SCANNED + 1))
            .count(),
        1,
        "the index of {} charged {} not once: {built:?}",
        SCANNED + 1,
        room(SCANNED + 1)
    );
    assert!(
        !built.contains(&room(2 * SCANNED)),
        "the index of {} charged as {}: {built:?}",
        SCANNED + 1,
        2 * SCANNED
    );
}

/// `COUNT(?f{i})`.
fn count(i: usize) -> AggregateExpression {
    AggregateExpression::FunctionCall {
        name: crate::algebra::AggregateFunction::Count,
        expr: crate::algebra::Expression::Variable(Variable::new_unchecked(format!("f{i}"))),
        distinct: false,
    }
}

/// An aggregate added to an indexed list is the one an aggregate is compared with first,
/// before any hash, so a repeat of it costs one comparison: the aggregate that makes the list
/// outgrow the scan, and each one added after it.
#[test]
fn an_aggregate_added_to_an_indexed_list_is_compared_first() {
    let mut aggregates = Aggregates::default();
    for i in 0..SCANNED {
        let variable = Variable::new_unchecked(format!("a{i}"));
        aggregates.list.push((variable, count(i)));
    }
    let hashes: Vec<u64> = (0..=SCANNED as u64).collect();
    let built = Variable::new_unchecked("built");
    aggregates.add_indexing(&hashes, built.clone(), count(SCANNED), SCANNED + 1);
    assert_eq!(aggregates.again(&count(SCANNED)), Some(&built));
    let next = Variable::new_unchecked("next");
    aggregates.add(u64::MAX, next.clone(), count(SCANNED + 1), 0);
    assert_eq!(aggregates.again(&count(SCANNED + 1)), Some(&next));
    assert_eq!(aggregates.again(&count(0)), None);
}
