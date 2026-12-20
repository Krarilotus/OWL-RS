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
    let engine = Engine::new(Default::default()).unwrap();
    let graph = GraphName::NamedNode(iri("g"));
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
    let query = SparqlParser::new()
        .parse_query(&format!("PREFIX ex: <{EX}> {query}"))
        .unwrap();
    match evaluate_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap() {
        QueryResults::Solutions(solutions) => solutions
            .map(|s| {
                s.unwrap()
                    .get("x")
                    .map(ToString::to_string)
                    .unwrap_or_default()
            })
            .collect(),
        _ => panic!("SELECT returns solutions"),
    }
}

// Spec: a join group whose inputs each share a variable with the rows before them keeps
// its written order (the fix only moves an input that would cross). Checked through
// EXPLAIN: both paths are followed from bound values, `ex:p` before `ex:q`.
#[test]
fn a_connected_join_group_keeps_its_written_order() {
    let engine = small();
    let text = format!(
        "PREFIX ex: <{EX}> SELECT * WHERE {{ VALUES ?x {{ ex:x1 ex:x2 }} ?x ex:p+ ?y . ?y ex:q+ ?z }}"
    );
    let query = SparqlParser::new().parse_query(&text).unwrap();
    let explained = explain_query(&engine.snapshot(), &query, &QueryOptions::default()).unwrap();
    let paths: Vec<&str> = explained
        .steps
        .iter()
        .filter(|step| step.operator == "path")
        .map(|step| step.detail.as_str())
        .collect();
    println!("path steps: {paths:?}");
    assert_eq!(explained.rows, 2, "x1 and x2 each reach one ?y and one ?z");
    assert_eq!(paths.len(), 2, "two path steps: {paths:?}");
    assert!(
        paths[0].contains("ex:p") || paths[0].contains("/p>"),
        "{paths:?}"
    );
    assert!(
        paths[1].contains("ex:q") || paths[1].contains("/q>"),
        "{paths:?}"
    );
    assert!(
        paths.iter().all(|d| d.contains("bound values")),
        "{paths:?}"
    );
}

// Spec: SPARQL 1.1 §18.5 (Join): a group with an input that shares no variable with any
// other still answers, as the cross product: 2 values of ?x, each reaching one ?y,
// times the three `ex:r` statements, 6 solutions.
#[test]
fn a_join_group_with_no_connected_input_left_answers_by_cross_product() {
    let engine = small();
    let got = select_x(
        &engine,
        "SELECT * WHERE { VALUES ?x { ex:x1 ex:x2 } ?u ex:r ?v . ?x ex:p+ ?y }",
    );
    assert_eq!(got.len(), 6, "{got:?}");
    assert_eq!(got.iter().filter(|x| x.ends_with("x1>")).count(), 3);
}

// Spec: an ORDER BY inside a join group fixes its rows' order (the `ordered` branch keeps the
// written order). The ordered subquery comes first, then a VALUES that crosses, then a path
// that would connect: the ?x of the answer follow the subquery's descending rank.
#[test]
fn an_order_by_inside_keeps_the_written_order() {
    let engine = small();
    let got = select_x(
        &engine,
        "SELECT * WHERE { { SELECT ?x WHERE { ?x ex:rank ?r } ORDER BY DESC(?r) } \
         VALUES ?k { 1 2 } ?x ex:p+ ?y }",
    );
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
