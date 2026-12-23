//! `BNODE("k")` (SPARQL 1.1 §17.4.2.9): one node for a label within one solution, and nodes
//! "distinct from all blank nodes created by calls to this constructor for other query solutions".

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::{GraphName, NamedNode, Quad, Term};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::ql::{Closure, QlRewriting};
use nrese_sparql::{QueryEvaluationError, QueryOptions, QueryResults, evaluate_query};
use nrese_sparql_syntax::{Query, SparqlParser};

const EX: &str = "http://e/";
/// Rows of `:many`, enough for the parallel routes.
const MANY: usize = 20_000;

fn engine() -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let iri = |s: &str| NamedNode::new_unchecked(format!("{EX}{s}"));
    let mut add = |s: &str, p: &str, o: &str, graph: GraphName| {
        tx.insert(Quad::new(iri(s), iri(p), iri(o), graph).as_ref());
    };
    for (s, p, o) in [
        ("a", "p", "one"),
        ("b", "p", "two"),
        ("a", "q", "one"),
        ("b", "q", "two"),
        // One loop and three others; one loop.
        ("a", "l", "a"),
        ("a", "l", "b"),
        ("b", "l", "c"),
        ("c", "l", "a"),
        ("b", "m", "b"),
    ] {
        add(s, p, o, GraphName::DefaultGraph);
    }
    // Eleven statements, the last a loop.
    for i in 0..11 {
        let next = format!("r{}", (i + 1).min(10));
        add(&format!("r{i}"), "ring", &next, GraphName::DefaultGraph);
    }
    for graph in ["g1", "g2"] {
        add("a", "p", "one", iri(graph).into());
    }
    for i in 0..MANY {
        add(
            &format!("s{i}"),
            "many",
            &format!("o{}", i % 10),
            GraphName::DefaultGraph,
        );
        add(&format!("s{i}"), "also", "t", GraphName::DefaultGraph);
    }
    tx.commit().unwrap();
    engine
}

