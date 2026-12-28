//! Guards for the query engine's measured wins (docs/design/performance.md §0): each
//! query below must still run with the operator that made it fast, read from EXPLAIN.
//! A planner change that loses one fails here at once, not in a benchmark run.

use nrese_engine::{BulkMode, Engine, EngineConfig};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad};
use nrese_sparql::{PlanStep, QueryOptions, explain_query};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.org/";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// A store of 3,000 nodes: a cyclic `knows` graph (each node knows three others), a
/// `label` per node and a `kind` among ten.
fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..3000u32 {
        let node = ex(&format!("n{i}"));
        for step in [1, 7, 31] {
            tx.insert(
                Quad::new(
                    node.clone(),
                    ex("knows"),
                    ex(&format!("n{}", (i + step) % 3000)),
                    GraphName::DefaultGraph,
                )
                .as_ref(),
            );
        }
        tx.insert(
            Quad::new(
                node.clone(),
                ex("label"),
                Literal::new_simple_literal(format!("label number {i}")),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        tx.insert(
            Quad::new(
                node,
                ex("kind"),
                ex(&format!("k{}", i % 10)),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    tx.commit().unwrap();
    engine
}

/// How `query` ran: every operator with its estimated and actual rows.
fn steps(engine: &Engine, query: &str) -> Vec<PlanStep> {
    let text = format!("PREFIX e: <{EX}> {query}");
    let query = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    explain_query(&engine.snapshot(), &query, &QueryOptions::default())
        .unwrap()
        .steps
}

/// The operators `query` ran with.
fn operators(engine: &Engine, query: &str) -> Vec<String> {
    steps(engine, query)
        .into_iter()
        .map(|s| s.operator)
        .collect()
}

fn assert_uses(engine: &Engine, query: &str, operator: &str) {
    let used = operators(engine, query);
    assert!(
        used.iter().any(|o| o == operator),
        "{query}\nno {operator:?} among {used:?}"
    );
}

/// Group counts on the index: COUNT … GROUP BY one variable of one pattern reads run
/// lengths of the permutation sorted on it (Wikidata q07: 2,101 → 0.18 ms).
#[test]
fn group_counts_walk_the_index() {
    assert_uses(
        &engine(),
        "SELECT ?k (COUNT(*) AS ?n) WHERE { ?s e:kind ?k } GROUP BY ?k",
        "group count",
    );
}

/// The distinct values of a variable by a group walk where a set suffices, as for the
/// side of a NOT EXISTS (DBpedia q13, people without a death date: 25 → 3.1 ms).
#[test]
fn distinct_values_walk_the_index() {
    assert_uses(
        &engine(),
        "SELECT (COUNT(*) AS ?n) WHERE { ?s e:kind ?k FILTER NOT EXISTS { ?s e:label ?l } }",
        "group walk",
    );
}

/// Worst-case-optimal joins for cyclic patterns (LUBM 100 q2: 18 → 4.8 ms).
#[test]
fn triangles_join_worst_case_optimally() {
    assert_uses(
        &engine(),
        "SELECT * WHERE { ?a e:knows ?b . ?b e:knows ?c . ?c e:knows ?a }",
        "wcoj",
    );
}

/// `COUNT(*)` of a cyclic BGP: the worst-case-optimal join binds the order's prefix and
/// counts the rest as a forest, never producing the solutions. 4-cycles bind `?a` and
/// join two lists of 2-paths per node: one check per `?a` candidate, where enumerating
/// them checked each of the 27,000 2-paths' last step.
#[test]
fn cycles_are_counted_without_their_solutions() {
    let plan = steps(
        &engine(),
        "SELECT (COUNT(*) AS ?n) WHERE { ?a e:knows ?b . ?b e:knows ?c . ?c e:knows ?d . ?d e:knows ?a }",
    );
    let order = plan
        .iter()
        .find(|s| s.operator == "wcoj order")
        .unwrap_or_else(|| panic!("{plan:#?}"));
    assert!(
        order.detail.ends_with("?b, ?c, ?d counted as a forest"),
        "{}",
        order.detail
    );
    let lookups: u64 = order
        .detail
        .split(" | ")
        .nth(1)
        .and_then(|d| d.split(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{}", order.detail));
    assert!(lookups <= 3000, "{}", order.detail);
}

/// Eager aggregation: a group over a join aggregates the side its aggregates read before
/// the join, `AVG`, `MIN` and `MAX` included (BSBM BI q4's shape, an average of offer
/// prices per product feature).
#[test]
fn averages_over_joins_aggregate_before_joining() {
    let text = format!(
        "PREFIX e: <{EX}> SELECT ?k (AVG(STRLEN(?l)) AS ?mean) (MAX(?l) AS ?last) WHERE {{ ?s e:kind ?k . ?s e:knows ?o . ?o e:label ?l }} GROUP BY ?k"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explained = explain_query(&engine().snapshot(), &query, &QueryOptions::default()).unwrap();
    assert!(
        explained.rewrites.contains(&"eager-aggregation"),
        "{:?}",
        explained.rewrites
    );
    assert_eq!(explained.rows, 10);
}

/// String filters on the dictionary: CONTAINS on a large pattern's object runs once per
/// distinct term, and the passing ids semi-join the scan.
#[test]
fn string_filters_test_the_dictionary() {
    assert_uses(
        &engine(),
        "SELECT ?s WHERE { ?s e:label ?l FILTER(CONTAINS(?l, \"number 12\")) }",
        "dictionary string test",
    );
}

/// String filters on a bulk load's terms: the 256 shards those stay in are searched in
/// one parallel loop, with searchers built once, and the scan reads a key per hit (at most
/// one per searcher per filtered row; every key once for a language alone). Shard after
/// shard, each with searchers of its own, Olympics q06 went 4.3 → 18 ms and YAGO q10
/// 62 → 216 ms (36704d9).
#[test]
fn string_filters_scan_a_bulk_load_in_one_loop() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let quads: Vec<Quad> = (0..20_000u32)
        .map(|i| {
            let text = format!("label number {i}");
            let label = match i % 2 {
                0 => Literal::new_language_tagged_literal_unchecked(text, "en"),
                _ => Literal::new_simple_literal(text),
            };
            Quad::new(
                ex(&format!("n{i}")),
                ex("label"),
                label,
                GraphName::DefaultGraph,
            )
        })
        .collect();
    let load = engine.bulk_load(BulkMode::Append);
    for (b, batch) in quads.chunks(1_000).enumerate() {
        load.add_at(1, b as u32, batch);
    }
    load.finish().unwrap();
    let terms = engine.stats().dictionary.terms;
    for (filter, searchers, filtered) in [
        ("CONTAINS(?l, \"number 12\")", 1, 1_111),
        ("CONTAINS(LCASE(STR(?l)), \"number 12\")", 3, 1_111),
        ("LANG(?l) = \"en\"", 1, 10_000),
    ] {
        let text = format!("PREFIX e: <{EX}> SELECT ?s WHERE {{ ?s e:label ?l FILTER({filter}) }}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let explained =
            explain_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap();
        assert_eq!(explained.rows, filtered, "{filter}");
        let step = explained
            .steps
            .iter()
            .find(|s| s.operator == "dictionary string test")
            .unwrap_or_else(|| panic!("{filter}: {:#?}", explained.steps));
        let count = |what: &str| -> u64 {
            let before = step.detail.split(what).next().unwrap();
            let number = before.trim_end().rsplit([' ', ',']).next().unwrap();
            number
                .parse()
                .unwrap_or_else(|_| panic!("{what}: {}", step.detail))
        };
        assert_eq!(count(" searchers"), searchers, "{}", step.detail);
        assert_eq!(count(" parallel loops"), 1, "{}", step.detail);
        assert!(count(" arenas") >= 256, "{}", step.detail);
        let tested = count(" keys tested");
        if filter.starts_with("LANG") {
            assert!(tested <= terms, "{}", step.detail);
        } else {
            assert!(tested <= searchers * filtered, "{}", step.detail);
        }
    }
}

/// Sideways information passing: a pattern joined to rows already computed is evaluated
/// from them, probing the index per row (a provenance query: about 1,200x).
#[test]
fn patterns_joined_to_rows_are_evaluated_from_them() {
    let steps = steps(
        &engine(),
        "SELECT * WHERE { VALUES ?s { e:n1 e:n2 } ?s e:knows ?o . ?o e:label ?l }",
    );
    let sideways = steps.iter().find(|s| s.operator == "sideways");
    assert!(
        sideways.is_some_and(|s| s.rows == 6 && s.detail.contains("from 2 rows")),
        "{steps:#?}"
    );
}

/// LIMIT pushdown: a LIMIT without ORDER BY stops the pattern's joins once it has enough
/// rows (Wikidata q04, LIMIT 100 k: 3,380 -> 21 ms).
#[test]
fn limits_stop_the_joins_early() {
    let steps = steps(
        &engine(),
        "SELECT * WHERE { ?s e:knows ?o . ?o e:label ?l } LIMIT 5",
    );
    let limit = steps.iter().find(|s| s.operator == "limit pushdown");
    // 1,024 rows of the first pattern in the first morsel, not all 3,000 or 9,000.
    assert!(
        limit.is_some_and(|s| s.detail.contains("1 morsel(s), 1024 of")),
        "{steps:#?}"
    );
}

/// Where the patterns are joined by probes, as large ones are, a small LIMIT reads and joins a few
/// rows of the first: of 3,000, 64 for LIMIT 5, and 200 for a page that ends at row 100. One that
/// ends at row 200 takes the first morsel, as before.
#[test]
fn a_small_limit_reads_a_few_rows_of_the_first_pattern() {
    let engine = engine();
    let probing = QueryOptions {
        index_joins: Some(true),
        ..QueryOptions::default()
    };
    for (slice, scanned, read) in [
        ("LIMIT 5", 64, 64),
        ("LIMIT 10 OFFSET 90", 200, 200),
        ("LIMIT 10 OFFSET 190", 3000, 1024),
    ] {
        let query = format!("SELECT * WHERE {{ ?s e:label ?o . ?s e:kind ?k }} {slice}");
        let text = format!("PREFIX e: <{EX}> {query}");
        let parsed = SparqlParser::new().parse_query(&text).unwrap();
        let steps = explain_query(&engine.snapshot(), &parsed, &probing)
            .unwrap()
            .steps;
        let rows = |operator: &str| {
            let step = steps.iter().find(|s| s.operator == operator);
            step.map(|s| s.rows)
        };
        assert_eq!(rows("scan"), Some(scanned), "{query}: {steps:#?}");
        assert_eq!(rows("limit pushdown"), Some(read), "{query}: {steps:#?}");
        // The rows of a pattern that wasn't read whole are an estimate.
        let of = if scanned < 3000 {
            "of about 3000 rows"
        } else {
            "of 3000 rows"
        };
        assert!(
            steps.iter().any(|s| s.detail.contains(of)),
            "{query}: {steps:#?}"
        );
    }
}

/// Without being told to probe: where each pattern has more than 98,304 statements (three first
/// morsels of 1,024 rows, 32 statements a probe), a small LIMIT reads 64 rows of the first; where
/// one has 98,304, it reads 1,024.
#[test]
fn a_small_limit_reads_a_few_rows_of_a_large_pattern() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for i in 0..98_305 {
        for (p, held) in [("above", true), ("at", i > 0)] {
            if held {
                let node = ex(&format!("n{i}"));
                tx.insert(Quad::new(node, ex(p), ex("x"), GraphName::DefaultGraph).as_ref());
            }
        }
    }
    tx.commit().unwrap();
    for (other, scanned) in [("above", 64), ("at", 1024)] {
        let query = format!("SELECT * WHERE {{ ?s e:above ?o . ?s e:{other} ?x }} LIMIT 10");
        let steps = steps(&engine, &query);
        let scan = steps.iter().find(|s| s.operator == "scan");
        assert_eq!(scan.map(|s| s.rows), Some(scanned), "{query}: {steps:#?}");
    }
}

/// The first pattern's first rows are read alone also where finding them may take many statements (a
/// variable that repeats): what is read of it is not read again. Not where joining them reads
/// another pattern whole (no variable shared with one before it), nor where the joins don't keep
/// their order, as pages of the query are cut from it: where the first pattern isn't sorted by the
/// variable it is joined on (a merge of graphs reads a predicate's statements by object), and where
/// a later pattern is joined on another one.
#[test]
fn a_small_limit_reads_a_few_rows_where_joining_them_is_cheap() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..300 {
        let node = ex(&format!("n{i}"));
        tx.insert(
            Quad::new(
                node.clone(),
                ex("same"),
                node.clone(),
                GraphName::DefaultGraph,
            )
            .as_ref(),
        );
        for graph in ["g1", "g2"] {
            for p in ["name", "sort"] {
                tx.insert(Quad::new(node.clone(), ex(p), ex("x"), ex(graph)).as_ref());
            }
        }
    }
    tx.commit().unwrap();
    let named = "?s e:name ?o . ?s e:sort ?k";
    for (from, body, union_default_graph, scanned) in [
        ("", "?s e:same ?s . ?s e:kind ?k", false, 64),
        ("FROM e:g1 FROM e:g2", named, false, 300),
        ("", named, true, 300),
        ("", "?s e:label ?o . ?s e:knows ?u", false, 64),
        (
            "",
            "?s e:label ?o . ?s e:knows ?u . ?u e:kind ?k",
            false,
            3000,
        ),
        ("", "?s e:label ?o . ?t e:knows ?u", false, 3000),
    ] {
        let text = format!("PREFIX e: <{EX}> SELECT * {from} WHERE {{ {body} }} LIMIT 5");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let options = QueryOptions {
            index_joins: Some(true),
            union_default_graph,
            ..QueryOptions::default()
        };
        let steps = explain_query(&engine.snapshot(), &query, &options)
            .unwrap()
            .steps;
        let scan = steps.iter().find(|s| s.operator == "scan");
        assert_eq!(scan.map(|s| s.rows), Some(scanned), "{text}: {steps:#?}");
    }
}

/// A pattern joined without a shared variable is scanned for each morsel: where a filter leaves four
/// of the first pattern's 8,192 rows, they are one morsel, wherever they stand, and it is scanned
/// once.
#[test]
fn a_filtered_limit_scans_a_pattern_without_a_shared_variable_once() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let mut insert = |s: String, p: &str, o: String| {
        tx.insert(Quad::new(ex(&s), ex(p), ex(&o), GraphName::DefaultGraph).as_ref());
    };
    for i in 0..8_192 {
        let kept = [0, 1_024, 2_048, 4_096].contains(&i);
        let subject = if kept {
            format!("s{i}")
        } else {
            "drop".to_owned()
        };
        insert(subject, "p", format!("o{i}"));
    }
    for i in 0..10_000 {
        insert(format!("t{i}"), "q", format!("u{i}"));
    }
    tx.commit().unwrap();
    let query = "SELECT * WHERE { ?s e:p ?a . ?t e:q ?t FILTER(!sameTerm(?s, e:drop)) } LIMIT 10";
    let steps = steps(&engine, query);
    let scans = steps.iter().filter(|s| s.operator == "cross product");
    assert_eq!(scans.count(), 1, "{steps:#?}");
}

/// Spec: under a LIMIT a stage of the first pattern has as many rows as all before it, however few
/// are wanted, so that there are never many; and EXPLAIN sets beside each what it was asked for.
///
/// - Input: 20,000 statements, a partner for every hundredth, `LIMIT 100`; in one run, read by
///   column, and in two, read row by row.
/// - Expected: 200 first rows, on to 1,024, then eight times that: 92 partners in 9,216 rows. For
///   the other eight about 1,000 more would do, and 9,216 are read.
#[test]
fn a_stage_is_as_long_as_all_before_it() {
    for runs in [1, 2] {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            compaction: nrese_engine::CompactionPolicy {
                fanout: 0,
                ..nrese_engine::CompactionPolicy::default()
            },
            ..EngineConfig::default()
        })
        .unwrap();
        for part in [0..19_990, 19_990..20_000] {
            let mut tx = engine.transaction();
            let mut add = |s: String, p: &str, o: String| {
                tx.insert(Quad::new(ex(&s), ex(p), ex(&o), GraphName::DefaultGraph).as_ref());
            };
            for i in part {
                add(format!("s{i}"), "p", format!("o{i}"));
                if i % 100 == 99 {
                    add(format!("s{i}"), "q", "w".to_owned());
                }
                add(format!("z{i}"), "q", "w".to_owned());
            }
            tx.commit().unwrap();
        }
        if runs == 1 {
            engine.compact();
        }
        let text = format!("PREFIX e: <{EX}> SELECT * WHERE {{ ?s e:p ?o . ?s e:q ?w }} LIMIT 100");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let options = QueryOptions {
            index_joins: Some(true),
            ..QueryOptions::default()
        };
        let steps = explain_query(&engine.snapshot(), &query, &options)
            .unwrap()
            .steps;
        let scans = steps.iter().filter(|s| s.operator == "scan");
        let scans: Vec<(bool, u64, Option<u64>)> = scans
            .map(|s| (s.detail.ends_with("(first rows)"), s.rows, s.estimated_rows))
            .collect();
        let expected = [200, 824, 8_192, 9_216].map(|rows| (rows == 200, rows, Some(rows)));
        assert_eq!(scans, expected, "{runs} runs: {steps:#?}");
    }
}

/// Where the first rows bring too few, the pattern is read on in stages, as far as its rows are
/// joined, and EXPLAIN shows each as a scan of its own. With a filter on it, it is read whole: a
/// filter over many rows runs on several threads.
#[test]
fn a_pattern_read_on_after_its_first_rows_is_explained() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..3010 {
        // The last ten nodes, and 3,000 others.
        let node = ex(&match i {
            0..10 => format!("n{}", 2990 + i),
            _ => format!("m{i}"),
        });
        tx.insert(Quad::new(node, ex("late"), ex("x"), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    for (filter, expected) in [
        // To the end of the first 1,024 rows, then the rest.
        ("", vec![("scan", 64), ("scan", 960), ("scan", 1976)]),
        ("FILTER(?s != e:n0)", vec![("scan", 3000), ("filter", 2999)]),
    ] {
        let text = format!(
            "PREFIX e: <{EX}> SELECT * WHERE {{ ?s e:label ?l . ?s e:late ?x {filter} }} LIMIT 10"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let options = QueryOptions {
            index_joins: Some(true),
            ..QueryOptions::default()
        };
        let steps = explain_query(&engine.snapshot(), &query, &options)
            .unwrap()
            .steps;
        // From the first scan on: the operators around the joins stand before it.
        let read: Vec<(&str, u64)> = steps
            .iter()
            .skip_while(|s| s.operator != "scan")
            .filter(|s| ["scan", "filter"].contains(&s.operator.as_str()))
            .map(|s| (s.operator.as_str(), s.rows))
            .collect();
        assert_eq!(read, expected, "{filter}: {steps:#?}");
    }
}

/// A LIMIT without ORDER BY computes an expression, and reads a pattern under an OPTIONAL, for
/// the rows it gives alone.
#[test]
fn limits_stop_an_expression_and_the_pattern_under_an_optional() {
    let engine = engine();
    // The rows given, and those read and computed for them.
    for (query, given, made, binds) in [
        (
            "SELECT ?s (STR(?l) AS ?t) WHERE { ?s e:label ?l } LIMIT 1",
            1,
            1,
            true,
        ),
        (
            "SELECT * WHERE { ?s e:label ?l BIND(STR(?l) AS ?t) } LIMIT 2 OFFSET 3",
            2,
            5,
            true,
        ),
        ("ASK { ?s e:label ?l BIND(STR(?l) AS ?t) }", 1, 1, true),
        (
            "SELECT * WHERE { ?s e:label ?l OPTIONAL { ?s e:kind ?k } } LIMIT 1",
            1,
            1,
            false,
        ),
    ] {
        let text = format!("PREFIX e: <{EX}> {query}");
        let parsed = SparqlParser::new().parse_query(&text).unwrap();
        let explained =
            explain_query(&engine.snapshot(), &parsed, &QueryOptions::default()).unwrap();
        let steps = &explained.steps;
        assert_eq!(explained.rows, given, "{query}: {steps:#?}");
        let made_by = |operator: &str| {
            let step = steps.iter().find(|s| s.operator == operator);
            step.map(|s| s.rows)
        };
        assert_eq!(made_by("limit pushdown"), Some(made), "{query}: {steps:#?}");
        assert_eq!(
            made_by("bind"),
            binds.then_some(made),
            "{query}: {steps:#?}"
        );
        assert!(steps.iter().all(|s| s.rows <= made), "{query}: {steps:#?}");
    }
}

/// A LIMIT, and an ASK, read of a UNION no more than the arms that bring enough rows, and of the
/// first no more rows than they need.
#[test]
fn a_limit_reads_the_arms_of_a_union_that_bring_enough() {
    let engine = engine();
    let arms = "{ ?s e:label ?o } UNION { ?s e:kind ?k }";
    for (query, given, made) in [
        (format!("SELECT * WHERE {{ {arms} }} LIMIT 1"), 1, 1),
        (
            format!("SELECT * WHERE {{ {arms} }} LIMIT 2 OFFSET 3"),
            2,
            5,
        ),
        (
            format!("SELECT * WHERE {{ {arms} BIND(STR(?o) AS ?t) }} LIMIT 1"),
            1,
            1,
        ),
        (format!("ASK {{ {arms} }}"), 1, 1),
    ] {
        let steps = steps(&engine, &query);
        let answer = steps.first().map(|s| s.rows);
        assert_eq!(answer, Some(given), "{query}: {steps:#?}");
        let read = steps.iter().filter(|s| s.operator == "limit pushdown");
        let read: Vec<u64> = read.map(|s| s.rows).collect();
        assert_eq!(read, [made], "{query}: {steps:#?}");
        let second = steps
            .iter()
            .any(|s| s.operator != "union" && s.detail.contains("kind"));
        assert!(!second, "{query}: {steps:#?}");
        assert!(steps.iter().all(|s| s.rows <= made), "{query}: {steps:#?}");
    }
}

/// Spec: SPARQL 1.1 §16.1: SELECT returns the variables it names, `*` all in scope; one a solution
/// leaves unbound is in the results' header, and not in its row (Results JSON §3.2.1, §3.2.2).
/// Whoever reads the answer sees the same under a LIMIT that needs one arm of a UNION alone.
#[test]
fn the_answer_names_the_variables_of_every_arm_of_a_union_under_a_limit() {
    let engine = engine();
    let arms = "{ ?s e:label ?o } UNION { ?s e:kind ?k }";
    for (query, names, bound) in [
        (
            format!("SELECT * {{ {arms} }} LIMIT 1"),
            vec!["k", "o", "s"],
            vec!["o", "s"],
        ),
        (format!("SELECT ?k {{ {arms} }} LIMIT 1"), vec!["k"], vec![]),
        (
            format!("SELECT ?k ?s {{ {arms} }} LIMIT 1"),
            vec!["k", "s"],
            vec!["s"],
        ),
    ] {
        let text = format!("PREFIX e: <{EX}> {query}");
        let parsed = SparqlParser::new().parse_query(&text).unwrap();
        let mut out = Vec::new();
        nrese_sparql::write_results(
            &engine.snapshot(),
            &parsed,
            &QueryOptions::default(),
            nrese_sparql::ResultsFormat::Json,
            None,
            &mut out,
        )
        .unwrap()
        .unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&out).unwrap();
        // In what order `*` names them is open.
        let mut head: Vec<&str> = (answer["head"]["vars"].as_array().unwrap().iter())
            .map(|name| name.as_str().unwrap())
            .collect();
        head.sort_unstable();
        assert_eq!(head, names, "{query}");
        let rows = answer["results"]["bindings"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{query}");
        let mut given: Vec<&String> = rows[0].as_object().unwrap().keys().collect();
        given.sort();
        assert_eq!(given, bound, "{query}");
    }
}

/// docs/ops/config-reference.md, The result cache: a query that shares a part with an earlier one
/// is answered from memory. So is a page far down, and one of a join, where making its rows anew
/// would cost more.
#[test]
fn a_page_far_down_or_of_a_join_reuses_the_expressions_of_the_page_before() {
    let engine = engine();
    for (body, offset) in [
        ("?s e:label ?l", 1000),
        ("?s e:knows ?o . ?o e:label ?l", 0),
        ("{ ?s e:label ?l } UNION { ?s e:kind ?l }", 1000),
        (
            "{ ?s e:knows ?o . ?o e:label ?l } UNION { ?s e:label ?l }",
            0,
        ),
    ] {
        let cache = std::sync::Arc::new(nrese_sparql::ResultCache::new(16 << 20).admitting_all());
        let options = QueryOptions {
            result_cache: Some(cache),
            ..QueryOptions::default()
        };
        let page = |offset: usize| {
            let text = format!(
                "PREFIX e: <{EX}> SELECT ?s (STR(?l) AS ?t) WHERE {{ {body} }} LIMIT 10 OFFSET {offset}"
            );
            let query = SparqlParser::new().parse_query(&text).unwrap();
            explain_query(&engine.snapshot(), &query, &options).unwrap()
        };
        page(offset);
        let next = page(offset + 10);
        assert_eq!(next.rows, 10);
        assert!(
            next.steps
                .iter()
                .any(|s| s.operator == "bind" && s.cache == Some("hit")),
            "{body}: {:#?}",
            next.steps
        );
    }
}

/// Closures by components: `p+` and `p*` through strongly connected components; `COUNT`
/// of a closure from the components' sizes (YAGO q08: 11,432 -> 24 ms).
#[test]
fn closures_run_by_components() {
    let steps = steps(
        &engine(),
        "SELECT (COUNT(*) AS ?n) WHERE { ?a e:knows+ ?b }",
    );
    assert!(steps.iter().any(|s| s.operator == "closure"), "{steps:#?}");
}

/// `COUNT(*)` of a closure is its number of pairs, an end without a name included.
/// `COUNT(DISTINCT *)` is that number only where the query names both ends: an unnamed one is
/// no part of a solution (SPARQL 1.1 §18.5).
#[test]
fn a_closure_is_counted_from_its_size_where_its_pairs_are_the_solutions() {
    let engine = engine();
    for (count, pattern, from_size) in [
        ("*", "?a e:knows+ ?b", true),
        ("*", "?a e:knows+ []", true),
        ("*", "[] e:knows* ?b", true),
        ("DISTINCT *", "?a e:knows+ ?b", true),
        ("DISTINCT *", "?a e:knows+ []", false),
        ("DISTINCT *", "[] e:knows* ?b", false),
    ] {
        let text = format!("SELECT (COUNT({count}) AS ?n) WHERE {{ {pattern} }}");
        let steps = steps(&engine, &text);
        let sized = |s: &PlanStep| s.operator == "closure" && s.detail.starts_with("COUNT of");
        assert_eq!(steps.iter().any(sized), from_size, "{text}: {steps:#?}");
    }
}

/// EXISTS as sets: the pattern evaluated once and semi- or anti-joined in place
/// (DBpedia q13: 25 -> 3.1 ms).
#[test]
fn exists_runs_once_as_a_set() {
    let engine = engine();
    let not = operators(
        &engine,
        "SELECT ?s WHERE { ?s e:kind e:k1 FILTER NOT EXISTS { ?s e:knows e:n5 } }",
    );
    assert!(not.iter().any(|o| o == "anti join"), "{not:?}");
    let exists = operators(
        &engine,
        "SELECT ?s WHERE { ?s e:kind e:k1 FILTER EXISTS { ?s e:knows ?o } }",
    );
    assert!(exists.iter().any(|o| o == "semi join"), "{exists:?}");
}

/// A subquery for distinct solutions starts from the rows it is joined to where these are few
/// beside it, and is evaluated alone where they aren't. What a `BIND` in it gives is compared.
#[test]
fn a_distinct_subquery_starts_from_the_few_rows_it_joins() {
    let engine = engine();
    let friends = "{ SELECT DISTINCT ?s ?f WHERE { ?s e:knows ?f } }";
    let few = steps(
        &engine,
        &format!("SELECT * WHERE {{ ?s e:label \"label number 5\" {friends} }}"),
    );
    assert_eq!(few[0].rows, 3, "{few:#?}");
    assert!(few.iter().all(|s| s.rows <= 3), "{few:#?}");
    // A hundred rows aren't few beside nine thousand statements.
    let hundred: String = (0..100).map(|i| format!("e:n{i} ")).collect();
    let many = steps(
        &engine,
        &format!("SELECT * WHERE {{ VALUES ?s {{ {hundred}}} {friends} }}"),
    );
    assert_eq!(many[0].rows, 300, "{many:#?}");
    assert!(many.iter().any(|s| s.operator == "distinct"), "{many:#?}");
    // Each variable nobody reads by itself: together they would multiply the copies.
    let star = "?s e:knows ?a . ?s e:knows ?b . ?s e:knows ?c";
    let star = format!("?s e:label \"label number 5\" {{ SELECT DISTINCT ?s WHERE {{ {star} }} }}");
    let star = steps(&engine, &format!("SELECT * WHERE {{ {star} }}"));
    assert!(star.iter().all(|s| s.rows <= 3), "{star:#?}");
    let made = "{ SELECT DISTINCT ?s ?v WHERE { ?s e:knows ?o BIND(\"y\" AS ?v) } }";
    let compared =
        format!("SELECT * WHERE {{ VALUES (?s ?v) {{ (e:n5 \"n\") (e:n6 \"y\") }} {made} }}");
    let compared = steps(&engine, &compared);
    assert_eq!(compared[0].rows, 1, "{compared:#?}");
    assert!(compared.iter().all(|s| s.rows <= 6), "{compared:#?}");
}

/// So does an `EXISTS`: a variable that two of its triples share is looked for from the known rows.
#[test]
fn an_exists_starts_from_the_few_rows_it_tests() {
    let engine = engine();
    let both = "?s e:knows ?o . ?t e:knows ?o";
    for (t, not, rows) in [("10", "", 1), ("10", "NOT", 0), ("5", "NOT", 1)] {
        let known = format!("VALUES (?s ?t) {{ (e:n4 e:n{t}) }} FILTER {not} EXISTS {{ {both} }}");
        let steps = steps(&engine, &format!("SELECT * WHERE {{ {known} }}"));
        assert_eq!(steps[0].rows, rows, "{steps:#?}");
        assert!(steps.iter().all(|s| s.rows <= 9), "{steps:#?}");
    }
}

/// Few known rows aren't few where one of them holds most of a property's values, which its average
/// doesn't tell: the pattern is evaluated alone then, as it is beside many rows.
#[test]
fn a_known_node_that_holds_most_values_starts_nothing() {
    let engine = engine();
    let mut tx = engine.transaction();
    let holds = |of: String, what: u32| {
        let what = ex(&format!("n{what}"));
        Quad::new(ex(&of), ex("holds"), what, GraphName::DefaultGraph)
    };
    (0..3000).for_each(|i| assert!(tx.insert(holds("hub".to_owned(), i).as_ref())));
    (0..300).for_each(|i| assert!(tx.insert(holds(format!("n{i}"), i).as_ref())));
    tx.commit().unwrap();
    let both = "FILTER NOT EXISTS { ?s e:holds ?o . ?t e:holds ?o }";
    let own = "{ SELECT DISTINCT ?s ?o WHERE { ?s e:holds ?o } }";
    for (node, how, alone) in [
        ("hub", "EXISTS once", true),
        ("n4", "EXISTS from the rows", false),
    ] {
        let known = format!("SELECT * WHERE {{ VALUES (?s ?t) {{ (e:{node} e:n5) }} {both} }}");
        let shown = steps(&engine, &known);
        assert!(
            shown.iter().any(|s| s.detail.starts_with(how)),
            "{shown:#?}"
        );
        let shown = steps(
            &engine,
            &format!("SELECT * WHERE {{ VALUES ?s {{ e:{node} }} {own} }}"),
        );
        assert_eq!(
            shown.iter().any(|s| s.operator == "distinct"),
            alone,
            "{shown:#?}"
        );
    }
}

/// A known node with many partners starts nothing where the pattern has a smaller start of its own: one
/// statement here, not the thousand partners.
#[test]
fn a_pattern_with_a_small_start_of_its_own_starts_there() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..3000u32 {
        let of = ex(if i < 1000 { "hub" } else { "other" });
        let (what, holds) = (ex(&format!("m{i}")), ex("holds"));
        tx.insert(Quad::new(of, holds, what, GraphName::DefaultGraph).as_ref());
    }
    tx.insert(Quad::new(ex("m1"), ex("rare"), ex("z"), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();
    let own = "{ SELECT DISTINCT ?s ?o WHERE { ?s e:holds ?o . ?o e:rare ?h } }";
    let shown = steps(
        &engine,
        &format!("SELECT * WHERE {{ VALUES ?s {{ e:hub }} {own} }}"),
    );
    assert_eq!(shown[0].rows, 1, "{shown:#?}");
    assert!(shown.iter().all(|s| s.rows <= 3), "{shown:#?}");
}

/// A pattern starts from known rows only where what is read after its first triple is the answer or a check
/// for each row. Else it may read thousands where the pattern alone reads few: of a node of thousands, whose
/// values two groups would reject; where one arm of a union alone hands out the name that says so; of two
/// names that multiply before a third triple ties them; behind a tie of two known names; and for a name
/// twice in one triple, which the index can't look for.
#[test]
fn a_pattern_starts_from_the_rows_only_where_nothing_multiplies() {
    let engine = engine();
    let mut tx = engine.transaction();
    let mut put = |s: String, p: &str, o: String| {
        tx.insert(Quad::new(ex(&s), ex(p), ex(&o), GraphName::DefaultGraph).as_ref());
    };
    put("a".to_owned(), "holds", "z".to_owned());
    (0..3000).for_each(|i| put("a".to_owned(), "holds", format!("leaf{i}")));
    (0..3100).for_each(|i| put("z".to_owned(), "holds", format!("other{i}")));
    put("a".to_owned(), "near", "b".to_owned());
    (0..200).for_each(|i| put(format!("b{i}"), "near", format!("b{}", i + 1)));
    for i in 0..3000u32 {
        put(format!("s{i}"), "mail", format!("m{i}"));
        put(format!("s{i}"), "phone", format!("f{i}"));
        put(format!("s{i}"), "likes", format!("f{i}"));
        put(format!("s{i}"), "met", format!("t{i}"));
    }
    for i in 0..200u32 {
        put(format!("z{i}"), "likes", format!("ff{i}"));
        put(format!("z{i}"), "pals", format!("z{}", i + 1));
        if i < 100 {
            put("s1".to_owned(), "mail", format!("mm{i}"));
            put("s2".to_owned(), "phone", format!("ff{i}"));
        }
    }
    put("s1".to_owned(), "likes", "ff0".to_owned());
    put("s1".to_owned(), "pals", "s2".to_owned());
    put("near".to_owned(), "near", "b5".to_owned());
    (0..10_000).for_each(|i| put("s1".to_owned(), "met", format!("t{i}")));
    (0..14_000).for_each(|i| put(format!("s{i}"), "seen", format!("t{i}")));
    (0..3400).for_each(|i| put(format!("f{i}"), "is", "used".to_owned()));
    tx.commit().unwrap();
    let hub = "?s e:holds ?t . ?t e:holds ?h";
    let arms = format!("{{ {hub} }} UNION {{ ?s e:near ?k }}");
    let two = "?s e:mail ?x . ?t e:phone ?y . ?s e:likes ?y";
    let tie = "?s e:met ?x . ?t e:seen ?x . ?s e:pals ?t";
    let checked = "?s e:phone ?x . ?t e:likes ?x . ?x e:is e:used";
    for (known, out, own, rows, most) in [
        ("?s { e:a }", "?s ?t", hub, 1, 2),
        ("(?s ?t) { (e:a e:z) }", "?s ?t", &*arms, 2, 400),
        ("(?s ?t) { (e:s5 e:s5) }", "?s ?t ?x", checked, 1, 1),
    ] {
        let own = format!("{{ SELECT DISTINCT {out} WHERE {{ {own} }} }}");
        let shown = steps(
            &engine,
            &format!("SELECT * WHERE {{ VALUES {known} {own} }}"),
        );
        assert_eq!(shown[0].rows, rows, "{shown:#?}");
        assert!(shown.iter().all(|s| s.rows <= most), "{shown:#?}");
    }
    let pair = "(?s ?t) { (e:s1 e:s2) }";
    for (known, out, own, rows) in [
        (pair, "?s ?t ?x ?y", two, 101),
        (pair, "?s ?t ?x", tie, 1),
        ("?s { e:b5 }", "?s ?x", "?x ?x ?s", 1),
    ] {
        let own = format!("{{ SELECT DISTINCT {out} WHERE {{ {own} }} }}");
        let shown = steps(
            &engine,
            &format!("SELECT * WHERE {{ VALUES {known} {own} }}"),
        );
        assert_eq!(shown[0].rows, rows, "{shown:#?}");
        // Alone.
        assert!(shown.iter().any(|s| s.operator == "distinct"), "{shown:#?}");
    }
}

/// Over a merge of graphs nothing starts from known rows. Of some graphs the counts that decide it are of
/// all, and statements that a reader can't see would choose the order of the rows; and in no merge is a
/// value looked up, so what only rejects would be read whole.
#[test]
fn a_merge_of_graphs_starts_nothing_from_the_rows() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..3000u32 {
        let graph = GraphName::NamedNode(ex(if i % 2 == 0 { "g1" } else { "g2" }));
        let (of, what) = (ex(&format!("n{i}")), ex(&format!("m{i}")));
        tx.insert(Quad::new(of, ex("holds"), what, graph).as_ref());
    }
    tx.commit().unwrap();
    let own = "{ SELECT DISTINCT ?s ?o WHERE { ?s e:holds ?o } }";
    for (from, alone) in [("FROM e:g1 FROM e:g2", true), ("FROM e:g1", false)] {
        let text = format!("SELECT * {from} WHERE {{ VALUES ?s {{ e:n4 }} {own} }}");
        let shown = steps(&engine, &text);
        let whole = shown.iter().any(|s| s.rows >= 1500);
        assert_eq!((shown[0].rows, whole), (1, alone), "{shown:#?}");
    }
    let text = format!("PREFIX e: <{EX}> SELECT * WHERE {{ VALUES ?s {{ e:n4 }} {own} }}");
    let options = QueryOptions {
        union_default_graph: true,
        ..QueryOptions::default()
    };
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let shown = explain_query(&engine.snapshot(), &query, &options)
        .unwrap()
        .steps;
    let whole = shown.iter().any(|s| s.rows == 3000);
    assert_eq!((shown[0].rows, whole), (1, true), "{shown:#?}");
}

/// A part of the pattern that can only reject a known row is asked before the other is read: nothing holds
/// `e:s` here, which holds forty.
#[test]
fn what_can_only_reject_a_known_row_is_asked_first() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..240u32 {
        let of = ex(&if i < 40 {
            "s".to_owned()
        } else {
            format!("n{i}")
        });
        let (holds, what) = (ex("holds"), ex(&format!("c{i}")));
        tx.insert(Quad::new(of, holds, what, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let own = "{ SELECT DISTINCT ?s ?x WHERE { ?s e:holds ?x . ?h e:holds ?s } }";
    let shown = steps(
        &engine,
        &format!("SELECT * WHERE {{ VALUES ?s {{ e:s }} {own} }}"),
    );
    assert_eq!(shown[0].rows, 0, "{shown:#?}");
    assert!(shown.iter().all(|s| s.rows <= 1), "{shown:#?}");
}

/// A part that hands out no name is tied to nothing, though it may empty the answer alone: such a pattern
/// is evaluated by itself. All fifteen hundred are read where one node is both.
#[test]
fn a_pattern_with_a_part_that_hands_out_no_name_starts_nothing() {
    for both in [0, 1] {
        let engine = engine();
        let mut tx = engine.transaction();
        let mut put = |s: String, p: &str, o: String| {
            tx.insert(Quad::new(ex(&s), ex(p), ex(&o), GraphName::DefaultGraph).as_ref());
        };
        for i in 0..2000u32 {
            put(format!("a{i}"), "is", "one".to_owned());
            put(format!("b{i}"), "is", "other".to_owned());
        }
        (0..1500).for_each(|i| put(format!("n{i}"), "holds", format!("m{i}")));
        (0..both).for_each(|i| put(format!("a{i}"), "is", "other".to_owned()));
        tx.commit().unwrap();
        let own =
            "{ SELECT DISTINCT ?s ?o WHERE { ?s e:holds ?o . ?h e:is e:one . ?h e:is e:other } }";
        let shown = steps(
            &engine,
            &format!("SELECT * WHERE {{ VALUES ?s {{ e:n1 }} {own} }}"),
        );
        assert_eq!(shown[0].rows, both, "{shown:#?}");
        let whole = shown.iter().any(|s| s.rows == 1500);
        assert!(both == 0 || whole, "{shown:#?}");
    }
}

/// Where only the keys of a pattern are asked for, it reads its groups, not its statements: forty here,
/// fewer than looks for three hundred known rows.
#[test]
fn an_exists_with_few_groups_is_evaluated_once() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..12_000u32 {
        let (node, what) = (ex(&format!("n{}", i % 40)), ex(&format!("m{i}")));
        tx.insert(Quad::new(node, ex("many"), what, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let query = "SELECT ?s WHERE { ?s e:kind e:k1 FILTER EXISTS { ?s e:many ?m } }";
    let shown = steps(&engine, query);
    assert_eq!(shown[0].rows, 4, "{shown:#?}");
    assert!(
        shown.iter().any(|s| s.detail.starts_with("EXISTS once")),
        "{shown:#?}"
    );
}

/// Where a subquery for distinct solutions hands out known names only, each value is looked for, however
/// many statements it has. A name it doesn't hand out is its own, though the rows have one of that name.
#[test]
fn a_subquery_of_known_names_reads_none_of_their_statements() {
    let engine = engine();
    let mut tx = engine.transaction();
    for i in 0..6000u32 {
        let (of, what) = (ex(&format!("h{i}")), ex(&format!("c{}", i % 19)));
        tx.insert(Quad::new(of, ex("country"), what, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let known = "VALUES (?c ?h) { (e:c3 e:nobody) (e:c19 e:h1) }";
    let own = "{ SELECT DISTINCT ?c WHERE { ?h e:country ?c } }";
    let shown = steps(&engine, &format!("SELECT * WHERE {{ {known} {own} }}"));
    assert_eq!(shown[0].rows, 1, "{shown:#?}");
    assert!(shown.iter().all(|s| s.rows <= 2), "{shown:#?}");
}

/// An `EXISTS` asks no more than whether each known row holds: also for many rows it reads none of their
/// statements where these are more than the looks cost.
#[test]
fn an_exists_looks_many_rows_up_where_they_have_many_statements() {
    let engine = engine();
    let mut tx = engine.transaction();
    let mut put = |s: u32, p: &str, o: u32| {
        let (s, o) = (ex(&format!("x{s}")), ex(&format!("m{o}")));
        tx.insert(Quad::new(s, ex(p), o, GraphName::DefaultGraph).as_ref());
    };
    for i in 0..400u32 {
        (0..40).for_each(|o| put(i, "likes", o));
        if i < 130 {
            put(i + 300, "size", 1);
        }
    }
    tx.commit().unwrap();
    let query = "SELECT ?x WHERE { ?x e:size e:m1 FILTER EXISTS { ?x e:likes ?m } }";
    let shown = steps(&engine, query);
    assert_eq!(shown[0].rows, 100, "{shown:#?}");
    let looked = |s: &PlanStep| s.detail.starts_with("EXISTS by index looks");
    assert!(shown.iter().any(looked), "{shown:#?}");
}

/// Spec (SPARQL 1.1 §13.3): under `GRAPH ?g` an `EXISTS` is asked of the row's own graph, also where few
/// known rows meet many statements.
#[test]
fn an_exists_under_a_graph_variable_reads_the_rows_graph() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let mut holds = |of: String, what: String, graph: &str| {
        let graph = GraphName::NamedNode(ex(graph));
        tx.insert(Quad::new(ex(&of), ex("holds"), ex(&what), graph).as_ref());
    };
    (10..3000).for_each(|i| holds(format!("n{i}"), format!("m{i}"), "g1"));
    for (graph, of_n5) in [("g1", "a"), ("g2", "b")] {
        holds("n4".to_owned(), "a".to_owned(), graph);
        holds("n5".to_owned(), of_n5.to_owned(), graph);
    }
    for (node, graph) in ["n4", "n5"].iter().flat_map(|n| [(n, "g1"), (n, "g2")]) {
        let (name, graph) = (
            Literal::new_simple_literal(*node),
            GraphName::NamedNode(ex(graph)),
        );
        tx.insert(Quad::new(ex(node), ex("name"), name, graph).as_ref());
    }
    tx.commit().unwrap();
    let both = "FILTER NOT EXISTS { ?s e:holds ?o . ?t e:holds ?o }";
    // Not by a `VALUES`: that is evaluated graph by graph, this reads all graphs at once.
    let known = "?s e:name 'n4' . ?t e:name 'n5'";
    let shown = steps(
        &engine,
        &format!("SELECT ?g {{ GRAPH ?g {{ {known} {both} }} }}"),
    );
    assert_eq!(shown[0].rows, 1, "only g2: {shown:#?}");
}

/// EXPLAIN shows every operator's estimated rows beside its actual ones (the merge
/// checklist's item): the operators the query names and those inside them.
#[test]
fn explain_estimates_every_operator() {
    let engine = engine();
    for query in [
        "SELECT ?k (COUNT(*) AS ?n) WHERE { ?s e:kind ?k } GROUP BY ?k",
        "SELECT (COUNT(*) AS ?n) WHERE { ?s e:kind ?k FILTER NOT EXISTS { ?s e:label ?l } }",
        "SELECT * WHERE { ?a e:knows ?b . ?b e:knows ?c . ?c e:knows ?a }",
        "SELECT ?s WHERE { ?s e:label ?l FILTER(CONTAINS(?l, \"number 12\")) }",
        "SELECT * WHERE { VALUES ?s { e:n1 e:n2 } ?s e:knows ?o . ?o e:label ?l }",
        "SELECT * WHERE { ?s e:knows ?o . ?o e:label ?l } LIMIT 5",
        "SELECT * WHERE { ?s e:label ?l } LIMIT 5",
        "SELECT (COUNT(*) AS ?n) WHERE { ?a e:knows+ ?b }",
        "SELECT ?s WHERE { ?s e:kind e:k1 FILTER NOT EXISTS { ?s e:knows e:n5 } }",
        "SELECT ?s WHERE { ?s e:kind e:k1 FILTER EXISTS { ?s e:knows ?o } }",
        "SELECT ?s ?o WHERE { ?s e:kind e:k1 OPTIONAL { ?s e:knows ?o FILTER(?o != e:n3) } }",
        "SELECT * WHERE { { ?s e:kind e:k1 } UNION { ?s e:kind e:k2 } MINUS { ?s e:knows e:n9 } }",
        "SELECT DISTINCT ?k WHERE { ?s e:kind ?k BIND(STR(?k) AS ?t) } ORDER BY ?t LIMIT 3",
        "SELECT * WHERE { ?s e:kind e:k3 . ?s e:knows/e:knows ?f }",
        "SELECT * WHERE { e:n1 e:knows+ ?f . ?f e:kind e:k2 }",
        "SELECT ?k (AVG(STRLEN(?l)) AS ?m) WHERE { ?s e:kind ?k . ?s e:knows ?o . ?o e:label ?l } GROUP BY ?k",
        "SELECT * WHERE { ?s e:kind e:k1 { SELECT ?s (COUNT(*) AS ?n) WHERE { ?s e:knows ?o } GROUP BY ?s } }",
        "SELECT * WHERE { GRAPH ?g { ?s e:kind ?k } }",
    ] {
        let steps = steps(&engine, query);
        let missing: Vec<&PlanStep> = steps
            .iter()
            .filter(|s| s.estimated_rows.is_none())
            .collect();
        assert!(
            missing.is_empty(),
            "{query}
{missing:#?}"
        );
    }
}

/// EXPLAIN prints one estimate per BGP: the BGP's line shows what its own planning
/// estimated, the estimate of its last step (decided on 14 November;
/// its planning counts shared values that estimate-time planning doesn't).
///
/// - Input: a counted pair (the 3 nodes knowing n2 and the 3 knowing n8, sharing 1), a
///   chain, a star with a constant object, a cycle, and a chain under a LIMIT.
/// - Expected: every BGP line's estimate equals that of the last step under it.
#[test]
fn explain_prints_one_estimate_per_bgp() {
    let engine = engine();
    for query in [
        "SELECT * WHERE { ?s e:knows e:n2 . ?s e:knows e:n8 }",
        "SELECT * WHERE { e:n1 e:knows ?o . ?o e:knows ?p . ?p e:kind ?k }",
        "SELECT * WHERE { ?s e:kind e:k1 . ?s e:knows ?o . ?o e:label ?l }",
        "SELECT * WHERE { ?a e:knows ?b . ?b e:knows ?c . ?c e:knows ?a }",
        "SELECT * WHERE { ?s e:knows ?o . ?o e:label ?l } LIMIT 5",
    ] {
        let plan = steps(&engine, query);
        let mut bgps = 0;
        for (at, bgp) in plan.iter().enumerate().filter(|(_, s)| s.operator == "bgp") {
            bgps += 1;
            let last = plan[at + 1..]
                .iter()
                .take_while(|s| s.depth > bgp.depth)
                .filter(|s| s.depth == bgp.depth + 1 && s.estimated_rows.is_some())
                .last()
                .unwrap_or_else(|| panic!("{query}: no step under its BGP\n{plan:#?}"));
            assert_eq!(
                bgp.estimated_rows, last.estimated_rows,
                "{query}\n{plan:#?}"
            );
        }
        assert_eq!(bgps, 1, "{query}\n{plan:#?}");
    }
}

/// Estimates within their bounds (LUBM-10 materialised, `perf_lab --qerror`: q-error
/// median 15 → 1.00, p90 2,540 → 1.89): a pattern whose variables are all bound keeps at
/// most the rows it checks, a step over non-empty inputs is never estimated at 0, and two
/// single-variable patterns on one variable, read within the BGP's allowance (its plain
/// plan's cost), are estimated by the values they share.
#[test]
fn estimates_never_exceed_their_bounds() {
    let engine = engine();
    // Two patterns: the check `?o e:kind e:k1` keeps at most the 3 rows it checks (it
    // was estimated by the larger pattern, 300).
    let plan = steps(
        &engine,
        "SELECT * WHERE { e:n1 e:knows ?o . ?o e:kind e:k1 }",
    );
    let check = plan
        .iter()
        .find(|s| s.detail.contains("kind") && s.operator != "scan")
        .unwrap_or_else(|| panic!("{plan:#?}"));
    assert!(check.estimated_rows.is_some_and(|e| e <= 3), "{plan:#?}");
    // The 3 nodes knowing n2 (n1, n2971, n2995) and the 3 knowing n8 (n1, n7, n2977)
    // share 1: counted, within the allowance (the plain plan's cost), by the BGP's
    // own planning (its join step; estimate-time planning reads no lists).
    let plan = steps(
        &engine,
        "SELECT * WHERE { ?s e:knows e:n2 . ?s e:knows e:n8 }",
    );
    let join = plan.iter().find(|s| s.operator == "join").unwrap();
    assert_eq!((join.estimated_rows, join.rows), (Some(1), 1), "{plan:#?}");
    for query in [
        "SELECT * WHERE { ?a e:knows ?b . ?b e:knows ?c . ?c e:kind e:k3 . ?a e:kind e:k1 }",
        "SELECT * WHERE { ?s e:kind e:k1 . ?s e:knows ?o . ?o e:kind e:k8 . ?o e:label ?l }",
        "SELECT * WHERE { e:n1 e:knows ?o . ?o e:kind e:k1 }",
    ] {
        let plan = steps(&engine, query);
        let zero: Vec<&PlanStep> = plan
            .iter()
            .filter(|s| s.rows > 0 && s.estimated_rows == Some(0))
            .collect();
        assert!(zero.is_empty(), "{query}\n{zero:#?}");
    }
}

/// The seeks and searches from the root an EXPLAIN detail reports (`… | N seeks, M from the
/// root`, or `… | L lookups (N seeks, M from the root), …`).
fn seeks(detail: &str) -> Option<(u64, u64)> {
    let counts = detail.rsplit_once(" | ")?.1;
    let counts = counts.split_once('(').map_or(counts, |(_, inner)| inner);
    let mut numbers = counts
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u64>().unwrap());
    Some((numbers.next()?, numbers.next()?))
}

/// Seekable cursors (investigation §1 #3): an index join reads the index forward, its
/// keys sorted in the index's order, one search from the root per run; the
/// worst-case-optimal join checks candidates by leapfrog seeks kept across them (LUBM-10
/// q9: 96.9 k searches from the root → 3,573 of 59,766 seeks).
#[test]
fn probes_seek_forward_instead_of_from_the_root() {
    let engine = engine();
    // 27 rows reached in three steps (10 distinct `?c`), their labels probed (3,000).
    let plan = steps(
        &engine,
        "SELECT * WHERE { e:n1 e:knows ?a . ?a e:knows ?b . ?b e:knows ?c . ?c e:label ?l }",
    );
    let probed: Vec<(u64, u64)> = plan
        .iter()
        .filter(|s| s.operator == "index join")
        .filter_map(|s| seeks(&s.detail))
        .collect();
    assert!(probed.iter().any(|&(seeks, _)| seeks >= 8), "{plan:#?}");
    for (seeks, roots) in probed {
        assert!(
            roots * 8 <= seeks.max(8),
            "{seeks} seeks, {roots} from the root"
        );
    }
    let plan = steps(
        &engine,
        "SELECT * WHERE { ?a e:knows ?b . ?b e:knows ?c . ?c e:knows ?a }",
    );
    let order = plan
        .iter()
        .find(|s| s.operator == "wcoj order")
        .unwrap_or_else(|| panic!("{plan:#?}"));
    let (seeks, roots) = seeks(&order.detail).unwrap_or_else(|| panic!("{order:#?}"));
    assert!(roots * 4 <= seeks, "{}", order.detail);
}

/// A selective join in a default graph merged from listed graphs (the dataset's `FROM`, a
/// restricted reader's readable graphs) probes the index as one graph's does, not a
/// scan of every graph's statements (GeoSPARQL over four graphs, `FROM` two of them: a
/// 30 ms scan of the geometries' literals for a 1 ms join). Labels in four graphs, two read.
#[test]
fn joins_over_a_graph_set_probe_the_index() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let graph = |i: u32| GraphName::NamedNode(ex(&format!("g{}", i % 4)));
    for i in 0..3000u32 {
        let node = ex(&format!("n{i}"));
        let next = ex(&format!("n{}", i + 1));
        tx.insert(Quad::new(node.clone(), ex("knows"), next, graph(i)).as_ref());
        let label = Literal::new_simple_literal(format!("label number {i}"));
        tx.insert(Quad::new(node, ex("label"), label, graph(i)).as_ref());
    }
    tx.commit().unwrap();
    let readable = nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            graphs: vec![format!("{EX}g0"), format!("{EX}g1")],
            ..nrese_sparql::GraphPatterns::default()
        },
        ..nrese_sparql::GraphAccess::default()
    };
    for (from, options) in [
        (
            format!("FROM <{EX}g0> FROM <{EX}g1>"),
            QueryOptions::default(),
        ),
        (
            String::new(),
            QueryOptions {
                union_default_graph: true,
                access: Some(std::sync::Arc::new(readable)),
                ..QueryOptions::default()
            },
        ),
    ] {
        let text =
            format!("SELECT * {from} WHERE {{ <{EX}n0> <{EX}knows> ?b . ?b <{EX}label> ?l }}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        let plan = explain_query(&engine.snapshot(), &query, &options).unwrap();
        let used: Vec<(&str, u64)> = plan
            .steps
            .iter()
            .map(|s| (s.operator.as_str(), s.rows))
            .collect();
        assert!(used.contains(&("index join", 1)), "{text}: {used:?}");
    }
}

/// Paths planned with the patterns they are joined to: a path from a constant that
/// reaches few nodes goes first and the large pattern is probed from what it reaches,
/// instead of the pattern being joined whole and the path after it.
#[test]
fn selective_paths_join_first() {
    let steps = steps(
        &engine(),
        "SELECT * WHERE { ?s e:label ?l . e:n1 e:knows? ?s }",
    );
    let planned = steps
        .iter()
        .find(|s| s.operator == "paths ordered with patterns");
    assert!(
        planned.is_some_and(|s| s.detail.starts_with("<http://example.org/n1>") && s.rows == 4),
        "{steps:#?}"
    );
    assert!(
        steps.iter().any(|s| s.operator == "sideways"),
        "the labels probed from the path's rows: {steps:#?}"
    );
}

/// The property-graph mapping's store: 3,000 nodes, each `knows` three others, and every
/// edge reified (RDF 1.2) with a `since` among 1,000 values: 9,000 reifiers.
fn reified_engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let reifies = NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    let mut insert = |s: NamedNode, p: NamedNode, o: nrese_rdf::Term| {
        tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
    };
    for i in 0..3000u32 {
        for (k, step) in [1, 7, 31].into_iter().enumerate() {
            let (a, b) = (ex(&format!("n{i}")), ex(&format!("n{}", (i + step) % 3000)));
            insert(a.clone(), ex("knows"), b.clone().into());
            let r = ex(&format!("r{i}_{k}"));
            let edge = nrese_rdf::Triple::new(a, ex("knows"), b);
            insert(r.clone(), reifies.clone(), edge.into());
            let since = Literal::from(i64::from((i * 3 + k as u32) % 1000));
            insert(r, ex("since"), since.into());
        }
    }
    tx.commit().unwrap();
    engine
}

/// A hop through a triple term costs probes per edge, not a scan of every reifier
/// (review v2 §2.2.1): the joins compose the triple term from the edge's bound parts by one
/// hash probe and probe its reifiers by the index, or take a reifier's triple term apart
/// into the edge; every step keeps to the edges of the start, and nothing is decoded.
/// Without the link the reifiers are a cross product with the edges (27,000 rows here,
/// past 6 GiB on `rdf12-join`), without ids every triple term is decoded.
#[test]
fn a_hop_through_a_triple_term_costs_probes_per_edge() {
    let engine = reified_engine();
    let explain = |query: &str| {
        let text = format!(
            "PREFIX e: <{EX}> PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> {query}"
        );
        let query = SparqlParser::new().parse_query(&text).unwrap();
        explain_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap()
    };
    // Composed: from n1's three edges to their reifiers.
    let hop = explain(
        "SELECT * WHERE { e:n1 e:knows ?b . ?r rdf:reifies <<( e:n1 e:knows ?b )>> . \
         ?r e:since ?s }",
    );
    // Taken apart: from the nine reifiers since 0 to their edges.
    let back = explain(
        "SELECT * WHERE { ?r e:since 0 . ?r rdf:reifies <<( ?a e:knows ?b )>> . \
         ?a e:knows ?b }",
    );
    for (explanation, edges) in [(&hop, 3), (&back, 9)] {
        assert_eq!(explanation.rows, edges);
        assert!(
            explanation
                .steps
                .iter()
                .any(|s| s.operator == "triple term join" && s.rows == edges),
            "{:#?}",
            explanation.steps
        );
        let widest = explanation.steps.iter().map(|s| s.rows).max();
        assert_eq!(widest, Some(edges), "{:#?}", explanation.steps);
        assert_eq!(explanation.decoded, 0, "{:#?}", explanation.steps);
    }
    // Without the edge in the pattern the reifiers are read, but on ids.
    let reifiers = explain("SELECT * WHERE { ?r rdf:reifies <<( e:n1 e:knows ?b )>> }");
    assert_eq!(reifiers.rows, 3);
    assert_eq!(reifiers.decoded, 0, "{:#?}", reifiers.steps);
}

/// Plan parts cached and shared across queries (the result cache, QLever's level): a
/// query whose join another query computed before, under other variable names, gets the
/// join from the cache, and EXPLAIN marks it; the answer is the one computed afresh. The
/// same join alone under other names is answered from the cache too.
#[test]
fn parts_are_shared_across_queries_through_the_result_cache() {
    let engine = engine();
    let cache = std::sync::Arc::new(nrese_sparql::ResultCache::new(16 << 20).admitting_all());
    let cached = QueryOptions {
        result_cache: Some(std::sync::Arc::clone(&cache)),
        ..QueryOptions::default()
    };
    let run = |query: &str, options: &QueryOptions| {
        let text = format!("PREFIX e: <{EX}> {query}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        explain_query(&engine.snapshot(), &query, options).unwrap()
    };
    run(
        "SELECT ?a ?b WHERE { ?a e:knows ?b . ?b e:kind e:k3 }",
        &cached,
    );
    let renamed = "SELECT ?p ?q WHERE { ?p e:knows ?q . ?q e:kind e:k3 }";
    let hits = cache.stats().hits;
    assert_eq!(
        run(renamed, &cached).rows,
        run(renamed, &QueryOptions::default()).rows
    );
    assert!(cache.stats().hits > hits, "{:?}", cache.stats());
    let shared = "SELECT ?x (COUNT(?l) AS ?n) WHERE { ?x e:knows ?y . ?y e:kind e:k3 . ?x e:label ?l } GROUP BY ?x";
    let explanation = run(shared, &cached);
    let hit = explanation.steps.iter().find(|s| s.cache == Some("hit"));
    assert!(
        hit.is_some_and(|s| s.rows == 900),
        "the join of knows and kind from the cache: {:#?}",
        explanation.steps
    );
    assert_eq!(explanation.rows, run(shared, &QueryOptions::default()).rows);
}

/// DBpedia core q02's shape, `?p :birthPlace :Berlin ; :name ?n ; :birthDate ?d`, plans
/// the same on every run, from the first query on a fresh store: the constant first, then
/// index joins, the estimate the same each time (main: 2.0-2.1 ms; v2 ran 3.3-7.5 ms while
/// the characteristic sets were built beside the queries, release gate 14 Oct 2026). 4,000
/// persons born in 40 cities, all with a birth date, six in seven with a name: 85 born in
/// `city0` have one; the estimate within a quarter of that.
#[test]
fn a_star_from_a_constant_plans_alike_from_the_first_run() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let mut add = |s: String, p: &str, o: nrese_rdf::Term| {
        tx.insert(Quad::new(ex(&s), ex(p), o, GraphName::DefaultGraph).as_ref());
    };
    for i in 0..4_000 {
        let person = format!("person{i}");
        let city = ex(&format!("city{}", i % 40));
        add(person.clone(), "birthPlace", city.into());
        let date = Literal::new_simple_literal(format!("19{:02}", i % 100));
        add(person.clone(), "birthDate", date.into());
        if i % 7 != 0 {
            let name = Literal::new_simple_literal(format!("p{i}"));
            add(person, "name", name.into());
        }
    }
    tx.commit().unwrap();
    let query = "SELECT * WHERE { ?p e:birthPlace e:city0 ; e:name ?n ; e:birthDate ?d }";
    let plan = |steps: Vec<PlanStep>| -> Vec<(String, String, Option<u64>, u64)> {
        steps
            .into_iter()
            .map(|s| (s.operator, s.detail, s.estimated_rows, s.rows))
            .collect()
    };
    let first = plan(steps(&engine, query));
    let bgp = first.iter().position(|s| s.0 == "bgp").expect("a bgp");
    let operators: Vec<&str> = first[bgp + 1..].iter().map(|s| s.0.as_str()).collect();
    assert_eq!(
        operators,
        ["scan", "index join", "index join"],
        "{first:#?}"
    );
    assert!(first[bgp + 1].1.contains("birthPlace"), "{first:#?}");
    assert_eq!(first[bgp].3, 85);
    assert!(
        first[bgp].2.is_some_and(|e| (68..=106).contains(&e)),
        "{first:#?}"
    );
    for _ in 0..3 {
        assert_eq!(plan(steps(&engine, query)), first);
    }
}
