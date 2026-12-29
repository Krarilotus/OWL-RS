//! Fixed witnesses beside the native differential (`native_differential_tests.rs`): queries
//! whose join inputs share a blank node (a sequence path's inner node, `[ ]`, a label
//! written twice or across a `FILTER`), under every consumer that ignores duplicate rows
//! (`DISTINCT`, `GROUP BY`, duplicate-insensitive aggregates, `EXISTS`, an `OPTIONAL`
//! beneath them) and beside every kind of input (a union, `OPTIONAL`, `VALUES`, a subquery,
//! a nested group, `GRAPH`, `FROM`). Each is answered natively, as written and by the
//! reference evaluator; the three must agree, and agree with the answer the standard
//! gives, written by hand.

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad};
use nrese_sparql::{QueryEvaluationError, QueryOptions, QueryResults, evaluate_query};
use nrese_sparql_syntax::SparqlParser;

const PREFIXES: &str =
    "PREFIX : <http://e/> PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";
const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// Subject, predicate, object, named graph (none: the default graph). A name without `:`
/// is `http://e/<name>`.
type Fact = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
);
const PERSON: Fact = ("urn:ex:n6", TYPE, "Person", None);
const COURSE: Fact = ("c", TYPE, "Course", None);
const P: Fact = ("y", "p", "Course", None);
const Q: Fact = ("y", "q", "Course", None);
const R: Fact = ("z", "r", "y", None);
const OTHER: Fact = ("Other", "r", "Goal", None);
const PP: Fact = ("Person", "p", "Course", None);
const G_PERSON: Fact = ("urn:ex:n6", TYPE, "Person", Some("g"));
const H_COURSE: Fact = ("c", TYPE, "Course", Some("h"));
const H_P: Fact = ("Person", "p", "Course", Some("h"));