/// Rows as text, sorted by what isn't a blank node, those as capitals in the order they come:
/// `1 A; 2 B`.
fn shown(mut rows: Vec<Vec<Option<Term>>>) -> String {
    let plain = |term: &Option<Term>| match term {
        None => "-".to_owned(),
        Some(Term::BlankNode(_)) => "_".to_owned(),
        Some(Term::Literal(l)) => l.value().to_owned(),
        Some(term) => term.to_string().replace(EX, "").replace(['<', '>'], ""),
    };
    rows.sort_by_cached_key(|row| row.iter().map(plain).collect::<Vec<_>>());
    let mut seen: Vec<String> = Vec::new();
    let mut letter = |term: &Option<Term>| match term {
        Some(Term::BlankNode(node)) => {
            let node = node.to_string();
            let at = seen.iter().position(|n| *n == node).unwrap_or_else(|| {
                seen.push(node);
                seen.len() - 1
            });
            char::from(b'A' + at as u8).to_string()
        }
        term => plain(term),
    };
    rows.iter()
        .map(|row| row.iter().map(&mut letter).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("; ")
}

fn read(results: Result<QueryResults<'_>, QueryEvaluationError>) -> String {
    match results.unwrap() {
        QueryResults::Solutions(solutions) => {
            let names = solutions.variables().to_vec();
            let row =
                |s: nrese_sparql::QuerySolution| names.iter().map(|v| s.get(v).cloned()).collect();
            shown(solutions.map(|s| row(s.unwrap())).collect())
        }
        QueryResults::Boolean(answer) => answer.to_string(),
        QueryResults::Graph(triples) => shown(
            triples
                .map(|t| {
                    let t = t.unwrap();
                    vec![
                        Some(t.subject.into()),
                        Some(t.predicate.into()),
                        Some(t.object),
                    ]
                })
                .collect(),
        ),
    }
}

/// A name, a query and what it gives, blank nodes as [`shown`]; `#` a comment.
const QUERIES: &str = "
# LATERAL (SEP-0006): the right side is evaluated for each solution of the left.
lateral | SELECT ?x ?b { VALUES ?x { 1 2 } LATERAL { BIND(BNODE('k') AS ?b) } } | 1 A; 2 B
lateral, reads the row | SELECT ?x ?b { VALUES ?x { 1 2 } LATERAL { BIND(?x + 1 AS ?y) BIND(BNODE('k') AS ?b) } } | 1 A; 2 B
# Two arms' solutions are others.
union arms | SELECT ?x ?b { { BIND(1 AS ?x) BIND(BNODE('k') AS ?b) } UNION { BIND(2 AS ?x) BIND(BNODE('k') AS ?b) } } | 1 A; 2 B
union arms, limit | SELECT ?s ?b { { ?s :l ?s BIND(BNODE('k') AS ?b) } UNION { ?s :m ?s BIND(BNODE('k') AS ?b) } } LIMIT 2 | a A; b B
# Two groups' solutions are others, joined or not.
two groups joined | SELECT ?a ?b { { BIND(BNODE('k') AS ?a) } { BIND(BNODE('k') AS ?b) } } | A B
# Within one solution.
twice in one expression | SELECT ?same { BIND(sameTerm(BNODE('k'), BNODE('k')) AS ?same) } | true
two columns | SELECT ?x (BNODE('k') AS ?a) (BNODE('k') AS ?b) { VALUES ?x { 1 2 } } | 1 A A; 2 B B
# BINDs in a row extend one solution, as a SELECT's columns do.
BIND, later BIND | SELECT ?x ?a ?b { VALUES ?x { 1 2 } BIND(BNODE('k') AS ?a) BIND(BNODE('k') AS ?b) } | 1 A A; 2 B B
# With a join between them the later one's solutions are others for sure.
BIND, join, BIND | SELECT ?x ?y ?a ?b { VALUES ?x { 1 2 } BIND(BNODE('k') AS ?a) VALUES ?y { 3 4 } BIND(BNODE('k') AS ?b) } | 1 3 A B; 1 4 A C; 2 3 D E; 2 4 D F
# A FILTER's call is another for every row, and so are a subquery's and the outer SELECT's: the
# standard leaves both open, but not that it differs between rows.
BIND, FILTER | SELECT ?x { VALUES ?x { 1 2 } BIND(BNODE('k') AS ?a) FILTER(sameTerm(?a, BNODE('k'))) } |
subquery, outer SELECT | SELECT ?x ?a (BNODE('k') AS ?b) { { SELECT ?x (BNODE('k') AS ?a) { VALUES ?x { 1 2 } } } } | 1 A B; 2 C D
# OPTIONAL: its group has the solutions it has, whatever stands before it.
optional, one solution | SELECT ?x ?b { VALUES ?x { 1 2 } OPTIONAL { BIND(BNODE('k') AS ?b) } } | 1 A; 2 A
optional, one per row | SELECT ?s ?b { ?s :p ?o OPTIONAL { ?s :q ?y BIND(BNODE('k') AS ?b) } } | a A; b B
BIND, optional's BIND | SELECT ?a ?b { BIND(BNODE('k') AS ?a) OPTIONAL { BIND(BNODE('k') AS ?b) } } | A B
# EXISTS: its pattern's solutions are others than the row's.
exists | SELECT ?x { VALUES ?x { 1 2 } BIND(BNODE('k') AS ?a) FILTER NOT EXISTS { BIND(BNODE('k') AS ?c) FILTER(sameTerm(?a, ?c)) } } | 1; 2
# GRAPH ?g: the group's solutions in each graph.
graph by graph | SELECT ?g ?b { GRAPH ?g { BIND(BNODE('k') AS ?b) } } | g1 A; g2 B
# Aggregates: a call for each solution of the group.
count distinct | SELECT (COUNT(DISTINCT BNODE('k')) AS ?n) { VALUES ?x { 1 2 3 } } | 3
sample by group | SELECT ?g (SAMPLE(BNODE('k')) AS ?b) { VALUES (?g ?v) { (1 1) (1 2) (2 3) } } GROUP BY ?g | 1 A; 2 B
two aggregates, one solution | SELECT (SAMPLE(BNODE('k')) AS ?a) (MIN(BNODE('k')) AS ?b) { VALUES ?x { 1 } } | A A
group by it | SELECT ?g (COUNT(*) AS ?n) { VALUES ?x { 1 2 } } GROUP BY (BNODE('k') AS ?g) | A 1; B 1
filter within one solution | SELECT ?x { VALUES ?x { 1 2 } FILTER(sameTerm(BNODE('k'), BNODE('k'))) } | 1; 2
group and key | SELECT ?g (BNODE('k') AS ?b) { VALUES ?g { 1 2 } } GROUP BY ?g | 1 A; 2 B
# A BIND's solution and one that an aggregate reads.
BIND, subquery's SAMPLE | SELECT ?a ?b { { BIND(BNODE('k') AS ?a) } { SELECT (SAMPLE(BNODE('k')) AS ?b) { VALUES ?x { 1 } } } } | A B
# The row's ?x is put in for the EXISTS' own: compared, it doesn't part the BINDs around it.
exists, a value put in | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { BIND(BNODE('k') AS ?a) BIND(1 AS ?x) BIND(BNODE('k') AS ?b) FILTER(sameTerm(?a, ?b)) } } | 1
# A LIMIT computes the BINDs for the rows it gives, over a pattern and in each arm it reads.
limit | SELECT (BNODE('k') AS ?b) { ?s :many ?o } LIMIT 3 | A; B; C
limit, both arms | SELECT ?b { { ?s :ring ?s BIND(BNODE('k') AS ?b) } UNION { ?s :p ?o BIND(BNODE('k') AS ?b) } } LIMIT 3 | A; B; C
# What the comparison took is no part of the solution: two arms, one solution.
exists, a value put in, counted | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { SELECT ?x { { BIND(1 AS ?v) BIND(IF(isBlank(BNODE('k')), 1, 0) AS ?x) } UNION { BIND(1 AS ?v) BIND(1 AS ?x) } } GROUP BY ?x HAVING(COUNT(DISTINCT *) = 1) } } | 1
# A name the run only reads has its value from the EXISTS or the LATERAL around it, also where it
# stands in an EXISTS of the run's own.
exists, a value put in, one read | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { VALUES ?y { 1 } FILTER EXISTS { BIND(BNODE('k') AS ?a) BIND(?y AS ?x) } } } | 1
exists, a value put in, one read within | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { VALUES ?y { 1 } FILTER EXISTS { BIND(BNODE('k') AS ?a) BIND(IF(EXISTS { VALUES ?z { 1 } FILTER(?z = ?y) }, 1, 0) AS ?x) } } } | 1
lateral, a value put in, one read | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { VALUES ?y { 1 } LATERAL { BIND(BNODE('k') AS ?a) BIND(?y AS ?x) } } } | 1
# A name the run only reads is no variable of its solutions: a later BIND may take it.
exists, a value put in, a name read and bound later | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { { BIND(isBlank(BNODE('k')) AS ?c) BIND(IF(BOUND(?y), 0, 1) AS ?x) } UNION { BIND(false AS ?c) } BIND(5 AS ?y) FILTER(BOUND(?y)) } } | 1
# The rows whose value is another go before a LIMIT counts them: here all but the last of eleven.
exists, a value put in, limit | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { SELECT ?x { ?s :ring ?o BIND(BNODE('k') AS ?a) BIND(IF(?s = ?o, 1, 0) AS ?x) } LIMIT 1 } } | 1
exists, a value put in, limit over arms | SELECT ?x { VALUES ?x { 1 } FILTER EXISTS { SELECT ?x { { ?s :ring ?o BIND(BNODE('k') AS ?a) BIND(IF(?s = ?o, 1, 0) AS ?x) } UNION { ?s :none ?x } } LIMIT 1 } } | 1
# Many rows: in parallel, by parts.
many, count by group | SELECT (MIN(?n) AS ?least) (SUM(?n) AS ?all) { SELECT ?o (COUNT(DISTINCT BNODE('k')) AS ?n) { ?s :many ?o . ?s :also ?t } GROUP BY ?o } | 2000 20000
many, BIND | SELECT (COUNT(DISTINCT ?b) AS ?n) { ?s :many ?o BIND(BNODE('k') AS ?b) } | 20000
many, aggregate | SELECT (COUNT(DISTINCT BNODE('k')) AS ?n) { ?s :many ?o } | 20000
many, by group | SELECT (COUNT(DISTINCT ?b) AS ?n) { { SELECT ?o (SAMPLE(BNODE('k')) AS ?b) { ?s :many ?o . ?s :also ?t } GROUP BY ?o } } | 10
many, two arms | SELECT (COUNT(DISTINCT ?b) AS ?n) { { ?s :many ?o BIND(BNODE('k') AS ?b) } UNION { ?s :also ?o BIND(BNODE('k') AS ?b) } } | 40000
many, limit, joins in both arms | SELECT ?b { { ?s :ring ?s . ?s :ring ?o BIND(BNODE('k') AS ?b) } UNION { ?s :many ?o . ?s :also ?t BIND(BNODE('k') AS ?b) } } LIMIT 3 | A; B; C
# Beside a template's own label.
construct | CONSTRUCT { ?s :made ?b . ?s :own _:k } WHERE { ?s :p ?o BIND(BNODE('k') AS ?b) } | a made A; a own B; b made C; b own D
";

