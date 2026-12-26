//! What a `BIND` and a `MINUS` charge. Spec: a table is charged exactly the bytes it holds
//! ([`IdTable::memory_bytes`], what [`Context::consumed`] gives back), so a `BIND` adds its own
//! column's to the charge of the table it takes, wherever that table came from, and a `MINUS`,
//! which drops rows of its left table in place, adds nothing.

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_sparql_syntax::SparqlParser;

const ROWS: usize = 4_096;

/// `sI r oI` for [`ROWS`] subjects, `sI q t` for every other one.
fn snapshot() -> Snapshot {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let node = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    let mut tx = engine.transaction();
    for i in 0..ROWS {
        let mut add = |p: &str, o: String| {
            let (s, p, o) = (node(format!("s{i}")), node(p.to_owned()), node(o));
            tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
        };
        add("r", format!("o{i}"));
        if i % 2 == 0 {
            add("q", "t".to_owned());
        }
    }
    tx.commit().unwrap();
    engine.snapshot()
}

fn query(pattern: &str) -> Query {
    let text = format!("BASE <http://e/> SELECT * WHERE {{ {pattern} }}");
    SparqlParser::new().parse_query(&text).unwrap()
}

fn on_threads(threads: usize, work: impl FnOnce() + Send) {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
    pool.build().unwrap().install(work);
}

/// Spec: see the module; and a save point ([`Context::save`]) gives back what the tables made
/// since are charged, no more and no less.
///
/// - Input: up to three `BIND`s, by copy and by expression, over a pattern's rows, over
///   `VALUES`, over the one row of no pattern, beside an `EXISTS`, over no row, over what a
///   `MINUS` leaves, by equal keys and by keys that may be unbound, and over rows from the
///   result cache; on 1 and 16 threads.
/// - Expected: since the point, a charge of the answer's bytes; none once the answer is
///   consumed; and the budget as it was before the point once that is restored, the answer
///   consumed or let go.
#[test]
fn a_bind_charges_its_own_column_wherever_its_rows_come_from() {
    let snapshot = snapshot();
    let optional = "?s <r> ?o OPTIONAL { ?s <q> ?x }";
    let cases = [
        ("?s <r> ?o", ROWS, false),
        ("VALUES ?s { 1 2 3 } VALUES ?o { 4 5 }", 6, false),
        ("VALUES (?s ?o) { (1 2) (3 UNDEF) }", 2, false),
        ("", 1, false),
        ("?s <r> ?o BIND(EXISTS { ?s <q> ?y } AS ?e)", ROWS, false),
        ("?s <r> <absent>", 0, false),
        ("?s <r> ?o MINUS { ?s <q> ?x }", ROWS / 2, false),
        (
            "?s <r> ?o OPTIONAL { ?s <q> ?x } MINUS { ?z <q> ?x }",
            ROWS / 2,
            false,
        ),
        (optional, ROWS, true),
    ];
    for threads in [1, 16] {
        on_threads(threads, || {
            for (rows_from, rows, cached) in cases {
                let mut options = QueryOptions::default();
                let pattern = |text: &str| match query(text) {
                    Query::Select { pattern, .. } => pattern,
                    _ => unreachable!("a SELECT"),
                };
                let bound = "BIND(?s AS ?a) BIND(IF(true, ?s, ?o) AS ?b) BIND(?a AS ?c)";
                let (alone, pattern) =
                    (pattern(rows_from), pattern(&format!("{rows_from} {bound}")));
                for consumed in [true, false] {
                    if cached {
                        let cache = crate::ResultCache::new(1 << 26).admitting_all();
                        options.result_cache = Some(Arc::new(cache));
                    }
                    let ctx = Context::new(&snapshot, &options, None, None);
                    // The rows alone first: what planning them keeps is there before the point,
                    // and they are in the cache where there is one. Without the terms decoded
                    // for them, which a restored point may let go of.
                    ctx.consumed(ctx.eval(&alone).ok().expect("no limit"));
                    let no_terms = decode_cache::DecodeCache::new(&ctx.budget, 1 << 10, 1);
                    *ctx.decoded.borrow_mut() = no_terms;
                    let before = ctx.budget.used();
                    let point = ctx.save();
                    let charged = || ctx.table_charges.get().expect("an open point");
                    let hits = options.result_cache.as_ref().map(|c| c.stats().hits);
                    let answer = ctx.eval(&pattern).ok().expect("no limit");
                    let hit = options.result_cache.as_ref().map(|c| c.stats().hits);
                    assert!(!cached || hit > hits, "{rows_from}: not from the cache");
                    let case = format!("{threads} threads, {rows_from:?}");
                    assert_eq!(answer.table.len(), rows, "{case}");
                    assert_eq!(charged(), answer.table.memory_bytes(), "{case}");
                    if consumed {
                        ctx.consumed(answer);
                        assert_eq!(charged(), 0, "{case}: consumed");
                    } else {
                        drop(answer);
                    }
                    ctx.restore(point);
                    assert!(ctx.check().is_ok(), "{case}: a balanced ledger");
                    assert_eq!(ctx.budget.used(), before, "{case}: restored");
                }
            }
        });
    }
}

