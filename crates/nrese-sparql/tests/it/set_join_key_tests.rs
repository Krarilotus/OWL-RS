//! A group's triple patterns joined through a blank node (a sequence path's inner node,
//! `[ ]`, or one label written twice) answer the group's solutions under the consumers
//! that ignore duplicate rows: `DISTINCT`, `GROUP BY`, `COUNT(DISTINCT)`, `EXISTS`, and an
//! `OPTIONAL` beneath them. SPARQL 1.1 §18.2.1 and §18.4: a blank node in a basic graph
//! pattern is a variable of that pattern, and the group is the join of its parts
//! (§18.2.2.5), so every row of the answer is a row of that join.
//!
//! Each case has its expected rows written by hand and a twin whose data makes the
//! pattern match, so an empty answer can't come from a pattern that never matches.

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_sparql::{QueryOptions, QueryResults, evaluate_query};
use nrese_sparql_syntax::SparqlParser;

const PREFIXES: &str =
    "PREFIX : <http://e/> PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ";
/// The union beside the group in every case.
const UNION: &str = "{ ?x a :Person } UNION { ?x a :Q }";
/// A sequence path whose inner node is a blank node: `?_m0 rdf:type _:b . _:b :p? :Course`.
const PATH: &str = "?_m0 rdf:type/:p? :Course";
const TYPE: &str = "rdf:type";

/// `<urn:ex:n6> a :Person`: the path's first step matches it, the path as a whole
/// doesn't (no `:Person :p? :Course`, and `:Person` isn't `:Course`).
const PERSON: (&str, &str, &str) = ("urn:ex:n6", TYPE, "Person");
/// `:Person :p :Course`: with it, `n6 rdf:type/:p :Course` matches.
const PERSON_P_COURSE: (&str, &str, &str) = ("Person", "p", "Course");
/// No rows.
const NONE: [&str; 0] = [];

fn node(name: &str) -> NamedNode {
    match name {
        TYPE => NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        _ if name.contains(':') => NamedNode::new_unchecked(name),
        _ => NamedNode::new_unchecked(format!("http://e/{name}")),
    }
}