/// A name, an update, a query after it and what that gives.
const UPDATES: &str = "
update's WHERE | INSERT { ?s :made ?b } WHERE { ?s :p ?o BIND(BNODE('k') AS ?b) } | SELECT ?s ?b { ?s :made ?b } | a A; b B
update, two arms | INSERT { ?s :made ?b } WHERE { { ?s :l ?s BIND(BNODE('k') AS ?b) } UNION { ?s :m ?s BIND(BNODE('k') AS ?b) } } | SELECT ?s ?b { ?s :made ?b } | a A; b B
two updates | INSERT { :a :made ?b } WHERE { BIND(BNODE('k') AS ?b) } ; INSERT { :b :made ?b } WHERE { BIND(BNODE('k') AS ?b) } | SELECT ?s ?b { ?s :made ?b } | a A; b B
update, template's label | INSERT { ?s :made ?b . _:t :tag ?b } WHERE { ?s :p ?o BIND(BNODE('t') AS ?b) } | SELECT (COUNT(DISTINCT ?t) AS ?n) (COUNT(DISTINCT ?b) AS ?m) { ?t :tag ?b FILTER(!sameTerm(?t, ?b)) } | 2 2
";

/// The lines of `table`, each in its `N` parts.
fn lines_of<const N: usize>(table: &str) -> impl Iterator<Item = [&str; N]> {
    let lines = table
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    lines.map(|line| {
        let parts: Vec<&str> = line.split('|').map(str::trim).collect();
        parts.try_into().unwrap_or_else(|_| panic!("{line}"))
    })
}