/// `pattern` gives `rows` rows within `limit` bytes, on 1 and 16 threads, and nothing stays
/// charged once they are let go.
fn answered_within(snapshot: &Snapshot, pattern: &str, rows: usize, limit: usize) {
    let query = query(pattern);
    for threads in [1, 16] {
        on_threads(threads, || {
            let memory = nrese_exec::Envelope::new(Some(limit), None);
            let options = QueryOptions {
                resources: crate::Resources {
                    memory: memory.clone(),
                    ..crate::Resources::default()
                },
                ..QueryOptions::default()
            };
            let answer = crate::evaluate_query(snapshot, &query, &options);
            let found = answer.and_then(|answer| match answer {
                QueryResults::Solutions(rows) => rows.collect::<Result<Vec<_>, _>>(),
                _ => unreachable!("a SELECT"),
            });
            let found = found.map(|rows| rows.len()).map_err(|e| e.to_string());
            assert_eq!(found, Ok(rows), "{threads} threads: {pattern}");
            assert_eq!(memory.used(), 0, "{threads} threads: {pattern}");
        });
    }
}

/// Spec: a query is refused only where what it holds doesn't fit its memory limit.
///
/// - Input: three `BIND`s over the two columns of 4,096 rows, by copy, by expression and
///   mixed, within 10 columns of 32,768 bytes, on 1 and 16 threads. The answer's five columns
///   take half of it.
/// - Expected: 4,096 rows each time, and nothing charged once the answer is let go.
#[test]
fn binds_in_a_row_are_answered_where_their_columns_fit() {
    let snapshot = snapshot();
    let copy = |from: &str, to: &str| format!("BIND(?{from} AS ?{to})");
    let made = |from: &str, to: &str| format!("BIND(IF(true, ?{from}, ?s) AS ?{to})");
    for binds in [
        copy("s", "a") + &copy("o", "b") + &copy("a", "c"),
        made("s", "a") + &made("o", "b") + &made("a", "c"),
        copy("s", "a") + &made("a", "b") + &copy("b", "c"),
    ] {
        answered_within(
            &snapshot,
            &format!("?s <r> ?o {binds}"),
            ROWS,
            10 * 8 * ROWS,
        );
    }
}

/// Spec: as the test before, for a `MINUS`.
///
/// - Input: the two columns of 4,096 rows less the 2,048 subjects of `?s q ?x`, two columns too,
///   within 3.5 columns of 32,768 bytes, on 1 and 16 threads. Both sides together take 3.
/// - Expected: 2,048 rows, and nothing charged once the answer is let go.
#[test]
fn a_minus_is_answered_where_both_its_sides_fit() {
    let pattern = "?s <r> ?o MINUS { ?s <q> ?x }";
    answered_within(&snapshot(), pattern, ROWS / 2, 28 * ROWS);
}

/// Spec: a `MINUS` refused part way leaves no more charged than there was before it, once the
/// save point it ran in is restored.
///
/// - Input: the `MINUS` of the test before within 2.5 columns: its left side fits, the right
///   beside it doesn't.
/// - Expected: refused for its memory, with the left side's two columns charged until then; and
///   the budget as it was before the point.
#[test]
fn a_minus_refused_part_way_gives_its_charge_back() {
    let snapshot = snapshot();
    let mut options = QueryOptions::default();
    options.resources.memory = nrese_exec::Envelope::new(Some(20 * ROWS), None);
    let ctx = Context::new(&snapshot, &options, None, None);
    let before = ctx.budget.used();
    let point = ctx.save();
    let Query::Select { pattern, .. } = query("?s <r> ?o MINUS { ?s <q> ?x }") else {
        unreachable!("a SELECT")
    };
    let refused = ctx.eval(&pattern).map(|rows| rows.table.len());
    let refused = refused.map_err(QueryEvaluationError::from);
    assert!(
        matches!(refused, Err(QueryEvaluationError::MemoryLimit(_))),
        "{refused:?}"
    );
    let charged = ctx.table_charges.get().expect("an open point");
    assert!(charged >= 16 * ROWS, "the left side's: {charged}");
    ctx.restore(point);
    assert_eq!(ctx.budget.used(), before);
}
