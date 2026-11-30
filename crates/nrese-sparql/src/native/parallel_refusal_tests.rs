//! Parallel operators under a per-query memory limit. Spec (`docs/limits.md`, "Memory and
//! stopping"): parallel scheduling never causes a refusal: a query is refused only where it
//! would also be refused with its parallel parts run one at a time.
//!
//! Each test finds, through the public evaluator, the least limit under which a query answers
//! on a pool of one worker, and on a pool of eight trial after trial, and holds the second to
//! the first. A pool of one runs a parallel operator's parts one after another, in order.

use super::pass_fallback_tests::{grouped, options, repeated, snapshot};
use super::*;
use nrese_sparql_syntax::SparqlParser;

/// Whether `query` answers under `limit` bytes on `pool` (false where its memory limit
/// refuses it).
fn answers(snapshot: &Snapshot, query: &Query, limit: usize, pool: &rayon::ThreadPool) -> bool {
    let refused = |error: QueryEvaluationError| match error {
        QueryEvaluationError::MemoryLimit(_) => false,
        other => panic!("at {limit}: {other:?}"),
    };
    pool.install(
        || match crate::evaluate_query(snapshot, query, &options(Some(limit))) {
            Ok(crate::QueryResults::Solutions(rows)) => rows
                .into_iter()
                .try_for_each(|row| row.map(drop))
                .map_or_else(refused, |()| true),
            Ok(_) => panic!("not solutions"),
            Err(error) => refused(error),
        },
    )
}

/// The least limit, to the byte, under which `query` answers on `pool` in each of three runs,
/// from a bracket whose lower end is refused and whose upper end answers.
fn least_answering(
    snapshot: &Snapshot,
    query: &Query,
    pool: &rayon::ThreadPool,
    (mut refused, mut fits): (usize, usize),
) -> usize {
    let always = |limit| (0..3).all(|_| answers(snapshot, query, limit, pool));
    assert!(
        !answers(snapshot, query, refused, pool),
        "refused at {refused}"
    );
    assert!(always(fits), "answers at {fits}");
    while fits - refused > 1 {
        let mid = refused + (fits - refused) / 2;
        if always(mid) {
            fits = mid;
        } else {
            refused = mid;
        }
    }
    fits
}

fn pool(threads: usize) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .expect("a pool")
}

/// Spec: see the module. `AVG(?v * 2)` over [`repeated`] (20,480 rows in 4,096 groups) is
/// aggregated in three parallel parts of groups ([`Context::aggregate_groups`]) where its
/// one pass doesn't fit. On eight workers, in each of 10 trials, the least limit under which
/// it answers is at most the one under which one worker answers.
#[test]
fn grouped_parts_on_many_workers_are_refused_only_where_one_worker_is() {
    let snapshot = snapshot();
    let text = grouped(&repeated(), "(AVG(?v * 2) AS ?t)");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let bracket = (200_000, 6_000_000);
    let one = least_answering(&snapshot, &query, &pool(1), bracket);
    let many = pool(8);
    let above: Vec<usize> = (0..10)
        .map(|_| least_answering(&snapshot, &query, &many, bracket))
        .filter(|&figure| figure > one)
        .collect();
    assert!(
        above.is_empty(),
        "one worker answers from {one} bytes; eight needed {above:?}"
    );
}
