//! A CONSTRUCT over what a few roots reach must be bounded by what they reach, not by
//! the roots times the graph: an answer of a thousand triples is refused today under a
//! budget it fits a hundred times over.
use std::collections::BTreeSet;

use nrese_engine::Engine;
use nrese_exec::Envelope;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, Triple};
use nrese_sparql::{QueryOptions, QueryResults, Resources, evaluate_query, explain_query};
use nrese_sparql_syntax::SparqlParser;

const EX: &str = "http://example.org/";
/// Trees in the graph: 30,000 trees of 10 triples each, 300,000 triples in all.
const TREES: usize = 30_000;
/// The query's memory budget: 8 MiB. The answer of 1,000 triples (4 columns of 8 bytes
/// per solution) takes well under 1 MiB; one root times the graph (300,000 rows of 4
/// columns) does not fit, and 100 roots times the graph far less.
const BUDGET: usize = 8 << 20;

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

/// Tree `t`: its root `r{t}` has three children (`ex:child`) and a label; each child has
/// two grandchildren. Ten triples, all reachable from the root, none from another tree.
fn tree(t: usize) -> Vec<Triple> {
    let root = iri(&format!("r{t}"));
    let mut triples = vec![Triple::new(
        root.clone(),
        iri("label"),
        Literal::new_simple_literal(format!("tree {t}")),
    )];
    for c in 0..3 {
        let child = iri(&format!("r{t}c{c}"));
        triples.push(Triple::new(root.clone(), iri("child"), child.clone()));
        for g in 0..2 {
            triples.push(Triple::new(
                child.clone(),
                iri("child"),
                iri(&format!("r{t}c{c}g{g}")),
            ));
        }
    }
    triples
}

fn data() -> Engine {
    data_of(TREES)
}

/// Graph `ex:g` of `trees` trees ([`tree`]).
fn data_of(trees: usize) -> Engine {
    data_in(trees, GraphName::NamedNode(iri("g")))
}

/// `trees` trees ([`tree`]) in `graph`.
fn data_in(trees: usize, graph: GraphName) -> Engine {
    let engine = Engine::new(Default::default()).unwrap();
    let mut tx = engine.transaction();
    for t in 0..trees {
        for triple in tree(t) {
            let quad: Quad = triple.in_graph(graph.clone());
            tx.insert(quad.as_ref());
        }
    }
    tx.commit().unwrap();
    engine
}

/// Runs `where_body` inside `GRAPH ex:g` as the brief's CONSTRUCT under [`BUDGET`]. Prints
/// a refusal's message (the rows it asked for) before failing on it.
fn construct(engine: &Engine, where_body: &str) -> BTreeSet<Triple> {
    construct_within(engine, where_body, BUDGET)
}

/// [`construct`] under a budget of `budget` bytes.
fn construct_within(engine: &Engine, where_body: &str, budget: usize) -> BTreeSet<Triple> {
    let text = format!(
        "PREFIX ex: <{EX}> CONSTRUCT {{ ?s ?p ?o }} WHERE {{ GRAPH ex:g {{ {where_body} }} }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let options = QueryOptions {
        resources: Resources {
            memory: Envelope::new(Some(budget), None),
            ..Default::default()
        },
        ..Default::default()
    };
    match evaluate_query(&engine.snapshot(), &query, &options) {
        Ok(QueryResults::Graph(triples)) => {
            triples.map(|t| t.unwrap_or_else(|e| refused(e))).collect()
        }
        Ok(_) => panic!("CONSTRUCT returns a graph"),
        Err(e) => refused(e),
    }
}

fn refused(e: impl std::fmt::Display) -> ! {
    println!("REFUSAL: {e}");
    panic!("refused: {e}")
}

/// What roots `0..roots` reach: their trees' triples, from the data's own construction.
fn reached(roots: usize) -> BTreeSet<Triple> {
    (0..roots).flat_map(tree).collect()
}

fn values(roots: usize) -> String {
    (0..roots).map(|t| format!("ex:r{t} ")).collect()
}

