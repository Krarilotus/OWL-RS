//! What a query keeps only for speed gives way to what it needs. Spec: a query that one memory
//! limit answers isn't refused under a higher one, and its least limit is the same on any number
//! of threads.

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};

const SUBJECTS: usize = 2_000;

/// `sI p oI` for [`SUBJECTS`] subjects, `I` in four digits, and `sI g cJ` for one of four.
fn snapshot() -> Snapshot {
    engine().snapshot()
}

fn engine() -> Engine {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let node = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    let mut tx = engine.transaction();
    let mut add = |s: String, p: &str, o: String| {
        let quad = Quad::new(
            node(s),
            node(p.to_owned()),
            node(o),
            GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    };
    for i in 0..SUBJECTS {
        add(format!("s{i:04}"), "p", format!("o{i:04}"));
        add(format!("s{i:04}"), "g", format!("c{}", i % 4));
    }
    tx.commit().unwrap();
    engine
}

fn query(text: &str) -> Query {
    nrese_sparql_syntax::SparqlParser::new()
        .parse_query(&format!("BASE <http://e/> {text}"))
        .unwrap()
}

/// `query`'s `?s`, in order, under every limit from 64 KiB to 512 KiB in steps of 1 KiB, on 1, 4
/// and 16 threads: refused under the first, `expected` from some limit on, and that limit alike
/// on every number of threads.
fn answered_from_its_least_limit_on(text: &str, expected: &[String]) {
    let snapshot = snapshot();
    let query = query(text);
    let answered = |limit: usize| {
        let options = QueryOptions {
            resources: crate::Resources {
                memory: nrese_exec::Envelope::new(Some(limit), None),
                ..crate::Resources::default()
            },
            ..QueryOptions::default()
        };
        let rows = match crate::evaluate_query(&snapshot, &query, &options) {
            Ok(QueryResults::Solutions(solutions)) => solutions.collect::<Result<Vec<_>, _>>(),
            Ok(_) => unreachable!("a SELECT"),
            Err(error) => Err(error),
        };
        match rows {
            Ok(rows) => {
                let found: Vec<String> = rows
                    .iter()
                    .map(|row| row.get("s").expect("bound").to_string())
                    .collect();
                assert_eq!(found, expected, "within {limit} bytes");
                true
            }
            Err(QueryEvaluationError::MemoryLimit(_)) => false,
            Err(error) => panic!("within {limit} bytes: {error}"),
        }
    };
    let limits: Vec<usize> = (64..=512).map(|kib| kib << 10).collect();
    let mut least = Vec::new();
    for threads in [1, 4, 16] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
        let pool = pool.build().unwrap();
        let verdicts: Vec<bool> = pool.install(|| limits.iter().map(|&l| answered(l)).collect());
        let first = verdicts.iter().position(|&answered| answered);
        let first = first.expect("a limit that answers");
        assert!(first > 0, "the first limit is to refuse");
        let refused: Vec<usize> = (first..limits.len())
            .filter(|&i| !verdicts[i])
            .map(|i| limits[i])
            .collect();
        assert!(
            refused.is_empty(),
            "{threads} threads: answered within {} bytes, but refused within {refused:?}",
            limits[first]
        );
        least.push(limits[first]);
    }
    assert!(
        least.iter().all(|&limit| limit == least[0]),
        "the least limits on 1, 4 and 16 threads: {least:?}"
    );
}

fn subjects(numbers: impl Iterator<Item = usize>) -> Vec<String> {
    numbers.map(|i| format!("<http://e/s{i:04}>")).collect()
}

/// Spec: see the module. An expression decodes a term for every row, and the cache of decoded
/// terms has doubled to a size that depends on the limit when the sort asks for its room.
///
/// - Input: 2,000 rows, `YEAR` of an IRI for each (an error, so nothing is bound), the three
///   greatest subjects.
#[test]
fn a_sort_after_an_expression_is_answered_from_its_least_limit_on() {
    answered_from_its_least_limit_on(
        "SELECT ?s WHERE { ?s <p> ?o BIND(YEAR(?s) AS ?y) } ORDER BY DESC(?s) LIMIT 3",
        &subjects((SUBJECTS - 3..SUBJECTS).rev()),
    );
}

/// Spec: see the module. A join reads the free room for the rows it may make while the cache of
/// decoded terms holds a part of it that depends on the limit.
///
/// - Input: 2,000 rows with an expression over a decoded term each, joined with 2,000 others.
/// - Expected: the three greatest subjects.
#[test]
fn a_join_after_an_expression_is_answered_from_its_least_limit_on() {
    answered_from_its_least_limit_on(
        "SELECT ?s WHERE { { ?s <p> ?o BIND(STRLEN(STR(?o)) AS ?l) } { ?s <g> ?c BIND(1 AS ?n) } } \
         ORDER BY DESC(?s) LIMIT 3",
        &subjects((SUBJECTS - 3..SUBJECTS).rev()),
    );
}

