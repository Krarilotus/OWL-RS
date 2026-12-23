//! A pattern is read a column at a time wherever one run of the index alone holds its matches
//! and deletes none of them, whatever later commits wrote elsewhere; its rows, their order
//! and its charge are those of the merge that reads it otherwise.

use super::join_order_tests::scan;
use super::*;
use nrese_engine::{EncodedTriple, Engine, EngineConfig, Transaction};
use nrese_rdf::NamedNode;

/// The matches of `?s p ?o` the first commit writes.
const N: usize = 1_000;

/// A statement of `<http://e/name>`s.
type Statement = (String, &'static str, String);

/// `sI p oI`.
fn numbered(i: usize) -> Statement {
    (format!("s{i}"), "p", format!("o{i}"))
}

/// The one statement of another predicate.
fn elsewhere() -> Statement {
    ("x".into(), "q", "y".into())
}

/// An engine whose first commit holds [`numbered`] `0..N`, asserted or `inferred`, and that
/// merges no runs: each later commit stays a run of the index.
fn loaded(inferred: bool) -> Engine {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        compaction: nrese_engine::CompactionPolicy {
            fanout: 0,
            ..nrese_engine::CompactionPolicy::default()
        },
        ..EngineConfig::default()
    })
    .unwrap();
    commit(&engine, inferred, (0..N).map(numbered), true);
    engine
}

/// Commits `statements`, inserted or (`insert` false) deleted.
fn commit(
    engine: &Engine,
    inferred: bool,
    statements: impl IntoIterator<Item = Statement>,
    insert: bool,
) {
    let mut tx = engine.transaction();
    let id = |tx: &Transaction<'_>, name: &str| {
        let iri = NamedNode::new_unchecked(format!("http://e/{name}"));
        tx.intern(iri.as_ref().into())
    };
    for (s, p, o) in statements {
        let triple = EncodedTriple::new(id(&tx, &s), id(&tx, p), id(&tx, &o));
        let changed = match (inferred, insert) {
            (false, true) => tx.insert_encoded(triple.in_default_graph()),
            (false, false) => tx.remove_encoded(triple.in_default_graph()),
            (true, true) => tx.insert_inferred(triple),
            (true, false) => tx.remove_inferred(triple),
        };
        assert!(changed, "{s} {p} {o}");
    }
    tx.commit().unwrap();
}

/// The rows of `?s p ?o` as they come, by subject number, and the column reads made for them.
/// Terms are numbered as they are first written, so the rows come in the order of `I`.
fn read(engine: &Engine) -> (Vec<String>, usize) {
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    let before = SCAN_READS.get();
    let pattern = scan(&ctx.snapshot, "?s p ?o");
    let Ok(solutions) = ctx.scan(&pattern, None) else {
        panic!("an unlimited read")
    };
    let rows = (0..solutions.table.len())
        .map(|row| {
            let term = |column| {
                let id = TermId::from_raw(solutions.table.get(row, column));
                ctx.snapshot.decode(id).unwrap()
            };
            format!("{} {}", term(0), term(1))
        })
        .collect();
    ctx.consumed(solutions);
    (rows, SCAN_READS.get() - before)
}

/// The rows [`read`] gives for the statements `sI p oI` of `numbers`.
fn rows(numbers: impl IntoIterator<Item = usize>) -> Vec<String> {
    numbers
        .into_iter()
        .map(|i| format!("<http://e/s{i}> <http://e/o{i}>"))
        .collect()
}

/// Spec: a commit that writes nothing a pattern matches leaves the pattern's read as it was.
///
/// - Input: 1,000 statements of `p`; then one of `q`; then that one deleted.
/// - Expected: after each commit the 1,000 rows of `?s p ?o`, read by column, asserted and
///   inferred alike.
#[test]
fn a_commit_outside_a_pattern_leaves_its_column_read() {
    for inferred in [false, true] {
        let engine = loaded(inferred);
        let mut found = vec![read(&engine)];
        for insert in [true, false] {
            commit(&engine, inferred, [elsewhere()], insert);
            found.push(read(&engine));
        }
        for (got, _) in &found {
            assert_eq!(*got, rows(0..N), "inferred {inferred}");
        }
        let reads: Vec<usize> = found.iter().map(|(_, reads)| *reads).collect();
        assert_eq!(reads, [1, 1, 1], "column reads, inferred {inferred}");
    }
}

