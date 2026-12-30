//! A query of one triple pattern reads only what it uses: outside EXPLAIN its BGP takes no
//! count to plan joins, and its preparation keeps the query's own pattern where nothing
//! rewrites it.

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};

/// `:a :p :b`, and two `:b :q` objects.
fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> . :a :p :b . :b :q :c , :d .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

const ONE: &str = "SELECT ?s WHERE { ?s <http://e/p> <http://e/b> }";
const TWO: &str = "SELECT ?s ?o WHERE { ?s <http://e/p> ?m . ?m <http://e/q> ?o }";

/// The patterns the index was asked to count while `text` was evaluated, and its solutions.
fn counted(snapshot: &Snapshot, text: &str) -> (usize, usize) {
    let query = Query::parse(text, None).unwrap_or_else(|e| panic!("{e}: {text}"));
    let options = QueryOptions::default();
    let ctx = Context::new(
        snapshot,
        &options,
        query_dataset(&query),
        query_base(&query),
    );
    let (pattern, ..) = native_pattern(&query, &options, &ctx, false).unwrap();
    INDEX_COUNTS.set(0);
    let rows = ctx
        .eval_root(&pattern, None)
        .map_err(QueryEvaluationError::from)
        .unwrap()
        .table
        .len();
    (INDEX_COUNTS.get(), rows)
}

/// Spec: a BGP's patterns are counted to order its joins, to size the later ones and to
/// give EXPLAIN its estimates (and, under a string filter, to weigh a dictionary pass,
/// which these queries have none of). A lone pattern has none of these to do outside
/// EXPLAIN: it is scanned, not counted. Each of two patterns is counted once. EXPLAIN of a
/// lone pattern still estimates its rows, from its exact count.
#[test]
fn a_lone_pattern_is_read_once() {
    let engine = engine();
    let snapshot = engine.snapshot();
    assert_eq!(counted(&snapshot, ONE), (0, 1), "{ONE}: (counted, rows)");
    assert_eq!(counted(&snapshot, TWO), (2, 2), "{TWO}: (counted, rows)");
    let query = Query::parse(ONE, None).unwrap();
    let (_, steps, rows, ..) = explain(&snapshot, &query, &QueryOptions::default()).unwrap();
    assert_eq!(rows, 1);
    let scan = steps
        .iter()
        .find(|step| step.operator.ends_with("scan"))
        .expect("EXPLAIN shows the scan");
    assert_eq!(scan.estimated_rows, Some(1), "EXPLAIN's scan estimate");
}

