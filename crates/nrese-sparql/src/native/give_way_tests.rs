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
        let rows = match crate::evaluate_query(&snapshot, &query, &within(limit)) {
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

/// A context's cache of decoded terms filled, and all of the limit but `free` bytes beside it
/// charged to another holder.
fn filled<'c>(ctx: &'c Context<'_>, free: usize) -> Reservation<&'c Budget> {
    decode(ctx, SUBJECTS);
    let mut others = Reservation::new(&*ctx.budget);
    others.charge(ctx.budget.remaining() - free).unwrap();
    others
}

/// A table of one column, `var`, with `ids`, charged.
fn column(ctx: &Context<'_>, var: &str, ids: Vec<u64>) -> Solutions {
    let solutions = Solutions {
        vars: vec![Variable::new_unchecked(var)],
        table: IdTable::from_columns(vec![ids]),
        ordered: false,
    };
    ctx.produced(solutions).ok().expect("room")
}

/// The id of the subject `sI`.
fn subject(ctx: &Context<'_>, i: usize) -> u64 {
    let name = NamedNode::new_unchecked(format!("http://e/s{i:04}"));
    ctx.snapshot.lookup(name.as_ref().into()).unwrap().raw()
}

/// `rows` rows of `?k`, one of ten numbers, and `var`, a subject of its own each: with the numbers in
/// order, or by turns.
fn keyed(ctx: &Context<'_>, var: &str, rows: usize, in_order: bool) -> Solutions {
    let key = |i: usize| match in_order {
        true => i * 10 / rows,
        false => i % 10,
    };
    let solutions = Solutions {
        vars: ["k", var].map(Variable::new_unchecked).to_vec(),
        table: IdTable::from_columns(vec![
            (0..rows).map(|i| key(i) as u64).collect(),
            (0..rows).map(|i| subject(ctx, i)).collect(),
        ]),
        ordered: false,
    };
    ctx.produced(solutions).ok().expect("room")
}

/// 300 rows and the `right` matches of a tenth of them each, where `condition` holds.
fn optional(ctx: &Context<'_>, right: usize, condition: Option<&str>) -> NativeResult<Solutions> {
    let expression = condition.map(|condition| {
        let text =
            format!("SELECT * WHERE {{ ?k <p> ?a OPTIONAL {{ ?k <p> ?b FILTER({condition}) }} }}");
        let Query::Select { pattern, .. } = query(&text) else {
            panic!("a SELECT")
        };
        let GraphPattern::Project { inner, .. } = pattern else {
            panic!("a projection")
        };
        let GraphPattern::LeftJoin { expression, .. } = *inner else {
            panic!("an OPTIONAL")
        };
        expression.expect("its condition")
    });
    let (left, right) = (keyed(ctx, "a", 300, false), keyed(ctx, "b", right, false));
    ctx.left_join(left, right, expression.as_ref())
}

/// An index join of `keys` subjects, `repeated` rows each, with `scanned`, by `?s`. They are known to
/// be in order, so no sort takes room before the join does.
fn indexed(
    ctx: &Context<'_>,
    scanned: &str,
    keys: usize,
    repeated: usize,
) -> NativeResult<Solutions> {
    let scan = ctx.scan_pattern(&pattern(scanned)).unwrap();
    let mut ids: Vec<u64> = (0..keys * repeated)
        .map(|i| subject(ctx, i / repeated))
        .collect();
    ids.sort_unstable();
    let mut rows = column(ctx, "s", ids);
    rows.table = std::mem::take(&mut rows.table).assume_sorted_by(vec![0]);
    ctx.probe_join(rows, &scan, &[Variable::new_unchecked("s")])
}

/// Spec: a join makes the rows that have room without the cache of decoded terms, whatever that
/// holds. It leaves the cache alone where they have room beside it, however large it is; only a
/// join stopped for want of room lets it go, and is made once more.
///
/// And nothing of a stopped try is left charged when the join is made: only its table is.
///
/// - Input: each kind of join beside a large cache, with more room than it needs, and with less; on
///   one thread and on four, where an index join of 14,000 keys is made and stopped in chunks. What a
///   join needs is the room for its rows twice, or what an index join takes before it reads: a row
///   for each key, or for each of one chunk's 4,096.
#[test]
fn a_join_has_the_cache_go_only_once_its_rows_need_the_room() {
    type Join = fn(&Context<'_>) -> NativeResult<Solutions>;
    struct Kind {
        name: &'static str,
        rows: usize,
        /// Of the rows its limit counts.
        width: usize,
        needs: usize,
        /// The bytes of its inputs, where they are large.
        input: usize,
        /// The room beside the cache, in parts of what it needs: enough, and too little.
        shares: [f64; 2],
        join: Join,
    }
    fn kind(name: &'static str, rows: usize, width: usize, join: Join) -> Kind {
        Kind {
            name,
            rows,
            width,
            needs: rows * width * 16,
            input: 0,
            shares: [1.2, 0.67],
            join,
        }
    }
    let snapshot = with_edges();
    let joins = [
        kind("cross product", 14_000, 2, |ctx| {
            let (left, right) = ((0..140).collect(), (0..100).collect());
            ctx.join(column(ctx, "a", left), column(ctx, "b", right))
        }),
        kind("hash", 9_000, 3, |ctx| {
            ctx.join(keyed(ctx, "a", 300, false), keyed(ctx, "b", 300, false))
        }),
        kind("merge", 9_000, 3, |ctx| {
            ctx.join(keyed(ctx, "a", 300, true), keyed(ctx, "b", 300, true))
        }),
        kind("optional", 9_000, 3, |ctx| optional(ctx, 300, None)),
        // It decodes terms while it is made.
        kind("optional with a condition", 9_000, 3, |ctx| {
            optional(ctx, 300, Some("STRLEN(STR(?a)) > 0"))
        }),
        // Its rows are numbered, and the condition is asked once they are made.
        Kind {
            shares: [3.0, 0.67],
            ..kind("optional with an EXISTS", 3_000, 4, |ctx| {
                optional(ctx, 100, Some("EXISTS { ?a <g> ?c }"))
            })
        },
        kind("index", 14_000, 2, |ctx| {
            let c = NamedNode::new_unchecked("http://e/c0");
            let c = ctx.snapshot.lookup(c.as_ref().into()).unwrap().raw();
            let scan = ctx.scan_pattern(&pattern("?s <g> ?c")).unwrap();
            let shared = [Variable::new_unchecked("c")];
            ctx.probe_join(column(ctx, "c", vec![c; 28]), &scan, &shared)
        }),
        // Its first table has no room beside the cache.
        Kind {
            input: 4_000 * 8,
            shares: [1.2, 0.4],
            ..kind("index from its first table on", 4_000, 2, |ctx| {
                indexed(ctx, "?s <p> ?o", 2_000, 2)
            })
        },
        Kind {
            input: 14_000 * 8,
            ..kind("index in chunks", 14_000, 2, |ctx| {
                indexed(ctx, "?s <p> ?o", 2_000, 7)
            })
        },
        Kind {
            needs: 4_096 * 2 * 8,
            input: 14_000 * 8,
            shares: [1.5, 0.67],
            ..kind("index in chunks from its first table on", 0, 2, |ctx| {
                indexed(ctx, "?s <edge> ?o", 2_000, 7)
            })
        },
        kind("cyclic", 24 * 24 * 24, 3, |ctx| {
            let patterns = ["?a <edge> ?b", "?b <edge> ?c", "?c <edge> ?a"].map(pattern);
            let patterns = patterns.to_vec();
            ctx.eval(&GraphPattern::Bgp { patterns })
        }),
    ];
    let made = |kind: &Kind, share: f64| {
        let (name, width) = (kind.name, kind.width);
        let free = (kind.needs as f64 * share) as usize + kind.input;
        let options = within(1 << 22);
        let ctx = Context::new(&snapshot, &options, None, None);
        let before = ctx.budget.used();
        // A term no join reads.
        let kept = subject(&ctx, SUBJECTS - 1);
        let others = filled(&ctx, free);
        let cache = ctx.decoded.borrow().bytes_for_test();
        assert!(
            cache > kind.needs / 3,
            "{name}: a large cache, {cache} bytes"
        );
        assert_eq!(ctx.max_rows(width), free / (width * 16), "{name}");
        let joined = (kind.join)(&ctx);
        let joined = joined.unwrap_or_else(|_| panic!("{name}: refused, {free} bytes free"));
        assert_eq!(joined.table.len(), kind.rows, "{name}");
        let stays = ctx.decoded.borrow().get(kept).is_some();
        ctx.let_cache_go();
        let planned = ctx.distinct_counts.borrow().charged();
        assert_eq!(
            ctx.budget.used() - before - others.bytes() - planned,
            joined.table.memory_bytes(),
            "{name}, {share}"
        );
        stays
    };
    for threads in [1, 4] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
        pool.build().unwrap().install(|| {
            for kind in &joins {
                assert!(made(kind, kind.shares[0]), "{}: the cache stays", kind.name);
                assert!(!made(kind, kind.shares[1]), "{}: the cache goes", kind.name);
            }
        });
    }
}

/// Spec: a join is made once more only where it may make more rows then. One whose rows have no room
/// without the cache either is refused after the second try, though its condition has filled the
/// cache again.
///
/// - Input: 9,000 pairs under a condition on 300 terms, with room for fewer than 9,000 in all. A
///   third try, which finds a cache that keeps nothing more, would decode a term for every pair.
#[test]
fn a_join_without_room_is_made_no_more_than_twice() {
    let snapshot = snapshot();
    let options = within(1 << 22);
    let ctx = Context::new(&snapshot, &options, None, None);
    let _others = filled(&ctx, 60_000);
    let decoded = ctx.decodes.load(AtomicOrdering::Relaxed);
    assert!(optional(&ctx, 300, Some("STRLEN(STR(?a)) > 0")).is_err());
    let decoded = ctx.decodes.load(AtomicOrdering::Relaxed) - decoded;
    assert!((1..=300).contains(&decoded), "{decoded} terms");
}

/// [`engine`]'s data, and `nI edge nJ` for each `I` and `J` below 24.
fn with_edges() -> Snapshot {
    let engine = engine();
    let mut tx = engine.transaction();
    let node = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    for (a, b) in (0..24).flat_map(|a| (0..24).map(move |b| (a, b))) {
        let (a, b) = (node(format!("n{a}")), node(format!("n{b}")));
        let quad = Quad::new(a, node("edge".to_owned()), b, GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine.snapshot()
}

/// Spec: a join made once more reads the rows it was given: what made them doesn't run again. So a
/// remote endpoint is asked once, and EXPLAIN shows the same steps, whether or not the cache had to
/// go.
///
/// - Input: 576 rows with 12 of an endpoint for each.
#[test]
fn what_is_below_a_join_made_once_more_runs_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Twelve(AtomicUsize);
    impl crate::ServiceClient for Twelve {
        fn select(
            &self,
            _endpoint: &str,
            _query: &str,
            _call: crate::ServiceCall<'_>,
        ) -> Result<crate::ServiceResults, QueryEvaluationError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            let name = |i| Term::from(NamedNode::new_unchecked(format!("http://e/s{i:04}")));
            Ok(crate::ServiceResults {
                variables: vec![Variable::new_unchecked("x")],
                rows: (0..12).map(|i| vec![Some(name(i))]).collect(),
            })
        }
    }
    let snapshot = with_edges();
    let Query::Select { pattern, .. } =
        query("SELECT * WHERE { ?a <edge> ?b SERVICE <http://e/remote> { ?x <p> <c0> } }")
    else {
        panic!("a SELECT")
    };
    let taken = 576 * 12 * 3 * 16;
    let steps = [(taken * 6 / 5, true), (taken * 2 / 3, false)].map(|(free, stays)| {
        let remote = Arc::new(Twelve(AtomicUsize::new(0)));
        let options = QueryOptions {
            services: Some(crate::Services(Arc::clone(&remote) as _)),
            ..within(1 << 22)
        };
        let mut ctx = Context::new(&snapshot, &options, None, None);
        ctx.trace = Some(RefCell::default());
        let kept = subject(&ctx, SUBJECTS - 1);
        let _others = filled(&ctx, free);
        assert_eq!(ctx.eval(&pattern).ok().expect("room").table.len(), 576 * 12);
        assert_eq!(ctx.decoded.borrow().get(kept).is_some(), stays);
        assert_eq!(remote.0.load(Ordering::Relaxed), 1, "one remote call");
        let steps = ctx.trace.as_ref().expect("kept").borrow();
        let shown = steps
            .iter()
            .map(|step| (step.operator.clone(), step.detail.clone(), step.rows));
        shown.collect::<Vec<_>>()
    });
    assert!(!steps[0].is_empty());
    assert_eq!(steps[0], steps[1]);
}

/// The one triple pattern of `text`.
fn pattern(text: &str) -> TriplePattern {
    let Query::Select { pattern, .. } = query(&format!("SELECT * WHERE {{ {text} }}")) else {
        panic!("a SELECT")
    };
    let GraphPattern::Project { inner, .. } = pattern else {
        panic!("a projection")
    };
    let GraphPattern::Bgp { patterns } = *inner else {
        panic!("one pattern")
    };
    patterns.into_iter().next().expect("one pattern")
}

/// Spec: a cache of decoded terms in use just then can't be let go: a table that has room only
/// without it is refused, at once and as any is; once it can, the table has room.
#[test]
fn a_cache_in_use_is_not_let_go() {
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
    let Err(error) = ctx.produced(table()) else {
        panic!("no room beside the cache")
    };
    let QueryEvaluationError::MemoryLimit(refused) = QueryEvaluationError::from(error) else {
        panic!("a refusal for memory")
    };
    assert_eq!(refused.requested, 50_000);
    assert!(options.resources.memory.refused());
    drop(in_use);
    assert!(ctx.produced(table()).is_ok(), "room without it");
}