fn within(limit: usize) -> QueryOptions {
    QueryOptions {
        resources: crate::Resources {
            memory: nrese_exec::Envelope::new(Some(limit), None),
            ..crate::Resources::default()
        },
        ..QueryOptions::default()
    }
}

/// Decodes the first `subjects` subjects through `ctx`, each its own name.
fn decode(ctx: &Context<'_>, subjects: usize) {
    for i in 0..subjects {
        let name = NamedNode::new_unchecked(format!("http://e/s{i:04}"));
        let id = ctx.snapshot.lookup(name.as_ref().into()).unwrap();
        assert_eq!(ctx.term(id.raw()), Some(name.into()));
    }
}

/// Spec: a charge of the query's own that has room without the cache of decoded terms is no
/// refusal: the cache lets go for it, starts afresh the first time, and keeps nothing after the
/// second. Where there is no room even then, the refusal is recorded as ever.
#[test]
fn the_cache_gives_way_to_a_charge_and_starts_afresh_once() {
    let snapshot = snapshot();
    let limit = 64 << 10;
    let options = within(limit);
    let ctx = Context::new(&snapshot, &options, None, None);
    let used = || options.resources.memory.used();
    let before = used();
    // All that is free but 1 KiB, as a join's hash table of 32 bytes a row.
    let rows = (limit - before - 1_024) / 32;
    for afresh in [true, true, false, false] {
        decode(&ctx, 50);
        assert_eq!(used() > before, afresh, "kept");
        let table = ctx.charge_hash_table(rows).ok();
        drop(table.expect("room without the cache"));
        assert_eq!(used(), before);
    }
    assert!(!options.resources.memory.refused());
    assert!(ctx.charge_hash_table(2 * rows).is_err());
    assert!(options.resources.memory.refused());
}

/// Spec: an attempt that is undone ([`Context::save`], [`Context::restore`]) leaves only what was
/// charged before it, also where the cache of decoded terms gave way in it; and however many are
/// undone, the cache starts afresh once.
#[test]
fn undone_attempts_leave_no_charge_and_one_fresh_start() {
    let snapshot = snapshot();
    let limit = 64 << 10;
    let options = within(limit);
    let ctx = Context::new(&snapshot, &options, None, None);
    let used = || options.resources.memory.used();
    let before = used();
    let rows = (limit - before - 1_024) / 32;
    decode(&ctx, 20);
    let mut fills = 1;
    for _ in 0..100 {
        let point = ctx.save();
        decode(&ctx, 50);
        fills += usize::from(used() > before);
        drop(ctx.charge_hash_table(rows).ok().expect("room"));
        ctx.restore(point);
        assert_eq!(used(), before);
    }
    // The first attempt found the cache filled, and filled it more; the second, afresh.
    assert_eq!(fills, 1 + 2);
}

/// Spec: a join may make the rows that have room without the cache of decoded terms, whatever it
/// holds. They are charged once they are made, so what the cache keeps meanwhile is past the limit:
/// no more than a sixteenth of the free room, else it lets go before. A join whose rows all fit
/// beside the cache, and so can't pass the limit, leaves a larger one alone too.
#[test]
fn a_join_lets_a_large_cache_go_only_where_its_rows_may_not_fit_beside_it() {
    let snapshot = snapshot();
    let options = within(1 << 20);
    let ctx = Context::new(&snapshot, &options, None, None);
    let before = ctx.budget.used();
    decode(&ctx, 50);
    let kept = ctx.budget.used() - before;
    assert!(kept > 0);
    // Two columns of eight bytes, twice.
    let fits = 15 * kept / 32;
    for (free, most, left) in [
        (17 * kept, usize::MAX, kept),
        (15 * kept, fits, kept),
        (15 * kept, fits + 1, 0),
    ] {
        let mut others = Reservation::new(&*ctx.budget);
        others.charge(ctx.budget.remaining() - free).unwrap();
        assert_eq!(ctx.max_rows(2, most), (free + kept) / 32);
        assert_eq!(ctx.budget.used() - before - others.bytes(), left);
    }
}

/// A context's cache of decoded terms filled, and all but fifteen times what it holds of the
/// limit charged to another holder: a join lets it go, unless its rows fit beside it.
fn filled<'c>(ctx: &'c Context<'_>) -> Reservation<&'c Budget> {
    decode(ctx, 50);
    let mut others = Reservation::new(&*ctx.budget);
    let free = 15 * ctx.decoded.borrow().held();
    others.charge(ctx.budget.remaining() - free).unwrap();
    others
}