// Spec: SPARQL 1.1 §9.3 (`*` paths) and §16.2 (CONSTRUCT): the answer is the triples whose
// subject a root reaches, here 100 trees of 10 triples. A budget bounds what a query holds;
// this answer fits it more than a hundred times over, so it must be given.
#[test]
fn construct_over_a_hundred_roots_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        &format!(
            "VALUES ?root {{ {} }} ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
            values(100)
        ),
    );
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    for named in [
        Triple::new(iri("r0"), iri("child"), iri("r0c0")),
        Triple::new(iri("r57c2"), iri("child"), iri("r57c2g1")),
        Triple::new(
            iri("r99"),
            iri("label"),
            Literal::new_simple_literal("tree 99"),
        ),
    ] {
        assert!(got.contains(&named), "missing {named:?}");
    }
    assert!(
        !got.contains(&Triple::new(iri("r100"), iri("child"), iri("r100c0"))),
        "root 100 is not asked for"
    );
    assert_eq!(got, reached(100));
}

// Spec: as above, for one root in VALUES: its 10 triples. Beside the hundred-root case it
// shows whether the rows asked for grow with the number of roots.
#[test]
fn construct_over_one_root_in_values_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        "VALUES ?root { ex:r0 } ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
    );
    assert_eq!(got, reached(1));
}

// Spec: as above, for one root written into the path itself, no VALUES. Beside the VALUES
// cases it shows whether a VALUES joined late is the cause.
#[test]
fn construct_from_a_fixed_root_answers_within_its_reach() {
    let engine = data();
    let got = construct(&engine, "ex:r0 (ex:any|!ex:any)* ?s . ?s ?p ?o .");
    assert_eq!(got, reached(1));
}

// Spec: as for a hundred roots, with the triple pattern in an OPTIONAL. A reached node with
// no triples leaves ?p and ?o unbound, and CONSTRUCT skips such a template triple (SPARQL
// 1.1 §16.2), so the answer is the same 1,000 triples. This is the rewrite a user can run.
#[test]
fn construct_over_a_hundred_roots_with_optional_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        &format!(
            "VALUES ?root {{ {} }} ?root (ex:any|!ex:any)* ?s . OPTIONAL {{ ?s ?p ?o }}",
            values(100)
        ),
    );
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    assert_eq!(got, reached(100));
}

// Spec: as for T1, with the path and the triple pattern in each branch of a UNION after the
// VALUES. Each branch is a join group evaluated from the VALUES rows (`eval_from`), not on its
// own; the second branch matches nothing, so the answer is the first's 1,000 triples.
#[test]
fn construct_over_a_hundred_roots_in_a_union_branch_answers_within_its_reach() {
    let engine = data();
    let got = construct(
        &engine,
        &format!(
            "VALUES ?root {{ {} }} {{ ?root (ex:any|!ex:any)* ?s . ?s ?p ?o . }} \
             UNION {{ ?root ex:none ?s . ?s ?p ?o . }}",
            values(100)
        ),
    );
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    assert_eq!(got, reached(100));
}

/// The server's default query budget, 4 GiB (`nrese-server`'s `DEFAULT_QUERY_MEMORY_BYTES`,
/// which this crate can't name).
const DEFAULT_BUDGET: usize = 4 << 30;
/// Trees for the whole shape at the default budget: 70,000 trees, 700,000 triples. 100
/// roots times the graph is 70,000,000 rows of 4 columns, over the 67,108,864 that 4 GiB
/// holds at 64 bytes a row.
const WIDE_TREES: usize = 70_000;

// Spec: as for T1, on a graph of 700,000 triples under the server's default budget: the
// written query with 100 roots answers their 1,000 triples.
#[test]
fn construct_over_a_hundred_roots_answers_under_the_default_budget() {
    let engine = data_of(WIDE_TREES);
    let got = construct_within(
        &engine,
        &format!(
            "VALUES ?root {{ {} }} ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
            values(100)
        ),
        DEFAULT_BUDGET,
    );
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    for named in [
        Triple::new(iri("r3"), iri("child"), iri("r3c1")),
        Triple::new(iri("r99c0"), iri("child"), iri("r99c0g0")),
    ] {
        assert!(got.contains(&named), "missing {named:?}");
    }
    assert_eq!(got, reached(100));
}

// Spec: as above with one root: its 10 triples. One root times the graph fits the default
// budget, so this guards the answer before and after a change of join order.
#[test]
fn construct_over_one_root_answers_under_the_default_budget() {
    let engine = data_of(WIDE_TREES);
    let got = construct_within(
        &engine,
        "VALUES ?root { ex:r0 } ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
        DEFAULT_BUDGET,
    );
    assert_eq!(got, reached(1));
}