/// What the standard answers: rows (the values in the variables' name order, `UNDEF` for
/// unbound; `n6` for `<urn:ex:n6>`, `:name` for `<http://e/name>`) joined by ` | `.
enum Standard {
    Rows(&'static str),
    /// §4.1.4: a label in two basic graph patterns (across a `BIND` or `VALUES`) is a syntax
    /// error. The parser reads it as one variable (a leniency of its own); while it does,
    /// the three evaluations must agree on that reading.
    Refused,
}
use Standard::{Refused, Rows};

struct Witness {
    name: &'static str,
    facts: Vec<Fact>,
    query: String,
    standard: Standard,
}

fn witnesses() -> Vec<Witness> {
    const U: &str = "{ ?x a :Person } UNION { ?x a :Q }";
    const PATH: &str = "?_m0 rdf:type/:p? :Course";
    let g = format!("{U} {PATH}");
    let w = |name, facts: &[Fact], query: String, standard| Witness {
        name,
        facts: facts.to_vec(),
        query,
        standard,
    };
    let person = &[PERSON][..];
    let distinct = |pattern: &str| format!("SELECT DISTINCT ?x {{ {U} {pattern} }}");
    vec![
        // The consumers, over the union joined with the path.
        w("distinct", person, format!("SELECT DISTINCT ?x {{ {g} }}"), Rows("")),
        w("distinct-star", person, format!("SELECT DISTINCT * {{ {g} }}"), Rows("")),
        w("group-only", person, format!("SELECT ?x {{ {g} }} GROUP BY ?x"), Rows("")),
        w("count-distinct", person, format!("SELECT (COUNT(DISTINCT ?x) AS ?n) {{ {g} }}"), Rows("0")),
        w(
            "extremes",
            person,
            format!("SELECT (MIN(?x) AS ?lo) (MAX(?x) AS ?hi) (SAMPLE(?x) AS ?s) {{ {g} }}"),
            Rows("UNDEF UNDEF UNDEF"),
        ),
        w("sum-distinct", person, format!("SELECT (SUM(DISTINCT IF(BOUND(?x), 7, 0)) AS ?n) {{ {g} }}"), Rows("0")),
        w("subquery-distinct", person, format!("SELECT ?x {{ SELECT DISTINCT ?x {{ {g} }} }}"), Rows("")),
        w("subquery-grouped", person, format!("SELECT ?x {{ SELECT ?x {{ {g} }} GROUP BY ?x }}"), Rows("")),
        w("exists-shared", person, format!("SELECT ?x {{ ?x a :Person FILTER EXISTS {{ {g} }} }}"), Rows("")),
        w("not-exists-shared", person, format!("SELECT ?x {{ ?x a :Person FILTER NOT EXISTS {{ {g} }} }}"), Rows("n6")),
        w("optional-rhs", person, format!("SELECT DISTINCT ?outer ?x {{ ?outer a :Person OPTIONAL {{ {g} }} }}"), Rows("n6 UNDEF")),
        w(
            "optional-union-path",
            person,
            "SELECT DISTINCT ?x ?y { ?x a :Person OPTIONAL { { ?y a :Person } UNION { ?y a :Q } ?_m rdf:type/:p? :Course } }".to_owned(),
            Rows("n6 UNDEF"),
        ),
        w(
            "group-detached",
            person,
            format!("SELECT ?outer (COUNT(DISTINCT ?x) AS ?n) {{ ?outer a :Person OPTIONAL {{ {g} }} }} GROUP BY ?outer"),
            Rows("0 n6"),
        ),
        // A later OPTIONAL reads the first one's variable, but only in its EXISTS.
        w(
            "group-read-in-exists",
            &[
                ("p1", TYPE, "Person", None), ("p1", "in", "x1", None), ("p1", "in", "x2", None), ("p1", "at", "y1", None),
                ("p1", "at", "y2", None), ("x1", "ok", "y1", None), ("x9", "ok", "y2", None),
            ],
            "SELECT ?p (COUNT(DISTINCT ?x) AS ?n) (COUNT(DISTINCT ?y) AS ?m) { ?p a :Person OPTIONAL { ?p :in ?x } \
             OPTIONAL { ?p :at ?y FILTER EXISTS { ?x :ok ?y } } } GROUP BY ?p".to_owned(),
            Rows("1 2 :p1"),
        ),
        // Other inputs in place of the union.
        w("optional-input", person, format!("SELECT DISTINCT ?x {{ OPTIONAL {{ ?x a :Person }} {PATH} }}"), Rows("")),
        w("values-input", person, format!("SELECT DISTINCT ?x {{ VALUES ?x {{ <urn:ex:n6> }} {PATH} }}"), Rows("")),
        w("subquery-input", person, format!("SELECT DISTINCT ?x {{ {{ SELECT ?x {{ ?x a :Person }} }} {PATH} }}"), Rows("")),
        w("nested", person, format!("SELECT DISTINCT ?x {{ {{ {{ {g} }} }} }}"), Rows("")),
        w("values-after", person, format!("SELECT DISTINCT ?x {{ {PATH} VALUES ?x {{ <urn:ex:n6> }} }}"), Rows("")),
        w("query-values-after", person, format!("SELECT DISTINCT ?x {{ {PATH} }} VALUES ?x {{ <urn:ex:n6> }}"), Rows("")),
        // Labels: across a FILTER (one basic graph pattern), across BIND or VALUES (two).
        w("label-across-filter-zero", person, distinct("?_m0 rdf:type _:t FILTER(true) _:t :p? :Course"), Rows("")),
        w("label-across-bind", person, "SELECT DISTINCT ?x { ?x a _:same BIND(1 AS ?v) _:same :p :Course }".to_owned(), Refused),
        w("label-across-bind+", &[PERSON, PP], "SELECT DISTINCT ?x { ?x a _:same BIND(1 AS ?v) _:same :p :Course }".to_owned(), Refused),
        w("label-across-values", person, "SELECT DISTINCT ?x { ?x a _:same VALUES ?v { 1 } _:same :p :Course }".to_owned(), Refused),
        w("label-across-values+", &[PERSON, PP], "SELECT DISTINCT ?x { ?x a _:same VALUES ?v { 1 } _:same :p :Course }".to_owned(), Refused),
        // Path shapes.
        w("zero-last-star", person, distinct("?_m0 rdf:type/:p* :Course"), Rows("")),
        w("zero-first", &[PERSON, COURSE], distinct("<urn:ex:n6> :p?/rdf:type :Course"), Rows("")),
        w("zero-first-star", &[PERSON, COURSE], distinct("<urn:ex:n6> :p*/rdf:type :Course"), Rows("")),
        w("zero-middle", &[PERSON, Q], distinct("?_m0 rdf:type/:p?/:q :Course"), Rows("")),
        w("inner-alternative", person, distinct("?_m0 rdf:type/(:p?|:q) :Course"), Rows("")),
        w("inverse-sequence", person, distinct(":Course ^(rdf:type/:p?) ?_m0"), Rows("")),
        w("inverse-tail", person, distinct("?_m0 rdf:type/^:p? :Course"), Rows("")),
        w("plus", &[PERSON, P], distinct("?_m0 rdf:type/:p+ :Course"), Rows("")),
        w("nonzero-alternative", &[PERSON, Q], distinct("?_m0 rdf:type/(:p|:q) :Course"), Rows("")),
        w("negated-set", &[PERSON, Q], distinct("?_m0 rdf:type/!:p :Course"), Rows("")),
        w("property-list", person, distinct("?_m0 rdf:type [ :p? :Course ]"), Rows("")),
        w("label-twice", person, distinct("?_m0 rdf:type _:t . _:t :p? :Course"), Rows("")),
        w("constant-start", person, distinct("<urn:ex:n6> rdf:type/:p? :Course"), Rows("")),
        w("several-blank-nodes", &[PERSON, Q, R, OTHER], distinct("?_m0 rdf:type/:p?/:q/:s?/:r :Goal"), Rows("")),
        w("filter-on-variable-end", &[PERSON, Q], distinct("?_m0 rdf:type/:p? ?end FILTER(?end = :Course)"), Rows("")),
        // Named graphs.
        w("graph-input", &[PERSON, G_PERSON], format!("SELECT DISTINCT ?x {{ GRAPH :g {{ ?x a :Person }} {PATH} }}"), Rows("")),
        w(
            "graph-variable-input",
            &[PERSON, G_PERSON, H_COURSE],
            format!("SELECT DISTINCT ?g ?x {{ GRAPH ?g {{ ?x a :Person }} {PATH} }}"),
            Rows(""),
        ),
        w(
            "graph-variable-subquery",
            &[G_PERSON, H_P],
            format!("SELECT ?g ?x {{ GRAPH ?g {{ SELECT DISTINCT ?x {{ {g} }} }} }}"),
            Rows(""),
        ),
        w("graph-named-subquery", &[G_PERSON, H_P], format!("SELECT ?x {{ GRAPH :g {{ SELECT DISTINCT ?x {{ {g} }} }} }}"), Rows("")),
        w("from-named-graph", &[G_PERSON, H_P], format!("SELECT DISTINCT ?x FROM :g {{ {g} }}"), Rows("")),
        // A variable end.
        w("variable-end", person, format!("SELECT DISTINCT ?x ?end {{ {U} ?_m0 rdf:type/:p? ?end }}"), Rows(":Person n6")),
        w(
            "values-on-variable-end",
            &[PERSON, Q],
            distinct("?_m0 rdf:type/:p? ?end VALUES ?end { :Course }"),
            Rows(""),
        ),
        // Path-free: a label across a FILTER under EXISTS; across BIND or VALUES.
        w(
            "label-across-filter-exists",
            &[PERSON, P],
            format!("SELECT ?x {{ ?x a :Person FILTER EXISTS {{ {U} ?_m0 rdf:type _:t FILTER(true) _:t :p :Course }} }}"),
            Rows(""),
        ),
        w("union-label-across-bind", &[PERSON, P], distinct("?_m0 rdf:type _:t BIND(1 AS ?v) _:t :p :Course"), Refused),
        w("union-label-across-values", &[PERSON, P], distinct("?_m0 rdf:type _:t VALUES ?v { 1 } _:t :p :Course"), Refused),
        w("union-label-across-bind+", &[PERSON, P, PP], distinct("?_m0 rdf:type _:t BIND(1 AS ?v) _:t :p :Course"), Refused),
    ]
}

fn node(name: &str) -> NamedNode {
    match name.contains(':') {
        true => NamedNode::new_unchecked(name),
        false => NamedNode::new_unchecked(format!("http://e/{name}")),
    }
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

/// The rows of `result` as [`Standard::Rows`] writes them, sorted.
fn rows(result: Result<QueryResults<'_>, QueryEvaluationError>, context: &str) -> String {
    let QueryResults::Solutions(solutions) = result.unwrap_or_else(|e| panic!("{context}: {e}"))
    else {
        panic!("{context}: solutions expected")
    };
    let mut variables = solutions.variables().to_vec();
    variables.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut rows: Vec<String> = solutions
        .map(|solution| {
            let solution = solution.unwrap_or_else(|e| panic!("{context}: {e}"));
            variables
                .iter()
                .map(|v| solution.get(v).map_or_else(|| "UNDEF".to_owned(), short))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    rows.sort();
    rows.join(" | ")
}

/// Spec: SPARQL 1.1 §18.2.1, §18.4 and §18.5: a blank node in a basic graph pattern is a
/// variable of it, and a group is the join of its parts, whatever consumer reads the
/// group's solutions. The witnesses' answers by the standard are worked out by hand.
#[test]
fn blank_node_join_key_witnesses_equal_both_evaluations_and_the_standard() {
    let native = QueryOptions::default();
    let as_written = QueryOptions {
        as_written: true,
        ..QueryOptions::default()
    };
    let mut wrong = Vec::new();
    for Witness {
        name,
        facts,
        query,
        standard,
    } in witnesses()
    {
        let text = format!("{PREFIXES}{query}");
        let parsed = match (SparqlParser::new().parse_query(&text), &standard) {
            (Ok(parsed), _) => parsed,
            // The standard's answer for a refused query.
            (Err(_), Refused) => continue,
            (Err(error), Rows(_)) => panic!("{name}: {error}: {text}"),
        };
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for &(s, p, o, graph) in &facts {
            let graph = graph.map_or(GraphName::DefaultGraph, |g| GraphName::NamedNode(node(g)));
            tx.insert(Quad::new(node(s), node(p), node(o), graph).as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let n = rows(evaluate_query(&snapshot, &parsed, &native), name);
        let w = rows(evaluate_query(&snapshot, &parsed, &as_written), name);
        let r = rows(
            nrese_sparql_reference::evaluate_query(&snapshot, &parsed, &native),
            name,
        );
        let expected = match standard {
            Rows(rows) => Some(rows),
            Refused => None,
        };
        if n != w || n != r || expected.is_some_and(|e| e != n) {
            wrong.push(format!(
                "{name}: native [{n}], as written [{w}], reference [{r}], standard [{}]\n    {query}",
                expected.unwrap_or("refused")
            ));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} witness(es) answered apart:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