#[test]
fn a_label_is_one_node_within_a_solution_and_another_in_every_other() {
    let engine = engine();
    let snapshot = engine.snapshot();
    let parse = |text: &str| -> Query {
        SparqlParser::new()
            .parse_query(&format!("PREFIX : <{EX}> {text}"))
            .unwrap_or_else(|e| panic!("{e}: {text}"))
    };
    let options = |as_written, stream_rows| QueryOptions {
        as_written,
        stream_rows,
        ..QueryOptions::default()
    };
    let sides = [
        ("native", options(false, None)),
        ("streamed", options(false, Some(16))),
        ("as written", options(true, None)),
    ];
    let mut wrong = Vec::new();
    let mut judge = |name: &str, side: &str, got: String, want: &str| {
        if got != want {
            wrong.push(format!("{name}, {side}: {got}, not {want}"));
        }
    };
    for [name, text, want] in lines_of(QUERIES) {
        let query = parse(text);
        for (side, options) in &sides {
            let got = read(evaluate_query(&snapshot, &query, options));
            judge(name, side, got, want);
        }
        // The reference has no LATERAL, and is slow on many rows.
        if !name.starts_with("many") && !name.starts_with("lateral") {
            let results = nrese_sparql_reference::evaluate_query(&snapshot, &query, &sides[0].1);
            judge(name, "reference", read(results), want);
        }
    }
    for [name, update, text, want] in lines_of(UPDATES) {
        let engine = self::engine();
        let update = SparqlParser::new()
            .parse_update(&format!("PREFIX : <{EX}> {update}"))
            .unwrap();
        let mut tx = engine.transaction();
        nrese_sparql::apply_update(&mut tx, &update, &nrese_sparql::UpdateOptions::default())
            .unwrap();
        tx.commit().unwrap();
        let options = QueryOptions::default();
        let got = read(evaluate_query(&engine.snapshot(), &parse(text), &options));
        judge(name, "update", got, want);
    }
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
}