/// A small default graph for the join-order guards: `ex:x{i} ex:p ex:y{i}`,
/// `ex:y{i} ex:q ex:z{i}` and `ex:x{i} ex:rank i` for i in 1..=3, and three
/// `ex:u{j} ex:r ex:v{j}` that share nothing with them.
fn small() -> Engine {
    let engine = Engine::new(Default::default()).unwrap();
    let mut tx = engine.transaction();
    let mut add = |s: String, p: &str, o: nrese_rdf::Term| {
        let quad = Quad::new(iri(&s), iri(p), o, GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    };
    for i in 1..=3 {
        add(format!("x{i}"), "p", iri(&format!("y{i}")).into());
        add(format!("y{i}"), "q", iri(&format!("z{i}")).into());
        add(format!("x{i}"), "rank", Literal::from(i as i64).into());
        add(format!("u{i}"), "r", iri(&format!("v{i}")).into());
    }
    tx.commit().unwrap();
    engine
}

/// The `?x` of each solution of `query` over [`small`], in the order given.
fn select_x(engine: &Engine, query: &str) -> Vec<String> {
    select_within(engine, query, &["x"], None)
        .into_iter()
        .map(|mut row| row.remove(0))
        .collect()
}

/// The values of `vars` in each solution of `query`, in the order given, under `budget`
/// bytes if any. Prints a refusal's message before failing on it.
fn select_within(
    engine: &Engine,
    query: &str,
    vars: &[&str],
    budget: Option<usize>,
) -> Vec<Vec<String>> {
    let query = SparqlParser::new()
        .parse_query(&format!("PREFIX ex: <{EX}> {query}"))
        .unwrap();
    let options = match budget {
        None => QueryOptions::default(),
        Some(bytes) => QueryOptions {
            resources: Resources {
                memory: Envelope::new(Some(bytes), None),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let row = |s: nrese_sparql::QuerySolution| -> Vec<String> {
        vars.iter()
            .map(|v| s.get(*v).map(ToString::to_string).unwrap_or_default())
            .collect()
    };
    match evaluate_query(&engine.snapshot(), &query, &options) {
        Ok(QueryResults::Solutions(solutions)) => solutions
            .map(|s| row(s.unwrap_or_else(|e| refused(e))))
            .collect(),
        Ok(_) => panic!("SELECT returns solutions"),
        Err(e) => refused(e),
    }
}

/// The steps of `query`'s EXPLAIN over [`small`], each as its operator and detail, and its
/// row count.
fn explained(query: &str) -> (Vec<(String, String)>, u64) {
    let text = format!("PREFIX ex: <{EX}> {query}");
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explained = explain_query(&small().snapshot(), &query, &QueryOptions::default()).unwrap();
    let rows = explained.rows;
    let steps: Vec<(String, String)> = (explained.steps.into_iter())
        .map(|step| (step.operator, step.detail))
        .collect();
    println!("steps: {steps:?}");
    (steps, rows)
}

// Spec: a join group takes next the first input, in written order, that shares a variable
// with the rows so far. After the VALUES both `ex:p+` and `ex:rank+` share ?x: `ex:p+`, written
// first, goes first, then `ex:rank+`, then `ex:q+`, which shares ?y only once `ex:p+` bound it.
// Checked through EXPLAIN: the three paths in that order, each followed from bound values.
#[test]
fn a_connected_join_group_keeps_its_written_order() {
    let (steps, rows) = explained(
        "SELECT * WHERE { VALUES ?x { ex:x1 ex:x2 } ?x ex:p+ ?y . ?x ex:rank+ ?k . ?y ex:q+ ?z }",
    );
    let paths: Vec<&str> = (steps.iter())
        .filter(|(operator, _)| operator == "path")
        .map(|(_, detail)| detail.as_str())
        .collect();
    assert_eq!(rows, 2, "x1 and x2 each reach one ?y, one ?k and one ?z");
    assert_eq!(paths.len(), 3, "three path steps: {paths:?}");
    for (path, local) in paths.iter().zip(["p", "rank", "q"]) {
        assert!(
            path.contains(&format!("ex:{local})")) || path.contains(&format!("/{local}>")),
            "{local} in {paths:?}"
        );
    }
    assert!(
        paths.iter().all(|d| d.contains("bound values")),
        "{paths:?}"
    );
}

// Spec: SPARQL 1.1 §18.5 (Join): a group with an input that shares no variable with any
// other still answers, as the cross product: x1 with y1 and x2 with y2, each with every one
// of the three `ex:r` statements, so 6 solutions, each pair once.
#[test]
fn a_join_group_with_no_connected_input_left_answers_by_cross_product() {
    let engine = small();
    let mut got = select_within(
        &engine,
        "SELECT * WHERE { VALUES ?x { ex:x1 ex:x2 } ?u ex:r ?v . ?x ex:p+ ?y }",
        &["x", "y", "u"],
        None,
    );
    got.sort();
    let mut expected = Vec::new();
    for i in 1..=2 {
        for j in 1..=3 {
            let local = [format!("x{i}"), format!("y{i}"), format!("u{j}")];
            expected.push(local.iter().map(|l| iri(l).to_string()).collect::<Vec<_>>());
        }
    }
    expected.sort();
    assert_eq!(got, expected);
}

// Spec: an ORDER BY inside a join group fixes its rows' order (the `ordered` branch keeps the
// written order). The ordered subquery comes first, then a VALUES that crosses, then a path
// that would connect: the VALUES is joined before the path (EXPLAIN), and the ?x of the answer
// follow the subquery's descending rank.
#[test]
fn an_order_by_inside_keeps_the_written_order() {
    let query = "SELECT * WHERE { { SELECT ?x WHERE { ?x ex:rank ?r } ORDER BY DESC(?r) } \
                 VALUES ?k { 1 2 } ?x ex:p+ ?y }";
    let (steps, _) = explained(query);
    let at = |operator: &str| steps.iter().position(|(o, _)| o == operator);
    let (values, path) = (at("values"), at("path"));
    assert!(values.is_some() && path.is_some(), "{steps:?}");
    assert!(values < path, "the VALUES before the path: {steps:?}");
    let engine = small();
    let got = select_x(&engine, query);
    assert_eq!(got.len(), 6, "3 ?x times 2 ?k: {got:?}");
    let mut runs = got.clone();
    runs.dedup();
    let expected: Vec<String> = ["x3", "x2", "x1"]
        .iter()
        .map(|x| format!("<{EX}{x}>"))
        .collect();
    assert_eq!(
        runs, expected,
        "rows grouped in the subquery's order: {got:?}"
    );
}

/// The hundred-root group in the default graph, for a consumer that ignores duplicates.
fn hundred_roots_group() -> String {
    format!(
        "VALUES ?root {{ {} }} ?root (ex:any|!ex:any)* ?s . ?s ?p ?o .",
        values(100)
    )
}

// Spec: SPARQL 1.1 §18.5 (DISTINCT): the distinct ?s ?p ?o that 100 roots reach are their
// 1,000 triples. Under the server's default budget it must answer: DISTINCT over a join is
// evaluated as a set (`eval_set`), and that fold must not cross VALUES with the graph.
#[test]
fn distinct_over_a_hundred_roots_answers_under_the_default_budget() {
    let engine = data_in(WIDE_TREES, GraphName::DefaultGraph);
    let rows = select_within(
        &engine,
        &format!(
            "SELECT DISTINCT ?s ?p ?o WHERE {{ {} }}",
            hundred_roots_group()
        ),
        &["s", "p", "o"],
        Some(DEFAULT_BUDGET),
    );
    assert_eq!(rows.len(), 1000, "each distinct row once");
    let got: BTreeSet<String> = rows.into_iter().map(|row| row.join(" ")).collect();
    let expected: BTreeSet<String> = reached(100)
        .into_iter()
        .map(|t| format!("{} {} {}", t.subject, t.predicate, t.object))
        .collect();
    assert_eq!(got.len(), 1000, "100 roots reach 10 triples each");
    assert_eq!(got, expected);
}

// Spec: SPARQL 1.1 §18.5 (Group, Aggregation): grouped by ?s and ?p, COUNT(DISTINCT ?o) is
// the number of objects per reached subject and predicate: a root has 1 label and 3 children,
// a child 2 children; 5 groups a root, 500 for 100 roots. A duplicate-insensitive aggregate
// takes the set fold too.
#[test]
fn group_by_over_a_hundred_roots_answers_under_the_default_budget() {
    let engine = data_in(WIDE_TREES, GraphName::DefaultGraph);
    let rows = select_within(
        &engine,
        &format!(
            "SELECT ?s ?p (COUNT(DISTINCT ?o) AS ?n) WHERE {{ {} }} GROUP BY ?s ?p",
            hundred_roots_group()
        ),
        &["s", "p", "n"],
        Some(DEFAULT_BUDGET),
    );
    assert_eq!(rows.len(), 500, "one row a group");
    let got: BTreeSet<(String, String, String)> = (rows.into_iter())
        .map(|mut row| (row.remove(0), row.remove(0), row.remove(0)))
        .collect();
    let group = |s: String, p: &str, n: i64| (s, iri(p).to_string(), Literal::from(n).to_string());
    let mut expected = BTreeSet::new();
    for t in 0..100 {
        let root = iri(&format!("r{t}")).to_string();
        expected.insert(group(root.clone(), "label", 1));
        expected.insert(group(root, "child", 3));
        for c in 0..3 {
            expected.insert(group(iri(&format!("r{t}c{c}")).to_string(), "child", 2));
        }
    }
    assert_eq!(got.len(), 500, "5 groups per root");
    assert_eq!(got, expected);
}

// Spec: SPARQL 1.1 §18.5 (DISTINCT over a join): the set fold keeps each join key, whatever
// order it takes the inputs in. Written as a pattern, then a VALUES that shares nothing with
// it, then a path that links both: x1 reaches y1 (q z1), x2 reaches y2 (q z2), so the
// distinct ?z are z1 and z2, not z3 as well. A fold that kept only what the consumer reads
// would lose ?x and ?y and cross the three.
#[test]
fn a_set_join_keeps_its_join_keys_in_any_order() {
    let engine = small();
    let rows = select_within(
        &engine,
        "SELECT DISTINCT ?z WHERE { ?y ex:q ?z . VALUES ?x { ex:x1 ex:x2 } ?x ex:p+ ?y }",
        &["z"],
        None,
    );
    assert_eq!(rows.len(), 2, "each distinct ?z once: {rows:?}");
    let got: BTreeSet<String> = rows.into_iter().map(|mut row| row.remove(0)).collect();
    let expected: BTreeSet<String> = ["z1", "z2"].iter().map(|z| iri(z).to_string()).collect();
    assert_eq!(got, expected);
}

/// SELECT `query` over an empty store with federation off: the number of its rows, or the
/// error that failed it.
fn outcome(query: &str) -> Result<usize, String> {
    outcome_in(&Engine::new(Default::default()).unwrap(), query)
}

/// [`outcome`] over `engine`.
fn outcome_in(engine: &Engine, query: &str) -> Result<usize, String> {
    let parsed = SparqlParser::new().parse_query(query).unwrap();
    let options = QueryOptions::default();
    assert!(options.services.is_none(), "setup: federation is on");
    match evaluate_query(&engine.snapshot(), &parsed, &options) {
        Err(e) => Err(e.to_string()),
        Ok(QueryResults::Solutions(solutions)) => solutions
            .map(|row| row.map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()
            .map(|rows| rows.len()),
        Ok(_) => panic!("SELECT returns solutions"),
    }
}

/// A subquery whose SERVICE calls `<urn:endpoint>`, with `silent` before the endpoint.
fn service_subquery(silent: &str) -> String {
    format!("{{ SELECT ?y WHERE {{ SERVICE {silent}<urn:endpoint> {{ ?y <urn:p> <urn:o> }} }} }}")
}

/// Asserts that `query` fails with the SERVICE call's error.
fn fails_at_the_service(query: &str) {
    fails_at_the_service_in(&Engine::new(Default::default()).unwrap(), query);
}

/// [`fails_at_the_service`] over `engine`.
fn fails_at_the_service_in(engine: &Engine, query: &str) {
    match outcome_in(engine, query) {
        Err(e) => assert!(e.contains("SERVICE"), "{e}"),
        Ok(rows) => panic!("answered {rows} rows without the endpoint: {query}"),
    }
}

// Spec: SPARQL 1.1 Federated Query §4: a SERVICE without SILENT whose call fails makes the
// query fail; §18.5: a join is of its inputs' solutions, each evaluated. The two VALUES give
// ?x different values, so the join has no rows; the subquery between them calls an endpoint
// that federation being off can't reach: the query fails. With SILENT the failed call is one
// empty solution, and the join has no rows.
#[test]
fn a_required_service_between_values_that_share_no_row_fails_the_query() {
    let query = |silent| {
        let sub = service_subquery(silent);
        format!("SELECT ?x ?y WHERE {{ VALUES ?x {{ 1 }} {sub} VALUES ?x {{ 2 }} }}")
    };
    assert_eq!(outcome(&query("SILENT ")), Ok(0), "SILENT: no rows");
    fails_at_the_service(&query(""));
}

// Spec: as above, with the two VALUES written first: the order the inputs are written in
// doesn't change whether the SERVICE is called.
#[test]
fn a_required_service_after_values_that_share_no_row_fails_the_query() {
    let sub = service_subquery("");
    fails_at_the_service(&format!(
        "SELECT ?x ?y WHERE {{ VALUES ?x {{ 1 }} VALUES ?x {{ 2 }} {sub} }}"
    ));
}

/// `triples` (subject, predicate, object, each `ex:` local names) in the default graph.
fn store(triples: impl IntoIterator<Item = (String, &'static str, String)>) -> Engine {
    let engine = Engine::new(Default::default()).unwrap();
    let mut tx = engine.transaction();
    for (s, p, o) in triples {
        let quad = Quad::new(iri(&s), iri(p), iri(&o), GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

// Spec: SPARQL 1.1 §18.5 (an unbound ?x joins with any value) and §9.3 (`+` paths): on the
// chain v0 ex:p v1 … v2046 ex:p v2047, the ?x that reach v1 are v0 alone, so the answer is
// one row. The chain's whole closure is 2,096,128 pairs, 32 MiB of two columns, over the
// 8 MiB budget: it answers only if the path is followed from ?s's one value.
#[test]
fn a_path_whose_end_is_unbound_in_values_is_followed_from_its_other_end() {
    let engine = store((1..2048).map(|i| (format!("v{}", i - 1), "p", format!("v{i}"))));
    let got = select_within(
        &engine,
        "SELECT ?x ?s WHERE { VALUES ?x { UNDEF } VALUES ?s { ex:v1 } ?x ex:p+ ?s }",
        &["x", "s"],
        Some(BUDGET),
    );
    assert_eq!(
        got,
        vec![vec![iri("v0").to_string(), iri("v1").to_string()]]
    );
}

/// The `ex:r` successors of `ex:b` in [`a_sequence_path_selects_before_an_unrelated_path`]:
/// 400,000, so its `ex:r+` rows (three columns) take 9.6 MB, over the 8 MiB budget.
const FAN_OUT: usize = 400_000;

// Spec: SPARQL 1.1 §9.3 (sequence and `+` paths) and §18.5: a and b reach a1 and b1 by ex:p;
// only a1 has ex:q ex:ok, so ?x is a alone, and a's one ex:r successor gives one row. b's
// 400,000 ex:r successors don't fit the 8 MiB budget: it answers only if the sequence's
// second step (joined to the first through the node between them) selects a before ex:r+
// is followed.
#[test]
fn a_sequence_path_selects_before_an_unrelated_path() {
    let named = [
        ("a", "p", "a1"),
        ("a1", "q", "ok"),
        ("b", "p", "b1"),
        ("a", "r", "za"),
    ];
    let fan = (0..FAN_OUT).map(|i| ("b".to_owned(), "r", format!("n{i}")));
    let engine = store(
        (named.into_iter())
            .map(|(s, p, o)| (s.to_owned(), p, o.to_owned()))
            .chain(fan),
    );
    let got = select_within(
        &engine,
        "SELECT ?x ?z WHERE { VALUES ?x { ex:a ex:b } ?x ex:p+/ex:q ex:ok . ?x ex:r+ ?z }",
        &["x", "z"],
        Some(BUDGET),
    );
    assert_eq!(got, vec![vec![iri("a").to_string(), iri("za").to_string()]]);
}

// Spec: SPARQL 1.1 Federated Query §4 and §18.5, as above: the subquery names its endpoint
// itself (VALUES ?e), so it calls it whatever rows the outer join has; federation is off, so
// the query fails. With SILENT the failed call is one empty solution, and the outer VALUES
// share no row: no rows.
#[test]
fn a_subquery_that_names_its_endpoint_calls_it_beside_values_that_share_no_row() {
    let query = |silent| {
        format!(
            "SELECT ?x ?y WHERE {{ VALUES ?x {{ 1 }} {{ SELECT ?y WHERE {{ \
             VALUES ?e {{ <urn:endpoint> }} SERVICE {silent}?e {{ ?y <urn:p> <urn:o> }} }} }} \
             VALUES ?x {{ 2 }} }}"
        )
    };
    assert_eq!(outcome(&query("SILENT ")), Ok(0), "SILENT: no rows");
    fails_at_the_service(&query(""));
}

// Spec: SPARQL 1.1 §18.6 (EXISTS is evaluated for each solution of the pattern it filters)
// and Federated Query §4. Over `ex:a ex:p ex:b` and `ex:c ex:p ex:d`, the group's own row
// (?y = ex:d) meets ex:c's path pair, so its FILTER EXISTS runs for it and calls the
// endpoint, which federation being off can't reach: the query fails. With SILENT the EXISTS
// holds, and ?x = ex:c meets VALUES ?x { ex:a } in no row.
#[test]
fn a_filter_exists_service_in_a_group_is_called_for_the_groups_own_rows() {
    let engine = store([
        ("a".to_owned(), "p", "b".to_owned()),
        ("c".to_owned(), "p", "d".to_owned()),
    ]);
    let query = |silent| {
        format!(
            "PREFIX ex: <{EX}> SELECT ?x ?y WHERE {{ VALUES ?x {{ UNDEF }} ?x ex:p+ ?y . \
             {{ VALUES ?y {{ ex:d }} FILTER EXISTS {{ SERVICE {silent}<urn:endpoint> \
             {{ ?z ex:q ex:o }} }} }} VALUES ?x {{ ex:a }} }}"
        )
    };
    assert_eq!(
        outcome_in(&engine, &query("SILENT ")),
        Ok(0),
        "SILENT: no rows"
    );
    fails_at_the_service_in(&engine, &query(""));
}

// Spec: SPARQL 1.1 §18.2.1 (the variables in scope of a group include those of its SERVICE),
// §18.6 (FILTER EXISTS runs for each solution of the group it filters) and Federated Query §4.
// The UNION's first branch has no rows but ?y in scope (from its SILENT SERVICE); the second
// gives ?x = 1. The last group's own row (?x = 2) reads ?y, which the rows so far may carry, so
// the group is evaluated on its own and its EXISTS calls <urn:required>, which federation being
// off can't reach: the query fails. With that last SERVICE SILENT: ?x 1 against 2, no rows.
#[test]
fn a_required_service_after_an_empty_union_branch_is_called() {
    let query = |silent| {
        format!(
            "SELECT ?x WHERE {{ VALUES ?x {{ 1 }} {{ VALUES ?x {{ 2 }} {{ VALUES ?w {{ }} \
             SERVICE SILENT <urn:down> {{ ?y <urn:p> <urn:o> }} \
             FILTER EXISTS {{ SERVICE <urn:unused> {{ ?z <urn:q> <urn:o> }} }} }} }} \
             UNION {{ VALUES ?x {{ 1 }} }} {{ VALUES ?x {{ 2 }} \
             FILTER EXISTS {{ SERVICE {silent}<urn:required> {{ ?y <urn:r> <urn:o> }} }} }} }}"
        )
    };
    assert_eq!(outcome(&query("SILENT ")), Ok(0), "SILENT: no rows");
    fails_at_the_service(&query(""));
}

// Spec: SPARQL 1.1 §18.5 (an OPTIONAL's right side is evaluated, and joined to the left side's
// rows) and Federated Query §4. The left side has no rows: the two VALUES give ?x different
// values; its group's SILENT call fails into one empty solution, and BIND adds ?k. The right
// side names its endpoint itself (VALUES ?e), so it calls it; federation is off, so the query
// fails. With the right side's SERVICE SILENT as well: no rows.
#[test]
fn an_optional_that_names_its_endpoint_calls_it_after_values_that_share_no_row() {
    let query = |silent| {
        format!(
            "SELECT ?x ?k ?z WHERE {{ VALUES ?x {{ 1 }} \
             {{ SERVICE SILENT <urn:down> {{ ?y <urn:p> <urn:o> }} BIND(1 AS ?k) }} \
             VALUES ?x {{ 2 }} OPTIONAL {{ VALUES (?y ?e) {{ (1 <urn:endpoint>) }} \
             SERVICE {silent}?e {{ ?z <urn:q> <urn:o> }} }} }}"
        )
    };
    assert_eq!(outcome(&query("SILENT ")), Ok(0), "SILENT: no rows");
    fails_at_the_service(&query(""));
}