/// Spec: matches in two runs, or a deletion among them, are merged.
///
/// - Input: 1,000 statements of `p`; then one more of `p`, or one of them deleted.
/// - Expected: 1,001 rows, or 999 without the deleted one; neither read by column.
#[test]
fn a_commit_inside_a_pattern_is_merged_into_its_rows() {
    for inferred in [false, true] {
        for (written, insert, expected) in [(N, true, rows(0..=N)), (0, false, rows(1..N))] {
            let engine = loaded(inferred);
            commit(&engine, inferred, [numbered(written)], insert);
            assert_eq!(
                read(&engine),
                (expected, 0),
                "inferred {inferred}, insert {insert}"
            );
        }
    }
}

/// Spec: a cancelled query's scan ends as cancelled, never as rows, by column as merged.
///
/// - Input: the 1,000 rows of `?s p ?o`, in one run and, after one more of them, in two; the
///   query cancelled before its scan.
/// - Expected: the cancellation from either.
#[test]
fn a_cancelled_scan_ends_as_cancelled() {
    for commits in [1, 2] {
        let engine = loaded(false);
        if commits == 2 {
            commit(&engine, false, [numbered(N)], true);
        }
        let token = CancellationToken::new();
        token.cancel();
        let options = QueryOptions {
            resources: crate::Resources {
                cancellation: Some(token),
                ..crate::Resources::default()
            },
            ..QueryOptions::default()
        };
        let snapshot = engine.snapshot();
        let ctx = Context::new(&snapshot, &options, None, None);
        let answer = ctx.scan(&scan(&ctx.snapshot, "?s p ?o"), None).map(drop);
        assert!(
            matches!(
                answer.map_err(QueryEvaluationError::from),
                Err(QueryEvaluationError::Cancelled)
            ),
            "{commits} commits"
        );
    }
}

/// Spec: a scan's rows are charged to the query before they are decoded, and past the
/// query's memory it is refused, whether or not a commit elsewhere came between.
///
/// - Input: 1,000 rows of two columns (16,000 bytes) read within 4 KiB.
/// - Expected: the memory refusal, and at most 2 KiB held beyond what was charged.
#[test]
fn a_scan_past_its_memory_is_refused_before_it_decodes() {
    use nrese_exec::measure::{alone, measure_within};
    if !alone() {
        return;
    }
    for commits in [1, 2] {
        let engine = loaded(false);
        if commits == 2 {
            commit(&engine, false, [elsewhere()], true);
        }
        let snapshot = engine.snapshot();
        let options = QueryOptions {
            resources: crate::Resources {
                memory: nrese_exec::Envelope::new(Some(4 << 10), None),
                ..crate::Resources::default()
            },
            ..QueryOptions::default()
        };
        let ctx = Context::new(&snapshot, &options, None, None);
        let pattern = scan(&ctx.snapshot, "?s p ?o");
        let (answer, beyond) = measure_within(&ctx.memory, || ctx.scan(&pattern, None).map(drop));
        assert!(
            matches!(
                answer.map_err(QueryEvaluationError::from),
                Err(QueryEvaluationError::MemoryLimit(_))
            ),
            "{commits} commits"
        );
        assert!(beyond <= 2 << 10, "{commits} commits: {beyond} bytes");
    }
}

/// `nI p nJ` for I from 1 to `2n` and J from 1 to `n`, two subjects an object, the odd I
/// asserted and the even ones inferred (asserted too without `inferred`), in one commit; then a
/// statement of another predicate in one of its own. With the terms `p`, `n1`, `n2` and on.
fn near_limit(n: usize, inferred: bool) -> (Engine, Vec<TermId>) {
    let engine = loaded(false);
    let mut tx = engine.transaction();
    let ids: Vec<TermId> = (0..2 * n + 2)
        .map(|i| {
            let name = match i {
                0 => "p2".to_owned(),
                _ => format!("n{i}"),
            };
            let iri = NamedNode::new_unchecked(format!("http://e/{name}"));
            tx.intern(iri.as_ref().into())
        })
        .collect();
    for i in 0..2 * n {
        let triple = EncodedTriple::new(ids[i + 1], ids[0], ids[1 + (i * 7) % n]);
        assert!(match inferred && i % 2 == 1 {
            false => tx.insert_encoded(triple.in_default_graph()),
            true => tx.insert_inferred(triple),
        });
    }
    tx.commit().unwrap();
    commit(&engine, false, [elsewhere()], true);
    (engine, ids)
}