/// A pre-bound variable's own BIND is compared with its value, and doesn't part the run it stands in:
/// one node before and after it, and no row where the value is another. Nothing of the comparison is
/// left in the solution, for `COUNT(DISTINCT *)` to count or for MINUS to compare.
#[test]
fn a_pre_bound_value_leaves_a_run_of_binds_one_solution() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let run = "BIND(BNODE('k') AS ?a) BIND(1 AS ?x) BIND(BNODE('k') AS ?b)";
    let arms = "{ BIND(1 AS ?v) BIND(IF(isBlank(BNODE('k')), 1, 0) AS ?x) } \
                UNION { BIND(1 AS ?v) BIND(1 AS ?x) }";
    let of = |v: &str| format!("{{ BIND(isBlank(BNODE('k')) AS ?{v}) BIND(1 AS ?x) }}");
    let two = |z: i32| {
        format!(
            "SELECT ?a ?b {{ BIND(1 AS ?x) BIND(BNODE('k') AS ?a) BIND({z} AS ?z) BIND(BNODE('k') AS ?b) }}"
        )
    };
    let reading = |v: &str| {
        format!("{{ BIND(isBlank(BNODE('k')) AS ?{v}) BIND(IF(BOUND(?y), 0, 1) AS ?x) }}")
    };
    for (text, value, want) in [
        (format!("SELECT ?a ?b {{ {run} }}"), 1, "A A"),
        (format!("SELECT ?a ?b {{ {run} }}"), 2, ""),
        // Two values in one run, ?z's being 2: a row where both fit, none where one doesn't.
        (two(2), 1, "A A"),
        (two(3), 1, ""),
        (two(2), 2, ""),
        (
            format!("SELECT (COUNT(DISTINCT *) AS ?n) {{ {arms} }}"),
            1,
            "1",
        ),
        (
            format!("SELECT ?c {{ {} MINUS {} }}", of("c"), of("d")),
            1,
            "true",
        ),
        // A name that only runs read has no value, and is no variable of their solutions.
        (
            format!("SELECT ?c {{ {} MINUS {} }}", reading("c"), reading("d")),
            1,
            "true",
        ),
        (
            format!("SELECT ?y ?c {{ VALUES ?y {{ 5 }} {} }}", reading("c")),
            1,
            "5 true",
        ),
        (
            format!(
                "SELECT (COUNT(DISTINCT *) AS ?n) {{ {} UNION {{ BIND(true AS ?c) }} }}",
                reading("c")
            ),
            1,
            "1",
        ),
    ] {
        let query = SparqlParser::new().parse_query(&text).unwrap();
        for as_written in [false, true] {
            let put_in = [("x", value), ("z", 2)].map(|(name, value)| {
                let name = nrese_rdf::Variable::new_unchecked(name);
                (name, nrese_rdf::Literal::from(value).into())
            });
            let options = QueryOptions {
                pre_bound: Some(std::sync::Arc::new(put_in.into())),
                as_written,
                ..QueryOptions::default()
            };
            let got = read(evaluate_query(&engine.snapshot(), &query, &options));
            assert_eq!(got, want, "?x = {value}, as written: {as_written}: {text}");
        }
    }
}