/// Spec: docs/architecture/contracts.md: a long read asks its query's stop as it reads. Under a
/// LIMIT a lone pattern asks by the quads it drops too, not by the rows it keeps alone: here it
/// keeps none, of one graph, of the merge of all, and of a merge of graphs that hold none of it.
#[test]
fn a_limited_scan_that_keeps_nothing_stops_when_its_query_does() {
    use nrese_engine::witness::{self, Site};
    use nrese_rdf::{GraphName, NamedNode, Quad};
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let iri = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    let quads = 70_000;
    for i in 0..quads {
        let (s, o) = (iri(format!("s{i}")), iri(format!("o{}", i % 10)));
        tx.insert(Quad::new(s, iri("p".to_owned()), o, GraphName::DefaultGraph).as_ref());
    }
    for graph in ["a", "b"] {
        let one = |name: &str| iri(name.to_owned());
        tx.insert(Quad::new(one("s"), one("q"), one("o"), one(graph)).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let mut wrong = Vec::new();
    for (text, union_default_graph) in [
        ("SELECT * WHERE { ?x <http://e/p> ?x }", false),
        ("SELECT * WHERE { ?x <http://e/p> ?x }", true),
        (
            "SELECT * FROM <http://e/a> FROM <http://e/b> WHERE { ?x <http://e/p> ?y }",
            false,
        ),
    ] {
        let query = Query::parse(text, None).unwrap();
        let token = CancellationToken::new();
        let options = QueryOptions {
            union_default_graph,
            resources: crate::Resources {
                cancellation: Some(token.clone()),
                ..Default::default()
            },
            ..QueryOptions::default()
        };
        let ctx = Context::new(&snapshot, &options, query_dataset(&query), None);
        let (pattern, ..) = native_pattern(&query, &options, &ctx, false).unwrap();
        token.cancel();
        let before = witness::get(Site::ScanSteps);
        let stopped = matches!(
            ctx.limited_scan(&pattern, 1),
            Err(NativeError::Evaluation(QueryEvaluationError::Cancelled))
        );
        let read = witness::get(Site::ScanSteps) - before;
        if !stopped || !(1 << 16..quads).contains(&read) {
            wrong.push(format!(
                "{text}, of all graphs: {union_default_graph}: stopped: {stopped}, {read} quads read"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A scan in stages gives the rows of the whole one, in its order: a join under a LIMIT reads its
/// first pattern so, and would lose rows or join some twice if the two differed. Here over one run
/// (read by columns), over one of asserted and one of inferred statements (merged, whole at once),
/// and over runs with deletions, pending changes and `sameAs` (read quad by quad), one graph, the
/// merge of all, and a merge of listed graphs, a variable that repeats too.
#[test]
fn a_scan_in_stages_gives_the_rows_of_the_whole() {
    use nrese_rdf::{GraphName, NamedNode, Quad};
    let iri = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let quad = |i: usize, graph: GraphName| {
        // Every fifth is a loop.
        let o = if i.is_multiple_of(5) { i } else { i * 7 % 500 };
        Quad::new(
            iri(format!("n{i}")),
            iri("p".to_owned()),
            iri(format!("n{o}")),
            graph,
        )
    };
    let graph = |name: &str| GraphName::from(iri(name.to_owned()));
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    for i in 0..500 {
        // Shared by the graphs in part, so that a merge has copies to drop.
        tx.insert(quad(i, GraphName::DefaultGraph).as_ref());
        tx.insert(quad(i / 2, graph("a")).as_ref());
        tx.insert(quad(i / 3, graph("b")).as_ref());
        tx.insert(quad(i, graph("c")).as_ref());
    }
    // Twenty have an alias, which names them in the inferred statements.
    let link = tx.intern(same_as.as_ref().into());
    for i in (0..60).step_by(3) {
        let [alias, own] = ["m", "n"].map(|n| tx.intern(iri(format!("{n}{i}")).as_ref().into()));
        assert!(tx.insert_inferred(nrese_engine::EncodedTriple::new(alias, link, own)));
    }
    tx.commit().unwrap();
    engine.compact();
    let one_run = engine.snapshot();
    let mut tx = engine.transaction();
    for i in (0..500).step_by(4) {
        tx.remove(quad(i, GraphName::DefaultGraph).as_ref());
        tx.remove(quad(i, graph("a")).as_ref());
        tx.insert(quad(500 + i, GraphName::DefaultGraph).as_ref());
    }
    let pending = tx.pending_snapshot();
    tx.commit().unwrap();
    let deleted = engine.snapshot();
    // One run of asserted statements and one of inferred.
    let mut tx = engine.transaction();
    for i in 0..200 {
        let names = [format!("n{}", 2 * i), "p".to_owned(), format!("i{i}")];
        let [s, p, o] = names.map(|name| tx.intern(iri(name).as_ref().into()));
        assert!(tx.insert_inferred(nrese_engine::EncodedTriple::new(s, p, o)));
    }
    tx.commit().unwrap();
    engine.compact();
    let inferred = engine.snapshot();
    let equal = one_run.with_equality(Some(link));
    let (mut compared, mut wrong) = (0, Vec::new());
    let mut sizes = std::collections::HashMap::new();
    for (view, snapshot) in [
        ("one run", &one_run),
        ("pending", &pending),
        ("deletions", &deleted),
        ("sameAs", &equal),
        ("asserted and inferred", &inferred),
    ] {
        for (from, union_default_graph) in [
            ("", false),
            ("", true),
            ("FROM <http://e/a> FROM <http://e/b>", false),
        ] {
            for pattern in [
                "?x <http://e/p> ?y",
                "?x <http://e/p> ?x",
                "?x ?y <http://e/n7>",
            ] {
                let text = format!("SELECT * {from} WHERE {{ {pattern} }}");
                let query = Query::parse(&text, None).unwrap();
                let options = QueryOptions {
                    union_default_graph,
                    ..QueryOptions::default()
                };
                let ctx = Context::new(snapshot, &options, query_dataset(&query), None);
                let (parsed, ..) = native_pattern(&query, &options, &ctx, false).unwrap();
                let GraphPattern::Project { inner, .. } = &*parsed else {
                    panic!("a projection: {text}");
                };
                let GraphPattern::Bgp { patterns } = &**inner else {
                    panic!("one pattern: {text}");
                };
                let scan = ctx.scan_pattern(&patterns[0]).expect("terms in the store");
                for sort in ["x", "y"] {
                    let sort = Variable::new_unchecked(sort);
                    let permutation = scan.permutation_for(Some(&sort));
                    let mut reading: (Read, Option<_>) = Default::default();
                    let mut rows = |most: usize, anew: bool| {
                        if anew {
                            reading = Default::default();
                        }
                        let open = || ctx.quads(&scan, permutation);
                        let found = ctx
                            .scan_stage(&scan, permutation, &mut reading, open, most)
                            .ok()
                            .expect("room");
                        let rows: Vec<Vec<u64>> = (0..found.table.len())
                            .map(|r| {
                                (0..found.vars.len())
                                    .map(|c| found.table.get(r, c))
                                    .collect()
                            })
                            .collect();
                        let sorted = found.table.sorted_by().to_vec();
                        (found.vars, sorted, rows, reading.0.more)
                    };
                    let (vars, sorted, whole, more) = rows(usize::MAX, true);
                    assert!(!more, "{text}: nothing is left of the whole");
                    sizes.insert((view, text.clone(), union_default_graph), whole.len());
                    for most in [1, 2, 64, 100, 5000] {
                        let (mut given, mut stages, mut right) = (Vec::new(), 0, true);
                        loop {
                            let (names, order, next, more) = rows(most, stages == 0);
                            stages += 1;
                            right &= names == vars && order == sorted;
                            // Whole at once, or no more than asked for.
                            right &= next.len() <= most || (stages == 1 && !more);
                            given.extend(next);
                            assert!(given.len() <= whole.len(), "{view}, {text}: rows twice");
                            if !more {
                                break;
                            }
                        }
                        compared += usize::from(stages > 1);
                        if !right || given != whole {
                            wrong.push(format!("{view}, merged: {union_default_graph}, {text}, by {sort}: {stages} stages of {most}"));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(compared > 100, "only {compared} scans were cut");
    let all = "SELECT *  WHERE { ?x <http://e/p> ?y }";
    let size = |view| sizes[&(view, all.to_owned(), false)];
    assert!(size("sameAs") > size("one run"), "read over the aliases");
    assert!(
        size("asserted and inferred") > size("deletions"),
        "read with the inferred"
    );
}

/// Spec: a pattern whose first stage was read row by row, as memory had no room to merge its asserted
/// and inferred statements, is read on from where that stage ended, also when there is room by then.
///
/// - Input: 9,000 asserted and 9,000 inferred statements, in turn; 700,000 bytes, of which 500,000
///   are taken until the first stage has been read. All rows are 288,000 bytes.
/// - Expected: in stages of 1,000, the rows of the sorted scan.
#[test]
fn a_stage_goes_on_where_the_last_ended_when_room_comes_back() {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let mut tx = engine.transaction();
    for i in 0..18_000 {
        let [s, p, o] = [format!("s{i}"), "p".to_owned(), format!("o{i}")].map(|name| {
            let name = nrese_rdf::NamedNode::new_unchecked(format!("http://e/{name}"));
            tx.intern(name.as_ref().into())
        });
        let one = nrese_engine::EncodedTriple::new(s, p, o);
        assert!(match i % 2 {
            0 => tx.insert_encoded(one.in_default_graph()),
            _ => tx.insert_inferred(one),
        });
    }
    tx.commit().unwrap();
    engine.compact();
    let snapshot = engine.snapshot();
    let memory = nrese_exec::Envelope::new(Some(own_bytes(&snapshot) + 700_000), None);
    let options = QueryOptions {
        resources: crate::Resources {
            memory: memory.clone(),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    let ctx = Context::new(&snapshot, &options, None, None);
    let scan = join_order_tests::scan(&ctx.snapshot, "?s p ?o");
    let permutation = scan.permutation_for(None);
    let other = memory.part();
    let mut taken = Reservation::new(&other);
    taken.charge(500_000).expect("room");
    let (mut reading, mut rows): ((Read, Option<_>), Vec<u64>) = Default::default();
    loop {
        let open = || ctx.quads(&scan, permutation);
        let found = ctx.scan_stage(&scan, permutation, &mut reading, open, 1_000);
        let found = found.map_err(QueryEvaluationError::from).expect("room");
        assert!(found.table.len() <= 1_000, "a stage, not the whole");
        rows.extend(found.table.column(0));
        ctx.consumed(found);
        taken.release(taken.bytes());
        assert!(rows.len() <= 18_000, "rows twice");
        if !reading.0.more {
            break;
        }
    }
    let column = |quad: nrese_engine::EncodedQuad| match scan.vars()[0].as_str() {
        "s" => quad.subject.raw(),
        _ => quad.object.raw(),
    };
    let whole: Vec<u64> = ctx.quads(&scan, permutation).map(column).collect();
    assert!(rows == whole, "other rows than the sorted scan's");
}

/// Spec: a stage has the rows asked for as long as there are any, also where it ends just before,
/// at or behind the 65,536 quads after which the query is asked whether to stop, and where only
/// copies are left, which the merge of all graphs drops. A cancelled query's stage ends within
/// 65,536 quads, and its next one reads none (docs/architecture/contracts.md: a long read asks its
/// query's stop as it reads).
///
/// - Input: 70,000 statements in two runs, so read quad by quad; the 65,536th and the last ten also
///   in a second graph.
///   The query is cancelled as the tenth quad is read.
/// - Expected: of the default graph and of the merge, the rows asked for, then the rest, each once;
///   the cancellation, with no more quads read than said above.
#[test]
fn a_stage_ends_where_its_rows_do() {
    use nrese_rdf::{GraphName, NamedNode, Quad};
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        compaction: nrese_engine::CompactionPolicy {
            fanout: 0,
            ..nrese_engine::CompactionPolicy::default()
        },
        ..EngineConfig::default()
    })
    .unwrap();
    let iri = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
    let (all, asked) = (70_000, 1 << 16);
    for run in [0..all - 20, all - 20..all] {
        let mut tx = engine.transaction();
        for i in run {
            let (s, p, o) = (
                iri(format!("s{i}")),
                iri("p".to_owned()),
                iri("o".to_owned()),
            );
            if i == asked - 1 || i >= all - 10 {
                tx.insert(Quad::new(s.clone(), p.clone(), o.clone(), iri("g".to_owned())).as_ref());
            }
            tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
        }
        tx.commit().unwrap();
    }
    let snapshot = engine.snapshot();
    for graph in [Slot::Const(TermId::DEFAULT_GRAPH), Slot::Merged] {
        for most in [64, asked - 1, asked, asked + 1, all, all + 1] {
            let token = CancellationToken::new();
            let options = QueryOptions {
                resources: crate::Resources {
                    cancellation: Some(token.clone()),
                    ..Default::default()
                },
                ..QueryOptions::default()
            };
            let ctx = Context::new(&snapshot, &options, None, None);
            let mut scan = join_order_tests::scan(&ctx.snapshot, "?s p ?o");
            scan.slots[3] = graph.clone();
            let permutation = scan.permutation_for(None);
            let (seen, cancel_at) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let mut reading: (Read, Option<_>) = Default::default();
            let mut stage = |most: usize, anew: bool| {
                if anew {
                    reading = Default::default();
                }
                let open = || {
                    ctx.quads(&scan, permutation).inspect(|_| {
                        seen.set(seen.get() + 1);
                        if seen.get() == cancel_at.get() {
                            token.cancel();
                        }
                    })
                };
                let found = ctx.scan_stage(&scan, permutation, &mut reading, open, most)?;
                Ok::<_, NativeError>((found.table.column(0).to_vec(), reading.0.more))
            };
            let case = format!("{graph:?}, {most}");
            let (mut rows, more) = stage(most, true).ok().expect("the first stage");
            assert_eq!((rows.len(), more), (most.min(all), most <= all), "{case}");
            if more {
                let (rest, more) = stage(all, false).ok().expect("the second stage");
                assert_eq!((rest.len(), more), (all - most, false), "{case}");
                rows.extend(rest);
            }
            rows.sort_unstable();
            rows.dedup();
            assert_eq!(rows.len(), all, "{case}: a row twice");
            seen.set(0);
            cancel_at.set(10);
            let mut read = Vec::new();
            for anew in [true, false] {
                let stopped = stage(most, anew).map_err(QueryEvaluationError::from);
                assert!(
                    matches!(stopped, Err(QueryEvaluationError::Cancelled)),
                    "{case}"
                );
                read.push(seen.replace(0));
            }
            assert!(
                read[0] <= asked && read[1] == 0,
                "{case}: {read:?} quads read"
            );
        }
    }
}

/// Spec: SPARQL 1.1 §13.2: a query's default graph is the merge of the graphs `FROM` lists, so a
/// statement of another graph is none of its, and one that several list is there once. Under a LIMIT
/// it holds also where a scan asks its query's stop, after 65,536 quads it dropped, and goes on.
///
/// - Input: one predicate's statements by their subjects in this order, `:out` not listed: 65,535 of
///   `:out`; `:both`, in `:a`, `:out` and `:b`, whose copy in `:out` is the 65,536th dropped; `:next`;
///   65,534 of `:out`; `:before`; the 131,072nd dropped; `:after`; 5,000 of `:out`; `:last`.
/// - Expected: the five subjects with a listed graph, each once, in that order.
#[test]
fn a_limited_scan_that_goes_on_gives_each_listed_statement_once() {
    use nrese_engine::EncodedQuad;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let mut id = |name: &str| {
        let iri = nrese_rdf::NamedNode::new_unchecked(format!("http://e/{name}"));
        tx.intern(iri.as_ref().into())
    };
    // A statement's copies are read by their graphs' ids, the statements by their subjects'.
    let [p, o, a, out, b] = ["p", "o", "a", "out", "b"].map(&mut id);
    let mut quads: Vec<EncodedQuad> = Vec::new();
    let mut expected = Vec::new();
    for (others, listed, graphs) in [
        (65_535, "both", vec![a, out, b]),
        (0, "next", vec![b]),
        (65_534, "before", vec![a]),
        (1, "after", vec![a]),
        (5_000, "last", vec![b]),
    ] {
        for i in 0..others {
            quads.push(EncodedQuad::new(
                id(&format!("not-{listed}-{i}")),
                p,
                o,
                out,
            ));
        }
        let subject = id(listed);
        quads.extend(graphs.iter().map(|&g| EncodedQuad::new(subject, p, o, g)));
        expected.push(subject.raw());
    }
    assert!(quads.is_sorted_by_key(|quad| (quad.subject.raw(), quad.graph.raw())));
    for &quad in &quads {
        tx.insert_encoded(quad);
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let text = "PREFIX : <http://e/> SELECT ?s FROM :a FROM :b WHERE { ?s :p :o }";
    let query = Query::parse(text, None).unwrap();
    let options = QueryOptions::default();
    let ctx = Context::new(&snapshot, &options, query_dataset(&query), None);
    let (pattern, ..) = native_pattern(&query, &options, &ctx, false).unwrap();
    let found = ctx
        .limited_scan(&pattern, 100)
        .map_err(QueryEvaluationError::from);
    let found = found.unwrap().expect("one pattern under a LIMIT");
    assert_eq!(found.table.column(0), expected);
}

/// Whether `a` is `b` itself, not a copy.
fn same(a: &GraphPattern, b: &GraphPattern) -> bool {
    std::ptr::eq(a, b)
}

/// Spec: a query that nothing rewrites (no open triple term, QL rewriting, canonical
/// answers, rewrite pass that changes it or pre-bound values), an ASK too, is prepared
/// without copying its pattern: the executor runs the query's own.
#[test]
fn a_query_nothing_rewrites_is_prepared_without_a_copy() {
    let engine = engine();
    let snapshot = engine.snapshot();
    for text in [ONE, TWO, "ASK { ?s <http://e/p> ?m . ?m <http://e/q> ?o }"] {
        let query = Query::parse(text, None).unwrap();
        let options = QueryOptions::default();
        let ctx = Context::new(
            &snapshot,
            &options,
            query_dataset(&query),
            query_base(&query),
        );
        let (prepared, ..) = native_pattern(&query, &options, &ctx, false).unwrap();
        assert!(
            same(&prepared, pattern_and_form(&query).0),
            "{text}: copied"
        );
    }
}

#[test]
fn lone_pattern_fast_path_and_identity_project_match_cached_and_reordered_paths() {
    let engine = engine();
    let mut tx = engine.transaction();
    let self_q = nrese_rdf::Quad::new(
        nrese_rdf::NamedNode::new_unchecked("http://e/self"),
        nrese_rdf::NamedNode::new_unchecked("http://e/loop"),
        nrese_rdf::NamedNode::new_unchecked("http://e/self"),
        nrese_rdf::GraphName::DefaultGraph,
    );
    tx.insert(self_q.as_ref());
    tx.commit().unwrap();
    let snapshot = engine.snapshot();

    let cache = Arc::new(crate::ResultCache::new(1024 * 1024));
    let queries = [
        "SELECT ?s WHERE { ?s <http://e/p> <http://e/b> }",
        "SELECT ?s ?o WHERE { ?s <http://e/q> ?o }",
        "SELECT ?o ?s WHERE { ?s <http://e/q> ?o }",
        "SELECT ?s ?u WHERE { ?s <http://e/p> <http://e/b> }",
        "SELECT ?x WHERE { ?x <http://e/loop> ?x }",
        "SELECT ?x WHERE { ?x <http://e/missing> ?x }",
        "ASK { <http://e/a> <http://e/p> <http://e/b> }",
        "ASK { <http://e/a> <http://e/p> <http://e/missing> }",
    ];
    for text in queries {
        let query = Query::parse(text, None).unwrap();
        let plain = QueryOptions::default();
        let with_cache = QueryOptions {
            result_cache: Some(Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        let mut out_plain = Vec::new();
        let mut out_cached = Vec::new();
        crate::write_results(
            &snapshot,
            &query,
            &plain,
            ResultsFormat::Json,
            None,
            &mut out_plain,
        )
        .expect("plain write handled natively")
        .expect("plain write succeeded");
        crate::write_results(
            &snapshot,
            &query,
            &with_cache,
            ResultsFormat::Json,
            None,
            &mut out_cached,
        )
        .expect("cached write handled natively")
        .expect("cached write succeeded");
        assert_eq!(out_plain, out_cached, "output mismatch for {text}");
    }

    // Identity project must still respect cancellation.
    let token = crate::CancellationToken::new();
    token.cancel();
    let query = Query::parse(ONE, None).unwrap();
    let cancelled = QueryOptions {
        resources: crate::Resources {
            cancellation: Some(token),
            ..Default::default()
        },
        ..QueryOptions::default()
    };
    assert!(matches!(
        crate::evaluate_query(&snapshot, &query, &cancelled),
        Err(QueryEvaluationError::Cancelled)
    ));
}

/// Spec: the index is asked once for the count of a pattern, however many steps of a query plan with it:
/// the order of what stands between two searches and the join that follows it, an `EXISTS` that looks
/// its patterns up and declines, and the pattern of a `LATERAL` that is the same for each row.
#[test]
fn the_index_counts_a_pattern_once_for_a_query() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut data = String::from("@prefix : <http://e/> . ");
    for i in 0..40 {
        data.push_str(&format!(
            ":x{i} :label \"alpha {i}\" ; :p :y{i} . :y{i} :label \"beta {i}\" ; :q :z{} . ",
            i % 7
        ));
    }
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let luc = "<http://www.ontotext.com/owlim/lucene#idx>";
    let two = format!("?x {luc} \"alpha\" . ?y {luc} \"beta\" . ?x :p ?y . ?y :q ?z");
    for (text, patterns, rows) in [
        // The two statements, and each search's own.
        (format!("SELECT * {{ {two} }}"), 4, 40),
        (
            format!("SELECT * {{ VALUES ?z {{ :z1 :z2 }} LATERAL {{ {two} }} }}"),
            5,
            12,
        ),
        // Those of the group; the lone one beside it has no join to order.
        (
            "SELECT * { ?x :p ?y FILTER EXISTS { ?x :label ?l . ?y :q ?z . ?y :label ?m } }"
                .to_owned(),
            3,
            40,
        ),
    ] {
        let (asked, found) = counted(&engine.snapshot(), &format!("PREFIX : <http://e/> {text}"));
        assert_eq!(found, rows, "{text}");
        assert!(asked <= patterns, "asked for {asked} counts: {text}");
    }
}

/// Spec: a count decides whether to look a pattern up for the values of the rows beside it. A pattern that
/// has no name of theirs has no value to look up, so no count is asked for: in an `EXISTS` as a filter and
/// in an expression, a `NOT EXISTS` and a `MINUS`.
#[test]
fn a_pattern_without_a_name_of_the_rows_is_not_counted() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut data = String::from("@prefix : <http://e/> . :a :p :b . ");
    for i in 0..200 {
        data.push_str(&format!(":b :q :o{i} . "));
    }
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    for (query, counts, rows) in [
        ("{ ?s :p :b FILTER EXISTS { :b :q ?z } }", 0, 1),
        ("{ ?s :p :b FILTER NOT EXISTS { :b :q ?z } }", 0, 0),
        ("(EXISTS { :b :q ?z } AS ?e) { ?s :p :b }", 0, 1),
        ("{ ?s :p :b MINUS { :b :q ?z } }", 0, 1),
        // A name of theirs: one row is few beside 200 statements.
        ("{ ?s :p :b FILTER EXISTS { ?s :q ?z } }", 1, 0),
        ("{ ?s :p :b MINUS { ?s :q ?z } }", 1, 1),
    ] {
        let text = format!("PREFIX : <http://e/> SELECT ?s {query}");
        assert_eq!(
            counted(&engine.snapshot(), &text),
            (counts, rows),
            "{query}: (counted, rows)"
        );
    }
    let text = "PREFIX : <http://e/> SELECT (EXISTS { :b :q ?z } AS ?e) { ?s :p :b }";
    let query = Query::parse(text, None).unwrap();
    let options = QueryOptions::default();
    let snapshot = engine.snapshot();
    let found = evaluate(Cow::Borrowed(&snapshot), &query, &options).unwrap();
    let QueryResults::Solutions(mut found) = found else {
        panic!("solutions")
    };
    let holds = found.next().unwrap().unwrap().get("e").cloned();
    assert_eq!(holds, Some(nrese_rdf::Literal::from(true).into()), "{text}");
}

/// Spec: a count kept is the index's, and a query keeps few: a pattern asked for again after many others is
/// counted anew.
#[test]
fn the_last_counts_are_kept_and_are_the_index_s() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut data = String::from("@prefix : <http://e/> . ");
    for i in 0..COUNTS_KEPT + 4 {
        (0..=i).for_each(|k| data.push_str(&format!(":s{k} :p{i} :o . ")));
    }
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let ctx = Context::new(&snapshot, &QueryOptions::default(), None, None);
    let ask = |i: usize| {
        let before = INDEX_COUNTS.get();
        let count = ctx.counted(&super::join_order_tests::scan(
            &snapshot,
            &format!("?s p{i} ?o"),
        ));
        assert_eq!(count, i as u64 + 1, "p{i}");
        INDEX_COUNTS.get() - before
    };
    assert_eq!((0..COUNTS_KEPT).map(ask).sum::<usize>(), COUNTS_KEPT);
    assert_eq!((0..COUNTS_KEPT).map(ask).sum::<usize>(), 0, "all are kept");
    assert_eq!((COUNTS_KEPT..COUNTS_KEPT + 4).map(ask).sum::<usize>(), 4);
    assert_eq!(ctx.counts.borrow().len(), COUNTS_KEPT);
    assert_eq!((ask(4), ask(3)), (0, 1), "the oldest went");
}