/// The rows `read` gives within `limit` bytes, and whether the request was marked refused.
fn within(
    engine: &Engine,
    limit: Option<usize>,
    read: impl FnOnce(&Context<'_>, &ScanPattern) -> NativeResult<Solutions>,
) -> (Option<Vec<[u64; 2]>>, bool) {
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        resources: crate::Resources {
            memory: nrese_exec::Envelope::new(limit, None),
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    };
    let ctx = Context::new(&snapshot, &options, None, None);
    let rows = read(&ctx, &scan(&ctx.snapshot, "?s p2 ?o"))
        .ok()
        .map(|solutions| {
            let table = &solutions.table;
            let rows = (0..table.len()).map(|row| [table.get(row, 0), table.get(row, 1)]);
            let rows = rows.collect();
            ctx.consumed(solutions);
            rows
        });
    (rows, ctx.memory.refused() || ctx.budget.refused())
}

/// Spec: a read of both stacks for which the columns and their merge have no room is answered row
/// by row, where that fits, and the request isn't told of a refusal.
///
/// - Input: 131,072 and 200,000 rows of `?s p2 ?o` over both stacks after a commit elsewhere,
///   within the smallest limits at which release 1.5.0 answers them row by row; and without a
///   limit.
/// - Expected: every row, in the same order, and nothing marked refused. One byte in place of
///   the limit is refused, and marked.
#[test]
fn a_read_of_both_stacks_without_room_to_merge_columns_is_answered_row_by_row() {
    for (n, limit) in [(65_536, 2_621_536), (100_000, 5_242_976)] {
        let (engine, ids) = near_limit(n, true);
        let scan = |ctx: &Context<'_>, pattern: &ScanPattern| ctx.scan(pattern, None);
        let (whole, _) = within(&engine, None, scan);
        let mut rows = whole.clone().expect("an unlimited read");
        rows.sort_unstable();
        let mut written: Vec<[u64; 2]> = (0..2 * n)
            .map(|i| [ids[i + 1].raw(), ids[1 + (i * 7) % n].raw()])
            .collect();
        written.sort_unstable();
        assert!(rows == written, "{n}: other rows than written");
        let (near, refused) = within(&engine, Some(limit), scan);
        assert!(near.is_some(), "{n}: refused within {limit} bytes");
        assert!(near == whole, "{n}: other rows within {limit} bytes");
        assert!(!refused, "{n}: marked refused");
        assert_eq!(
            within(&engine, Some(1), scan),
            (None, true),
            "{n}: one byte"
        );
    }
}

/// Spec: a read over ranges of the object is answered wherever release 1.5.0 answers it: its table
/// is held first, and columns are decoded beside it only where they fit too.
///
/// - Input: 131,072 and 200,000 rows of `?s p2 ?o` after a commit elsewhere, over both stacks and
///   over the asserted one alone, read as one range of the objects, and as two of which the first
///   holds all but one object; within the smallest limits at which release 1.5.0 answers them.
/// - Expected: every row, in the same order, and nothing marked refused; within one byte, refused
///   and marked.
#[test]
fn a_range_read_without_room_for_columns_beside_its_table_is_answered_row_by_row() {
    for (n, limit) in [(65_536, 2_621_536), (100_000, 5_242_976)] {
        for inferred in [true, false] {
            let (engine, ids) = near_limit(n, inferred);
            let all = [(ids[1], ids[n])];
            let split = [(ids[1], ids[n - 1]), (ids[n], ids[n])];
            for ranges in [&all[..], &split[..]] {
                let case = format!("{n}, inferred {inferred}, {} ranges", ranges.len());
                let read = |ctx: &Context<'_>, pattern: &ScanPattern| {
                    let object = Variable::new_unchecked("o");
                    let order = pattern.permutation_for(Some(&object));
                    ctx.scan_ranges(pattern, order, ranges)
                };
                let (whole, _) = within(&engine, None, read);
                let rows = whole.as_ref().map(Vec::len);
                assert_eq!(rows, Some(2 * n), "{case}: rows without a limit");
                let (near, refused) = within(&engine, Some(limit), read);
                assert!(near.is_some(), "{case}: refused within {limit} bytes");
                assert!(near == whole, "{case}: other rows within {limit} bytes");
                assert!(!refused, "{case}: marked refused");
                assert_eq!(within(&engine, Some(1), read), (None, true), "{case}");
            }
        }
    }
}