/// The rows of `text` as [`shown`], over `turtle`.
fn over(turtle: &str, text: &str, options: &QueryOptions) -> String {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let turtle = format!(
        "@prefix : <{EX}> . @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> . \
         @prefix owl: <http://www.w3.org/2002/07/owl#> . {turtle}"
    );
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(turtle.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let text = format!("PREFIX : <{EX}> PREFIX bds: <http://www.bigdata.com/rdf/search#> {text}");
    let query = SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    read(evaluate_query(&engine.snapshot(), &query, options))
}

/// A text search starts its group's joins, and the group's BINDs see their rows as any other's: the
/// solutions of two arms, of two groups and of a LATERAL's rows are others.
#[test]
fn a_label_over_a_text_search_is_one_node_within_a_solution_alone() {
    let data = ":s :label \"stone bridge\" . :w :label \"wooden bridge\" .";
    for (text, want) in [
        (
            "SELECT ?x ?a ?b { ?t bds:search 'bridge' . ?x :label ?t \
             BIND(BNODE('k') AS ?a) BIND(BNODE('k') AS ?b) }",
            "s A A; w B B",
        ),
        (
            "SELECT ?x ?b { { ?t bds:search 'stone' . ?x :label ?t BIND(BNODE('k') AS ?b) } \
             UNION { ?t bds:search 'wooden' . ?x :label ?t BIND(BNODE('k') AS ?b) } }",
            "s A; w B",
        ),
        (
            "SELECT ?x ?a ?y ?b { { ?t bds:search 'stone' . ?x :label ?t BIND(BNODE('k') AS ?a) } \
             { ?u bds:search 'wooden' . ?y :label ?u BIND(BNODE('k') AS ?b) } }",
            "s A w B",
        ),
        (
            "SELECT ?x ?b { VALUES ?word { 'stone' 'wooden' } \
             LATERAL { ?t bds:search ?word . ?x :label ?t BIND(BNODE('k') AS ?b) } }",
            "s A; w B",
        ),
    ] {
        assert_eq!(over(data, text, &QueryOptions::default()), want, "{text}");
    }
}

/// OWL 2 QL rewriting makes a UNION of a group's triples, and brings those that share a blank node
/// together; its BINDs still have one solution for each of the group's.
#[test]
fn a_label_over_a_rewritten_group_is_one_node_within_a_solution_alone() {
    // `b` has an employer by its class alone, `a` a stated one.
    let data = ":Employee rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :worksFor ; \
                owl:someValuesFrom :Firm ] . \
                :a a :Employee ; :worksFor :f . :f a :Firm . :b a :Employee .";
    let options = QueryOptions {
        ql: Some(std::sync::Arc::new(QlRewriting::new(Closure {
            lists: true,
        }))),
        ..QueryOptions::default()
    };
    for (text, want) in [
        (
            "SELECT ?x ?a ?b { ?x :worksFor [] BIND(BNODE('k') AS ?a) BIND(BNODE('k') AS ?b) }",
            "a A A; b B B",
        ),
        (
            "SELECT ?n ?x ?b { { ?x :worksFor [] BIND(1 AS ?n) BIND(BNODE('k') AS ?b) } \
             UNION { ?x :worksFor [] BIND(2 AS ?n) BIND(BNODE('k') AS ?b) } }",
            "1 a A; 1 b B; 2 a C; 2 b D",
        ),
    ] {
        assert_eq!(over(data, text, &options), want, "{text}");
    }
}