/// Spec: a join leaves a large cache alone where the rows it can make fit beside it. Where equal
/// names are expanded, an index join makes a row for each name, more than the statements its
/// pattern is counted by: their number is no bound, and the cache goes.
#[test]
fn an_index_join_over_expanded_names_takes_no_count_for_a_bound() {
    let engine = engine();
    let mut tx = engine.transaction();
    let [same_as, subject, object, other] = ["same", "s0000", "o0000", "other"]
        .map(|name| format!("http://e/{name}"))
        .map(|name| tx.intern(NamedNode::new_unchecked(name).as_ref().into()));
    tx.insert_inferred(nrese_engine::EncodedTriple {
        subject: other,
        predicate: same_as,
        object,
    });
    tx.commit().unwrap();
    for (equality, stays) in [(None, true), (Some(same_as), false)] {
        engine.transaction().install(equality, None);
        let snapshot = engine.snapshot();
        let options = within(1 << 20);
        let ctx = Context::new(&snapshot, &options, None, None);
        let Query::Select { pattern, .. } = query("SELECT ?s ?o WHERE { ?s <p> ?o }") else {
            panic!("a SELECT")
        };
        let nrese_sparql_syntax::algebra::GraphPattern::Project { inner, .. } = pattern else {
            panic!("a projection")
        };
        let nrese_sparql_syntax::algebra::GraphPattern::Bgp { patterns } = *inner else {
            panic!("one pattern")
        };
        let scan = ctx.scan_pattern(&patterns[0]).unwrap();
        let count = snapshot.estimate_in(ctx.model, &scan.quad_pattern());
        let _others = filled(&ctx);
        let shared = [Variable::new_unchecked("s")];
        let left = Solutions {
            vars: shared.to_vec(),
            table: IdTable::from_columns(vec![vec![subject.raw()]]),
            ordered: false,
        };
        let left = ctx.produced(left).ok().expect("room");
        let joined = ctx.probe_join(left, &scan, count, &shared).ok();
        let rows = joined.expect("room").table.len();
        assert_eq!(rows, if stays { 1 } else { 2 }, "a row a name");
        assert_eq!(ctx.decoded.borrow().held() > 0, stays);
    }
}

/// Spec: see [`an_index_join_over_expanded_names_takes_no_count_for_a_bound`]. A pattern under a
/// filter is counted within the filter's range, but an index join reads it whole, and the filter
/// runs on its rows.
///
/// - Input: one subject with 2,000 numbers, 100 of them within the range.
#[test]
fn an_index_join_takes_no_count_within_a_range_for_a_bound() {
    let engine = engine();
    let node = |name: &str| NamedNode::new_unchecked(format!("http://e/{name}"));
    let mut tx = engine.transaction();
    for n in 0..2_000i64 {
        let number = nrese_rdf::Literal::from(n);
        let quad = Quad::new(node("hub"), node("v"), number, GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    let quad = Quad::new(
        node("start"),
        node("to"),
        node("hub"),
        GraphName::DefaultGraph,
    );
    tx.insert(quad.as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = within(1 << 20);
    let ctx = Context::new(&snapshot, &options, None, None);
    let Query::Select { pattern, .. } =
        query("SELECT ?n WHERE { <start> <to> ?h . ?h <v> ?n FILTER(?n >= 1900) }")
    else {
        panic!("a SELECT")
    };
    let _others = filled(&ctx);
    assert_eq!(ctx.eval(&pattern).ok().expect("room").table.len(), 100);
    assert_eq!(ctx.decoded.borrow().held(), 0);
}

/// Spec: a join counts the cache of decoded terms as free, since its table has it let go. A cache
/// in use just then can't: it isn't counted, and a table that has room only without it is refused,
/// at once and as any is; once it can, the table has room.
#[test]
fn a_cache_in_use_is_neither_counted_nor_let_go() {
    let snapshot = snapshot();
    let options = within(1 << 20);
    let ctx = Context::new(&snapshot, &options, None, None);
    decode(&ctx, SUBJECTS);
    let mut others = Reservation::new(&*ctx.budget);
    others.charge(ctx.budget.remaining() - 40_000).unwrap();
    // 50,000 bytes.
    let table = || Solutions {
        vars: vec![Variable::new_unchecked("a")],
        table: IdTable::from_columns(vec![(0..6_250).collect()]),
        ordered: false,
    };
    let in_use = ctx.decoded.borrow();
    let rows = ctx.max_rows(3, usize::MAX);
    let Err(error) = ctx.produced(table()) else {
        panic!("no room beside the cache")
    };
    let QueryEvaluationError::MemoryLimit(refused) = QueryEvaluationError::from(error) else {
        panic!("a refusal for memory")
    };
    assert_eq!(refused.requested, 50_000);
    assert!(options.resources.memory.refused());
    drop(in_use);
    assert!(
        ctx.max_rows(3, usize::MAX) > rows,
        "counted once it is free"
    );
    assert!(ctx.produced(table()).is_ok(), "room without it");
}

/// Spec: a refusal of one query never touches what another keeps, on the same thread too.
#[test]
fn another_querys_cache_stays() {
    let snapshot = snapshot();
    let (one, other) = (within(64 << 10), within(64 << 10));
    let [one_ctx, other_ctx] = [&one, &other].map(|o| Context::new(&snapshot, o, None, None));
    let before = other.resources.memory.used();
    decode(&one_ctx, 50);
    decode(&other_ctx, 50);
    let kept = other.resources.memory.used();
    assert!(kept > before);
    assert!(one_ctx.charge_hash_table(1 << 20).is_err());
    assert_eq!(one.resources.memory.used(), before);
    assert_eq!(other.resources.memory.used(), kept);
}
