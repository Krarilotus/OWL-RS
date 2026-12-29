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

/// Spec: a stack whose matches are all deleted adds nothing to the other's rows.
///
/// - Input: 1,000 statements of `p` in one stack; two more in the other, then deleted there.
/// - Expected: the 1,000 rows, in order, whichever stack holds them.
#[test]
fn a_stack_with_every_match_deleted_leaves_the_other_ones_rows() {
    for inferred in [false, true] {
        let engine = loaded(inferred);
        for insert in [true, false] {
            commit(&engine, !inferred, (N..N + 2).map(numbered), insert);
        }
        assert_eq!(read(&engine).0, rows(0..N), "inferred {inferred}");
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

/// What `read` gives within `limit` bytes, and whether the request was marked refused. The
/// reader itself always has room.
fn within(
    engine: &Engine,
    limit: Option<usize>,
    read: impl FnOnce(&Context<'_>, &ScanPattern) -> NativeResult<Solutions>,
) -> (Result<Vec<[u64; 2]>, QueryEvaluationError>, bool) {
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        resources: crate::Resources {
            memory: nrese_exec::Envelope::new(limit, None),
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    };
    let ctx = Context::new(&snapshot, &options, None, None);
    assert!(!ctx.memory.refused(), "no room for the reader in {limit:?}");
    let rows = read(&ctx, &scan(&ctx.snapshot, "?s p2 ?o")).map(|solutions| {
        let table = &solutions.table;
        let rows = (0..table.len()).map(|row| [table.get(row, 0), table.get(row, 1)]);
        let rows = rows.collect();
        ctx.consumed(solutions);
        rows
    });
    let refused = ctx.memory.refused() || ctx.budget.refused();
    (rows.map_err(QueryEvaluationError::from), refused)
}

/// Spec: a read of both stacks by column holds its result alone, however the rows of the two
/// are mixed.
///
/// - Input: 131,072 and 200,000 rows of `?s p2 ?o` over both stacks after a commit elsewhere,
///   within the bytes of their two columns and 128 more; and without a limit. (Release 1.5.0
///   needs 2,621,536 and 5,242,976.)
/// - Expected: every row, in the same order, read by column, and nothing marked refused. Within
///   4 KiB the memory error, and marked.
#[test]
fn a_read_of_both_stacks_holds_its_result_alone() {
    for n in [65_536, 100_000] {
        let limit = 2 * n * 16 + 128;
        let (engine, _) = near_limit(n, true);
        let scan = |ctx: &Context<'_>, pattern: &ScanPattern| ctx.scan(pattern, None);
        let (whole, _) = within(&engine, None, scan);
        let whole = whole.expect("an unlimited read");
        assert_eq!(whole.len(), 2 * n);
        // Row by row, in the order the scan reads.
        let snapshot = engine.snapshot();
        let pattern = super::join_order_tests::scan(&snapshot, "?s p2 ?o");
        let (quads, order) = (pattern.quad_pattern(), pattern.permutation_for(None));
        let one_by_one = snapshot
            .scan_sorted_in(nrese_engine::ReadModel::Materialised, &quads, order)
            .expect("sorted")
            .map(|quad| [quad.subject.raw(), quad.object.raw()]);
        assert!(one_by_one.eq(whole.iter().copied()), "{n}: other rows");
        let by_column = SCAN_READS.get();
        let (near, refused) = within(&engine, Some(limit), scan);
        let near = near.unwrap_or_else(|e| panic!("{n}: within {limit} bytes: {e}"));
        assert!(near == whole, "{n}: other rows within {limit} bytes");
        assert!(!refused, "{n}: marked refused");
        assert_eq!(SCAN_READS.get(), by_column + 1, "{n}: read by column");
        let none = within(&engine, Some(4 << 10), scan);
        assert!(
            matches!(none, (Err(QueryEvaluationError::MemoryLimit(_)), true)),
            "{n}: within 4 KiB"
        );
    }
}

/// Spec: a read over ranges of the object is answered where its table alone has room: its rows are
/// decoded into that table.
///
/// - Input: 131,072 and 200,000 rows of `?s p2 ?o` after a commit elsewhere, over both stacks and
///   over the asserted one alone, read as one range of the objects, and as two of which the first
///   holds all but one object; within the bytes of the table and 128 more. (Release 1.5.0 needs
///   2,621,536 and 5,242,976.)
/// - Expected: every row, in the same order, and nothing marked refused; within 4 KiB the memory
///   error, and marked.
#[test]
fn a_range_read_is_answered_where_its_table_has_room() {
    for n in [65_536, 100_000] {
        let limit = 2 * n * 16 + 128;
        for inferred in [true, false] {
            let (engine, ids) = near_limit(n, inferred);
            let mut written: Vec<[u64; 2]> = (0..2 * n)
                .map(|i| [ids[i + 1].raw(), ids[1 + (i * 7) % n].raw()])
                .collect();
            written.sort_unstable_by_key(|&[subject, object]| (object, subject));
            let all = [(ids[1], ids[n])];
            let split = [(ids[1], ids[n - 1]), (ids[n], ids[n])];
            for ranges in [&all[..], &split[..]] {
                let case = format!("{n}, inferred {inferred}, {} ranges", ranges.len());
                let read = |ctx: &Context<'_>, pattern: &ScanPattern| {
                    let object = Variable::new_unchecked("o");
                    let order = pattern.permutation_for(Some(&object));
                    ctx.scan_ranges(pattern, order, ranges, None)
                };
                let (whole, _) = within(&engine, None, read);
                let whole = whole.expect("an unlimited read");
                assert!(whole == written, "{case}: other rows than written");
                let (near, refused) = within(&engine, Some(limit), read);
                let near = near.unwrap_or_else(|e| panic!("{case}: within {limit} bytes: {e}"));
                assert!(near == whole, "{case}: other rows within {limit} bytes");
                assert!(!refused, "{case}: marked refused");
                let none = within(&engine, Some(4 << 10), read);
                assert!(
                    matches!(none, (Err(QueryEvaluationError::MemoryLimit(_)), true)),
                    "{case}: within 4 KiB"
                );
            }
        }
    }
}

/// Spec: two large reads of both stacks at once are answered under a shared limit at which release
/// 1.5.0 answers both.
///
/// - Input: 131,072 rows of `?s p2 ?o` over both stacks after a commit elsewhere, scanned, and read
///   as two ranges of the objects; 5,308,416 bytes shared, no limit of their own. While one reads,
///   the other holds what it needs at its peak under that limit.
/// - Expected: every row.
#[test]
fn two_large_reads_at_once_have_room_under_one_shared_limit() {
    const SHARED: usize = 5_308_416;
    let n = 65_536;
    let (engine, ids) = near_limit(n, true);
    let snapshot = engine.snapshot();
    let ranges = [(ids[1], ids[n / 4]), (ids[n / 4 + 1], ids[n])];
    for ranged in [false, true] {
        let read = |shared: &Arc<nrese_exec::SharedBudget>| {
            let options = QueryOptions {
                resources: crate::Resources {
                    memory: nrese_exec::Envelope::new(None, Some(Arc::clone(shared))),
                    ..crate::Resources::default()
                },
                ..QueryOptions::default()
            };
            let ctx = Context::new(&snapshot, &options, None, None);
            let pattern = scan(&ctx.snapshot, "?s p2 ?o");
            let order = pattern.permutation_for(Some(&Variable::new_unchecked("o")));
            let answer = match ranged {
                true => ctx.scan_ranges(&pattern, order, &ranges, None),
                false => ctx.scan(&pattern, None),
            };
            answer.map(|solutions| {
                let rows = solutions.table.len();
                ctx.consumed(solutions);
                rows
            })
        };
        let alone = nrese_exec::SharedBudget::new(SHARED);
        assert!(matches!(read(&alone), Ok(rows) if rows == 2 * n));
        let shared = nrese_exec::SharedBudget::new(SHARED);
        let other = nrese_exec::Envelope::new(None, Some(Arc::clone(&shared)));
        let mut held = Reservation::new(Arc::new(other.part()));
        held.charge(alone.peak()).expect("room for the first");
        assert!(
            matches!(read(&shared), Ok(rows) if rows == 2 * n),
            "ranged {ranged}: refused beside {} bytes",
            alone.peak()
        );
    }
}

/// Spec: a table the index has no room to write into holds nothing once it is dropped, also
/// where the first of its columns had its room.
#[test]
fn a_table_refused_at_its_second_column_gives_back_the_first() {
    let budget = Budget::new(1_200);
    let mut table = scan_columns::Columns::new(&budget, 2);
    assert!(table.rooms(100).is_err(), "1,600 bytes");
    drop(table);
    assert_eq!(budget.used(), 0);
}

/// Spec: a read over ranges of a cancelled query ends as cancelled, also where its table has no
/// room.
///
/// - Input: 1,000 rows of `?s p ?o` read as one range within 4 KiB, a quarter of what they need,
///   the query cancelled before the read.
/// - Expected: the cancellation, not the memory error.
#[test]
fn a_cancelled_range_read_ends_as_cancelled_before_it_is_refused() {
    let engine = loaded(false);
    let token = CancellationToken::new();
    let options = QueryOptions {
        resources: crate::Resources {
            memory: nrese_exec::Envelope::new(Some(4 << 10), None),
            cancellation: Some(token.clone()),
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    };
    let snapshot = engine.snapshot();
    let ctx = Context::new(&snapshot, &options, None, None);
    token.cancel();
    let pattern = scan(&ctx.snapshot, "?s p ?o");
    let order = pattern.permutation_for(Some(&Variable::new_unchecked("o")));
    let iris = TermId::kind_range(nrese_engine::TermKind::Iri);
    let answer = ctx.scan_ranges(&pattern, order, &[iris], None).map(drop);
    assert!(matches!(
        answer.map_err(QueryEvaluationError::from),
        Err(QueryEvaluationError::Cancelled)
    ));
}

/// Spec: a list planning read is held once, also while its step takes it over.
///
/// - Input: the list of `b r ?x`, 2,048 values (16,384 bytes), as planning reads it, taken over as
///   its step's table; without a limit.
/// - Expected: every value a row; at most 30,000 bytes held at once, in which the list doesn't
///   fit twice.
#[test]
fn a_list_its_step_takes_over_is_held_once() {
    let engine = loaded(false);
    let values = (0..2_048).map(|i| ("b".to_owned(), "r", format!("b{i}")));
    commit(&engine, false, values, true);
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    let pattern = scan(&ctx.snapshot, "b r ?x");
    let optional = Arc::new(ctx.memory.optional_part());
    let x = Variable::new_unchecked("x");
    let list = ctx
        .read_list(&optional, &pattern, 0, &x, 2)
        .expect("one run of the index");
    let Ok(solutions) = ctx.read_solutions(&pattern, list.values, list.held) else {
        panic!("no limit")
    };
    assert_eq!(solutions.table.len(), 2_048);
    ctx.consumed(solutions);
    let peak = ctx.memory.peak();
    assert!((16_384..=30_000).contains(&peak), "{peak} bytes");
}

/// How many rows `query` gives with `memory`, and how many lists planning read for it.
fn rows_and_lists(
    engine: &Engine,
    query: &nrese_sparql_syntax::Query,
    memory: nrese_exec::Envelope,
) -> (Result<usize, QueryEvaluationError>, usize) {
    let options = QueryOptions {
        resources: crate::Resources {
            memory,
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    };
    let lists = LIST_READS.get();
    let rows = match crate::evaluate_query(&engine.snapshot(), query, &options) {
        Ok(QueryResults::Solutions(solutions)) => {
            solutions.collect::<Result<Vec<_>, _>>().map(|s| s.len())
        }
        Ok(_) => unreachable!("a SELECT"),
        Err(error) => Err(error),
    };
    (rows, LIST_READS.get() - lists)
}

/// Spec: near its memory limit a query keeps the lists its planning read for its first two steps
/// alone, as its later ones may need the others' room, and is answered where release 1.5.0
/// answers it.
///
/// - Input: `a r ?x` to `d r ?x` over 2,500, 2,500, 700 and 700 values, the first 700 shared, half
///   of each inferred: lists of 51,200 bytes together. Within 59,328 bytes, the smallest limit at
///   which release 1.5.0 answers; within a byte less than the lists and eight times their
///   bytes; and within 8 KiB more, for the shared values and the lists' directory.
/// - Expected: 700 rows each time, and lists read for the counts; the last two steps scan their
///   patterns anew where the lists and eight times their bytes don't fit, and none does where
///   they do.
#[test]
fn a_query_near_its_limit_keeps_the_lists_of_its_first_two_steps() {
    let engine = loaded(false);
    for (name, size) in [("a", 2_500), ("b", 2_500), ("c", 700), ("d", 700)] {
        for (inferred, from) in [(false, 0), (true, 1)] {
            let values = (from..size).step_by(2);
            let values = values.map(|i| (name.to_owned(), "r", format!("v{i}")));
            commit(&engine, inferred, values, true);
        }
    }
    let text = "SELECT ?x WHERE { <http://e/a> <http://e/r> ?x . <http://e/b> <http://e/r> ?x . \
                <http://e/c> <http://e/r> ?x . <http://e/d> <http://e/r> ?x }";
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(text)
        .unwrap();
    let nine_times = 9 * 51_200;
    for (limit, anew) in [
        (59_328, 2),
        (nine_times - 1, 2),
        (nine_times + (8 << 10), 0),
    ] {
        let memory = nrese_exec::Envelope::new(Some(limit), None);
        let scans = SCAN_READS.get();
        let (rows, lists) = rows_and_lists(&engine, &query, memory);
        assert!(matches!(rows, Ok(700)), "{limit}: {rows:?}");
        assert!(lists > 0, "{limit}: planning read no list");
        assert_eq!(SCAN_READS.get() - scans, anew, "{limit}");
    }
}

/// Spec: near its memory limit a query is still planned with what its patterns share.
///
/// - Input: `a r ?x` (200 values), `?x s ?z` (250 for each of them, 1 for each of 10,000 others),
///   `c r ?z` and `d r ?z` (300 each, none shared), within 7,808 bytes: the smallest limit at
///   which release 1.5.0 answers, over a store of one commit. Started from `a`, as without the
///   shared values, 50,000 rows are made.
/// - Expected: no row, and no error.
#[test]
fn a_query_near_its_limit_is_planned_with_the_shared_values() {
    let engine = loaded(false);
    let r = |s: &'static str, o: &'static str, range: std::ops::Range<usize>| {
        range.map(move |i| (s.to_owned(), "r", format!("{o}{i}")))
    };
    let many = (0..200).flat_map(|i| (0..250).map(move |k| (i, (i * 250 + k * 7) % 10_000)));
    let one = (0..10_000).map(|i| (200 + i, i));
    let s = many.chain(one);
    let s = s.map(|(x, z)| (format!("x{x}"), "s", format!("z{z}")));
    let lists = r("a", "x", 0..200).chain(r("c", "z", 0..300));
    let lists = lists.chain(r("d", "z", 300..600));
    commit(&engine, false, lists.chain(s), true);
    let text = "SELECT * WHERE { <http://e/a> <http://e/r> ?x . ?x <http://e/s> ?z . \
                <http://e/c> <http://e/r> ?z . <http://e/d> <http://e/r> ?z }";
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(text)
        .unwrap();
    let memory = nrese_exec::Envelope::new(Some(7_808), None);
    let (rows, _) = rows_and_lists(&engine, &query, memory);
    assert!(matches!(rows, Ok(0)), "{rows:?}");
}

/// Spec: a list planning read isn't held through a step that makes many rows before its own,
/// but where the request has room to spare.
///
/// - Input: `a r ?x` (50 values), `?x s ?z` (200 for each, 10,000 in all), `c r ?z` and `d r ?z`
///   (the same 500 each), half of each inferred, after a commit elsewhere, within 321,024 bytes:
///   the smallest limit at which release 1.5.0, which reads no list there, answers. The rows of
///   `?x s ?z` take 320,000 of them, the two lists 8,000. And within 16 MiB, over a thousand
///   times the lists.
/// - Expected: 500 rows each time; `c`'s and `d`'s patterns are scanned anew within the first
///   limit and not within the second. `a`'s, which has no list, is scanned in both.
#[test]
fn a_step_of_many_rows_has_the_room_of_the_lists_after_it() {
    let engine = loaded(false);
    for (inferred, from) in [(false, 0), (true, 1)] {
        let list = |s: &'static str, o: &'static str, size: usize| {
            let values = (from..size).step_by(2);
            values.map(move |i| (s.to_owned(), "r", format!("{o}{i}")))
        };
        let s = (from..10_000).step_by(2);
        let s = s.map(|i| (format!("x{}", i / 200), "s", format!("z{i}")));
        let lists = list("a", "x", 50).chain(list("c", "z", 500));
        let lists = lists.chain(list("d", "z", 500));
        commit(&engine, inferred, lists.chain(s), true);
    }
    let text = "SELECT * WHERE { <http://e/a> <http://e/r> ?x . ?x <http://e/s> ?z . \
                <http://e/c> <http://e/r> ?z . <http://e/d> <http://e/r> ?z }";
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(text)
        .unwrap();
    for (limit, scanned) in [(321_024, 3), (16 << 20, 1)] {
        let memory = nrese_exec::Envelope::new(Some(limit), None);
        let scans = SCAN_READS.get();
        let (rows, lists) = rows_and_lists(&engine, &query, memory);
        assert!(matches!(rows, Ok(500)), "{limit}: {rows:?}");
        assert!(lists > 0, "{limit}: planning read no list");
        assert_eq!(SCAN_READS.get() - scans, scanned, "{limit}");
    }
}

/// Spec: a read over ranges holds its table once: with room to spare, its peak is what the table
/// takes as it grows row by row.
///
/// - Input: 131,072 rows of `?s p ?o` in one range of the objects, two runs of the index, without
///   a limit.
/// - Expected: a peak within the smallest limit at which release 1.5.0 answers such a read.
#[test]
fn a_range_read_with_room_to_spare_holds_its_table_once() {
    let engine = loaded(false);
    commit(&engine, false, (N..131_072).map(numbered), true);
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, None, None);
    let pattern = scan(&ctx.snapshot, "?s p ?o");
    let order = pattern.permutation_for(Some(&Variable::new_unchecked("o")));
    let iris = TermId::kind_range(nrese_engine::TermKind::Iri);
    let Ok(solutions) = ctx.scan_ranges(&pattern, order, &[iris], None) else {
        panic!("an unlimited read")
    };
    assert_eq!(solutions.table.len(), 131_072);
    ctx.consumed(solutions);
    let peak = ctx.memory.peak();
    assert!(peak <= 2_621_536, "{peak} bytes");
}

/// Spec: a pattern read over ranges hands its join a table without spare room, where planning
/// counted its rows.
///
/// - Input: 24,576 subjects with the integer 1 and 8,192 with the decimal 1.5 for `p2`, 32,768
///   others with a value for `q2`, and a commit elsewhere; the join of the two over `?s`, `p2`'s
///   value at least 0, within 2,250,000 bytes. Two tables of 32,768 rows and the join's own need
///   2,097,152; with the first grown to 49,152 rows, 2,359,296.
/// - Expected: no row, as without a limit, and no error.
#[test]
fn a_range_read_hands_its_join_a_table_without_spare_room() {
    let engine = loaded(false);
    let mut tx = engine.transaction();
    let iri = |tx: &Transaction<'_>, name: String| {
        tx.intern(
            NamedNode::new_unchecked(format!("http://e/{name}"))
                .as_ref()
                .into(),
        )
    };
    let number = |tx: &Transaction<'_>, text: &str, kind: &str| {
        let kind = format!("http://www.w3.org/2001/XMLSchema#{kind}");
        let kind = nrese_rdf::Datatype::new(NamedNode::new_unchecked(kind)).unwrap();
        let number = nrese_rdf::Literal::new_typed_literal(text, kind);
        tx.intern(number.as_ref().into())
    };
    let (one, more) = (number(&tx, "1", "integer"), number(&tx, "1.5", "decimal"));
    let (p, q) = (iri(&tx, "p2".into()), iri(&tx, "q2".into()));
    for i in 0..65_536 {
        let subject = iri(&tx, format!("j{i}"));
        let triple = match i {
            0..24_576 => EncodedTriple::new(subject, p, one),
            24_576..32_768 => EncodedTriple::new(subject, p, more),
            _ => EncodedTriple::new(subject, q, one),
        };
        assert!(tx.insert_encoded(triple.in_default_graph()));
    }
    tx.commit().unwrap();
    commit(&engine, false, [elsewhere()], true);
    let text = "SELECT * WHERE { ?s <http://e/p2> ?o . ?s <http://e/q2> ?z FILTER(?o >= 0) }";
    let query = nrese_sparql_syntax::SparqlParser::new()
        .parse_query(text)
        .unwrap();
    for limit in [None, Some(2_250_000)] {
        let options = QueryOptions {
            resources: crate::Resources {
                memory: nrese_exec::Envelope::new(limit, None),
                ..crate::Resources::default()
            },
            ..QueryOptions::default()
        };
        let rows = match crate::evaluate_query(&engine.snapshot(), &query, &options) {
            Ok(QueryResults::Solutions(solutions)) => {
                solutions.collect::<Result<Vec<_>, _>>().map(|s| s.len())
            }
            Ok(_) => unreachable!("a SELECT"),
            Err(error) => Err(error),
        };
        assert!(matches!(rows, Ok(0)), "{limit:?}: {rows:?}");
    }
}

/// No rows have a column for each name once, in the order they are named, however many there are.
#[test]
fn no_rows_have_each_name_once() {
    let name = |i: usize| Variable::new_unchecked(format!("v{i}"));
    for n in [1, 31, 32, 33, 80] {
        let named = (0..n).chain(0..n).map(name).chain([name(0)]);
        let none = none_over(named, &[name(n - 1)]);
        assert_eq!(none.vars, (0..n - 1).map(name).collect::<Vec<_>>());
        assert_eq!(none.table.width(), n - 1);
    }
}