/// The query's rows over `facts` (all in the default graph), each the projected values in
/// order (`n6` for `<urn:ex:n6>`, `:name` for `<http://e/name>`, a number's digits,
/// `UNDEF` for unbound), sorted.
fn answers(facts: &[(&str, &str, &str)], query: &str) -> Vec<String> {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for &(s, p, o) in facts {
        tx.insert(Quad::new(node(s), node(p), node(o), GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let text = format!("{PREFIXES}{query}");
    let parsed = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let snapshot = engine.snapshot();
    let QueryResults::Solutions(solutions) =
        evaluate_query(&snapshot, &parsed, &QueryOptions::default()).unwrap()
    else {
        panic!("solutions expected: {text}")
    };
    let variables = solutions.variables().to_vec();
    let mut rows: Vec<String> = solutions
        .map(|solution| {
            let solution = solution.unwrap();
            variables
                .iter()
                .map(|v| solution.get(v).map_or_else(|| "UNDEF".to_owned(), short))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    rows.sort();
    rows
}

fn short(term: &nrese_rdf::Term) -> String {
    let text = term.to_string();
    if text == "<urn:ex:n6>" {
        return "n6".to_owned();
    }
    if let Some(local) = text
        .strip_prefix("<http://e/")
        .and_then(|r| r.strip_suffix('>'))
    {
        return format!(":{local}");
    }
    match text.strip_prefix('"').and_then(|r| r.split_once('"')) {
        Some((value, _)) => value.to_owned(),
        None => text,
    }
}

/// `query` answers `bare` over `n6 a :Person`, and `matched` once `:Person :p :Course`
/// makes the pattern match.
fn assert_answers(query: &str, bare: &[&str], matched: &[&str]) {
    assert_eq!(answers(&[PERSON], query), bare, "{query}");
    assert_eq!(
        answers(&[PERSON, PERSON_P_COURSE], query),
        matched,
        "{query}, the pattern matching"
    );
}

/// Spec: §18.2.5.3 `Distinct(Project(…))` holds only rows of the projection; a `+` step
/// joins on the blank node before it like any other step. `:y :p :Course` gives the path's
/// last step a match, but not from `:Person`.
#[test]
fn a_blank_node_a_sequence_path_introduces_joins_its_steps_under_distinct() {
    let query = format!("SELECT DISTINCT ?x {{ {UNION} ?_m0 rdf:type/:p+ :Course }}");
    assert_eq!(answers(&[PERSON, ("y", "p", "Course")], &query), NONE);
    assert_eq!(
        answers(&[PERSON, ("y", "p", "Course"), PERSON_P_COURSE], &query),
        ["n6"]
    );
}

/// Spec: §18.4 a zero-length first step binds the path's inner node to its start, and the
/// next step is joined on it: `n6 :p?/rdf:type :Course` needs `n6 a :Course`, which
/// `:c a :Course` isn't.
#[test]
fn a_zero_length_first_step_is_joined_on_its_end() {
    let query = format!("SELECT DISTINCT ?x {{ {UNION} <urn:ex:n6> :p?/rdf:type :Course }}");
    assert_eq!(answers(&[PERSON, ("c", TYPE, "Course")], &query), NONE);
    assert_eq!(
        answers(&[PERSON, ("urn:ex:n6", TYPE, "Course")], &query),
        ["n6"]
    );
}

/// Spec: §18.2.4.1 `GROUP BY` without aggregates gives one row per group of the pattern's
/// solutions, and none where the pattern has none.
#[test]
fn group_by_without_aggregates_groups_only_the_patterns_solutions() {
    assert_answers(
        &format!("SELECT ?x {{ {UNION} {PATH} }} GROUP BY ?x"),
        &[],
        &["n6"],
    );
}

/// Spec: §18.5 `COUNT(DISTINCT ?x)` over no solutions is 0 (one group, the empty one).
#[test]
fn count_distinct_counts_only_the_patterns_solutions() {
    assert_answers(
        &format!("SELECT (COUNT(DISTINCT ?x) AS ?n) {{ {UNION} {PATH} }}"),
        &["0"],
        &["1"],
    );
}

/// Spec: §18.6 `FILTER EXISTS { P }` keeps a row μ iff `substitute(P, μ)`, P with μ's
/// values put in for its variables, has a solution; `NOT EXISTS` keeps it iff it has none.
/// Here P shares `?x` with the row, and `substitute(P, {?x ↦ n6})` matches only where P's
/// path does.
#[test]
fn filter_exists_sharing_the_rows_variable_holds_only_where_the_pattern_matches() {
    let group = format!("{{ {UNION} {PATH} }}");
    assert_answers(
        &format!("SELECT ?x {{ ?x a :Person FILTER EXISTS {group} }}"),
        &[],
        &["n6"],
    );
    assert_answers(
        &format!("SELECT ?x {{ ?x a :Person FILTER NOT EXISTS {group} }}"),
        &["n6"],
        &[],
    );
}

/// Spec: §18.6 as above, with no variable shared with the row: `substitute(P, μ)` is P for
/// every row, so whether P has a solution at all decides.
#[test]
fn filter_exists_sharing_no_variable_holds_only_where_the_pattern_matches() {
    let group = format!("{{ {UNION} {PATH} }}");
    assert_answers(
        &format!("SELECT ?outer {{ ?outer a :Person FILTER EXISTS {group} }}"),
        &[],
        &["n6"],
    );
    assert_answers(
        &format!("SELECT ?outer {{ ?outer a :Person FILTER NOT EXISTS {group} }}"),
        &["n6"],
        &[],
    );
}

/// Spec: §4.1.4 and W3C `syn-blabel-cross-filter`: a label written on both sides of a
/// `FILTER` is one blank node of one basic graph pattern, so `?_m0 rdf:type _:t . _:t :p
/// :Course` must match as a whole; §18.6: `EXISTS` keeps the row iff that pattern, with the
/// row's `?x` put in, has a solution. `:y :p :Course` matches its second triple alone.
#[test]
fn filter_exists_over_a_label_across_a_filter_holds_only_where_the_pattern_matches() {
    let query = format!(
        "SELECT ?x {{ ?x a :Person FILTER EXISTS {{ {UNION} ?_m0 rdf:type _:t FILTER(true) _:t :p :Course }} }}"
    );
    assert_eq!(answers(&[PERSON, ("y", "p", "Course")], &query), NONE);
    assert_eq!(
        answers(&[PERSON, ("y", "p", "Course"), PERSON_P_COURSE], &query),
        ["n6"]
    );
}

/// Spec: §18.5 `LeftJoin` keeps a left row unextended where the right side has no
/// compatible solution: `?y` stays unbound.
#[test]
fn an_optional_binds_only_what_its_pattern_matches() {
    assert_answers(
        "SELECT DISTINCT ?x ?y { ?x a :Person OPTIONAL { { ?y a :Person } UNION { ?y a :Q } ?_m rdf:type/:p? :Course } }",
        &["n6 UNDEF"],
        &["n6 n6"],
    );
}

/// Spec: SPARQL 1.1 Federated Query §4 (Service Execution Failure): a `SERVICE` without
/// `SILENT` whose call fails makes the query fail, and §18.5 evaluates an `OPTIONAL`'s
/// right side for every left row, whatever the consumer above reads. With federation off
/// no call can be made, so the query fails even though the `OPTIONAL` holds a blank node
/// only and `GROUP BY ?g` reads nothing from it.
#[test]
fn a_service_that_cannot_be_called_fails_the_query_inside_a_grouped_optional() {
    let text = format!(
        "{PREFIXES}SELECT ?g WHERE {{ VALUES ?g {{ <urn:g> }} OPTIONAL {{ SERVICE <urn:endpoint> {{ [] <urn:p> <urn:o> }} }} }} GROUP BY ?g"
    );
    let parsed = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions::default();
    assert!(options.services.is_none(), "setup: federation is on");
    let outcome: Result<Vec<String>, String> = match evaluate_query(&snapshot, &parsed, &options) {
        Err(error) => Err(error.to_string()),
        Ok(QueryResults::Solutions(solutions)) => solutions
            .map(|row| row.map(|_| "a row".to_owned()).map_err(|e| e.to_string()))
            .collect(),
        Ok(_) => panic!("solutions expected: {text}"),
    };
    assert!(outcome.is_err(), "answered {outcome:?}: {text}");
}

/// Spec: §4.2.4 `[ :p? :Course ]` is a blank node that is the triple's object and the
/// path's subject: one node, joined.
#[test]
fn a_blank_node_property_list_joins_its_subject() {
    assert_answers(
        &format!("SELECT DISTINCT ?x {{ {UNION} ?_m0 rdf:type [ :p? :Course ] }}"),
        &[],
        &["n6"],
    );
}
