//! OWL 2 QL answers through existentials (docs/design/ql-rewriting.md): what the
//! tree-witness rewriting adds, its semantics for bags, and the guards of
//! docs/design/performance.md §0 (no change without tree witnesses; bounded rewritings).
//!
//! The data here is written closed, as the materialisation would leave it.

use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::ql::{Closure, Limits, QlRewriting};
use nrese_sparql::{QueryOptions, QueryResults, evaluate_query, plan_query};
use nrese_sparql_syntax::{Query, SparqlParser};

const PREFIXES: &str = "@prefix : <http://example.org/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
";

/// Employees work for an organisation; managers are employees; `worksFor` has the domain
/// `Person`. `ann` has a stated employer, `bob` and `cat` (a manager) don't.
const STAFF: &str = ":Employee rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
    :Manager rdfs:subClassOf :Employee .
    :worksFor rdfs:domain :Person .
    :ann a :Employee , :Person ; :worksFor :acme .
    :acme a :Organisation .
    :bob a :Employee .
    :cat a :Manager , :Employee .
    :dan a :Person ; :knows :ann .";

fn engine(turtle: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let text = format!("{PREFIXES}{turtle}");
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

fn parse(query: &str) -> Query {
    let text = format!("PREFIX : <http://example.org/> {query}");
    SparqlParser::new()
        .parse_query(&text)
        .unwrap_or_else(|e| panic!("{e}: {text}"))
}

fn on() -> QueryOptions {
    QueryOptions {
        ql: Some(Arc::new(QlRewriting::new(Closure { lists: true }))),
        ..QueryOptions::default()
    }
}

#[test]
fn a_declined_direct_writer_does_not_prepare_ql() {
    let e = engine(STAFF);
    let snapshot = e.snapshot();
    let query = parse("ASK { ?x :worksFor ?y }");
    for format in [
        nrese_sparql::ResultsFormat::Tsv,
        nrese_sparql::ResultsFormat::Csv,
    ] {
        let options = on();
        let mut bytes = Vec::new();
        assert!(
            nrese_sparql::write_results(&snapshot, &query, &options, format, None, &mut bytes)
                .is_none()
        );
        assert!(bytes.is_empty());
        // A declined writer must leave witness probes cold for the actual evaluator.
        let report = nrese_sparql::ql_report(&snapshot, &query, &options)
            .unwrap()
            .unwrap();
        assert!(report.checks > 0);
    }
}

/// The solutions, as sorted lines of `?var=value` (with repeats: bags).
fn rows(engine: &Engine, query: &str, options: &QueryOptions) -> Vec<String> {
    let snapshot = engine.snapshot();
    match evaluate_query(&snapshot, &parse(query), options).unwrap() {
        QueryResults::Solutions(solutions) => {
            let mut out: Vec<String> = solutions
                .map(|s| {
                    let s = s.unwrap();
                    let mut row: Vec<String> = s
                        .iter()
                        .map(|(v, t)| {
                            format!(
                                "?{}={}",
                                v.as_str(),
                                t.to_string().replace("http://example.org/", "")
                            )
                        })
                        .collect();
                    row.sort();
                    row.join(" ")
                })
                .collect();
            out.sort();
            out
        }
        QueryResults::Boolean(b) => vec![b.to_string()],
        QueryResults::Graph(triples) => {
            let mut out: Vec<String> = triples
                .map(|t| t.unwrap().to_string().replace("http://example.org/", ""))
                .collect();
            out.sort();
            out
        }
    }
}

#[test]
fn an_unprojected_employer_is_found_through_the_existential() {
    let e = engine(STAFF);
    let query = "SELECT ?x WHERE { ?x :worksFor ?y }";
    assert_eq!(rows(&e, query, &QueryOptions::default()), ["?x=<ann>"]);
    assert_eq!(rows(&e, query, &on()), ["?x=<ann>", "?x=<bob>", "?x=<cat>"]);
    // A blank node is existential too; a projected employer isn't.
    assert_eq!(
        rows(&e, "SELECT ?x WHERE { ?x :worksFor [] }", &on()),
        ["?x=<ann>", "?x=<bob>", "?x=<cat>"]
    );
    assert_eq!(
        rows(&e, "SELECT ?x ?y WHERE { ?x :worksFor ?y }", &on()),
        ["?x=<ann> ?y=<acme>"]
    );
    // The filler's class holds of the anonymous employer.
    assert_eq!(
        rows(
            &e,
            "SELECT ?x WHERE { ?x :worksFor ?y . ?y a :Organisation }",
            &on()
        ),
        ["?x=<ann>", "?x=<bob>", "?x=<cat>"]
    );
    // Used elsewhere in the query, it isn't existential.
    assert_eq!(
        rows(
            &e,
            "SELECT ?x WHERE { ?x :worksFor ?y . FILTER(?y != :none) }",
            &on()
        ),
        ["?x=<ann>"]
    );
}

#[test]
fn memberships_only_an_existential_gives_are_answers() {
    let e = engine(STAFF);
    // Every employee works for someone, so is in `worksFor`'s domain.
    assert_eq!(
        rows(&e, "SELECT ?x WHERE { ?x a :Person }", &on()),
        ["?x=<ann>", "?x=<bob>", "?x=<cat>", "?x=<dan>"]
    );
    assert_eq!(rows(&e, "ASK { :bob a :Person }", &on()), ["true"]);
    assert_eq!(
        rows(&e, "ASK { :bob a :Person }", &QueryOptions::default()),
        ["false"]
    );
}

#[test]
fn bags_count_each_answer_through_the_rewriting_once() {
    let e = engine(&format!("{STAFF} :ann :worksFor :initech ."));
    // `ann` has two stated employers: two rows, as without the rewriting; `bob` and `cat`
    // one each.
    assert_eq!(
        rows(&e, "SELECT ?x WHERE { ?x :worksFor ?y }", &on()),
        ["?x=<ann>", "?x=<ann>", "?x=<bob>", "?x=<cat>"]
    );
    assert_eq!(
        rows(&e, "SELECT DISTINCT ?x WHERE { ?x :worksFor ?y }", &on()),
        ["?x=<ann>", "?x=<bob>", "?x=<cat>"]
    );
    let count = |query: &str| rows(&e, query, &on());
    let n = |n: u32| {
        [format!(
            "?n=\"{n}\"^^<http://www.w3.org/2001/XMLSchema#integer>"
        )]
    };
    assert_eq!(
        count("SELECT (COUNT(?x) AS ?n) WHERE { ?x :worksFor ?y }"),
        n(4)
    );
    assert_eq!(
        count("SELECT (COUNT(*) AS ?n) WHERE { ?x :worksFor [] }"),
        n(4)
    );
    // `COUNT(*)` reads `?y` too: the pairs.
    assert_eq!(
        count("SELECT (COUNT(*) AS ?n) WHERE { ?x :worksFor ?y }"),
        n(2)
    );
    // Nothing but blank nodes: the materialised rows; the rewriting adds a row only where
    // the data has none.
    assert_eq!(
        rows(&e, "SELECT * WHERE { [] :worksFor [] }", &on()),
        [""; 2]
    );
}

#[test]
fn optional_and_construct_see_the_rewriting() {
    let e = engine(STAFF);
    assert_eq!(
        rows(
            &e,
            "SELECT ?x ?w WHERE { ?x a :Person OPTIONAL { ?x :worksFor [] BIND(true AS ?w) } }",
            &on()
        ),
        [
            "?w=\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> ?x=<ann>",
            "?w=\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> ?x=<bob>",
            "?w=\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> ?x=<cat>",
            "?x=<dan>",
        ]
    );
    assert_eq!(
        rows(
            &e,
            "CONSTRUCT { ?x a :Employed } WHERE { ?x :worksFor ?y }",
            &on()
        ),
        [
            "<ann> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <Employed>",
            "<bob> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <Employed>",
            "<cat> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <Employed>",
        ]
    );
}

#[test]
fn explain_shows_the_rewriting() {
    let e = engine(STAFF);
    let snapshot = e.snapshot();
    let plan = plan_query(
        &snapshot,
        &parse("SELECT ?x WHERE { ?x :worksFor ?y }"),
        &on(),
    )
    .unwrap();
    assert!(
        plan.rewrites.contains(&"ql-tree-witness"),
        "{:?}",
        plan.rewrites
    );
    assert!(
        plan.steps.iter().any(|s| s.operator == "union"),
        "{:?}",
        plan.steps
    );
    // Reading the asserted statements only, or a dataset of its own: not rewritten.
    let asserted = QueryOptions {
        read_model: nrese_engine::ReadModel::Asserted,
        ..on()
    };
    let plan = plan_query(
        &snapshot,
        &parse("SELECT ?x WHERE { ?x :worksFor ?y }"),
        &asserted,
    )
    .unwrap();
    assert!(!plan.rewrites.contains(&"ql-tree-witness"));
}

/// Guard (performance.md §0): a query without tree witnesses or affected class atoms plans
/// exactly as with the rewriting off; and a schema without generating axioms changes no
/// query.
#[test]
fn queries_without_tree_witnesses_plan_as_before() {
    let e = engine(STAFF);
    let snapshot = e.snapshot();
    let queries = [
        "SELECT ?x ?y WHERE { ?x :worksFor ?y }",
        "SELECT * WHERE { ?x :knows ?y . ?y :worksFor ?z }",
        "SELECT ?x WHERE { ?x a :Employee . ?x :worksFor :acme }",
        "SELECT ?x (COUNT(?y) AS ?n) WHERE { ?x :knows ?y } GROUP BY ?x",
        "SELECT ?x WHERE { ?x :knows ?y . ?y a :Manager } ORDER BY ?x LIMIT 3",
        "ASK { :ann :worksFor :acme }",
    ];
    for query in queries {
        let query = parse(query);
        let off = plan_query(&snapshot, &query, &QueryOptions::default()).unwrap();
        let with = plan_query(&snapshot, &query, &on()).unwrap();
        assert_eq!(
            (&off.rewrites, &off.steps),
            (&with.rewrites, &with.steps),
            "{query}"
        );
        // Nothing rewritten, and nothing missing (complete under the closure's regime).
        let mut nothing = nrese_sparql::ql::QlReport::<nrese_sparql::Completeness>::default();
        nothing.completeness.regime = with.ql.as_ref().and_then(|r| r.completeness.regime);
        nothing.completeness.state(nrese_sparql::Rows::Rewritten);
        assert_eq!(with.ql.unwrap_or_default(), nothing);
    }
    let plain = engine(
        ":Manager rdfs:subClassOf :Employee . :worksFor rdfs:domain :Person .
         :ann :worksFor :acme .",
    );
    let snapshot = plain.snapshot();
    for query in [
        "SELECT ?x WHERE { ?x :worksFor ?y }",
        "SELECT ?x WHERE { ?x a :Person }",
    ] {
        let query = parse(query);
        let off = plan_query(&snapshot, &query, &QueryOptions::default()).unwrap();
        let with = plan_query(&snapshot, &query, &on()).unwrap();
        assert_eq!(
            (&off.rewrites, &off.steps),
            (&with.rewrites, &with.steps),
            "{query}"
        );
        // Nothing rewritten, and nothing missing (complete under the closure's regime).
        let mut nothing = nrese_sparql::ql::QlReport::<nrese_sparql::Completeness>::default();
        nothing.completeness.regime = with.ql.as_ref().and_then(|r| r.completeness.regime);
        nothing.completeness.state(nrese_sparql::Rows::Rewritten);
        assert_eq!(with.ql.unwrap_or_default(), nothing);
    }
}

/// Guard (performance.md §0): rewritings are bounded (design §5); past a bound the
/// pattern runs as written and EXPLAIN says so.
#[test]
fn rewritings_stay_within_their_bounds() {
    // Each node has a successor that has one: chains of any length below every node.
    let e = engine(
        ":Node rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :next ;
            owl:someValuesFrom :Node ] .
         :a a :Node .",
    );
    let snapshot = e.snapshot();
    let chain = |n: usize| {
        let steps: Vec<String> = (0..n)
            .map(|i| format!("?v{i} :next ?v{} .", i + 1))
            .collect();
        format!("SELECT ?v0 WHERE {{ {} }}", steps.join(" "))
    };
    // Eight steps: a witness per suffix of the chain, nine branches.
    let plan = plan_query(&snapshot, &parse(&chain(8)), &on()).unwrap();
    assert!(plan.rewrites.contains(&"ql-tree-witness"));
    let unions = plan.steps.iter().filter(|s| s.operator == "union").count();
    assert!(unions <= 2 * 9, "{unions} unions: {:?}", plan.steps);
    assert_eq!(rows(&e, &chain(8), &on()), ["?v0=<a>"]);
    // Past the bound on existential variables: as written.
    let plan = plan_query(&snapshot, &parse(&chain(20)), &on()).unwrap();
    assert!(plan.rewrites.contains(&"ql-limit"));
    assert!(!plan.rewrites.contains(&"ql-tree-witness"));
    let off = plan_query(&snapshot, &parse(&chain(20)), &QueryOptions::default()).unwrap();
    assert_eq!(off.steps, plan.steps);
    // A tight bound on branches.
    let tight = QueryOptions {
        ql: Some(Arc::new(
            QlRewriting::new(Closure { lists: true }).with_limits(Limits {
                branches: 4,
                ..Limits::default()
            }),
        )),
        ..QueryOptions::default()
    };
    let plan = plan_query(&snapshot, &parse(&chain(8)), &tight).unwrap();
    assert!(plan.rewrites.contains(&"ql-limit"));
}

/// `:a` has a `:p` only by its class, `:b` two stored ones, and `:c` both; each has one or two `:q`.
const PARTNERS: &str =
    ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
    :a a :C ; :q :u , :v . :b :p :m , :n ; :q :u . :c a :C ; :p :n ; :q :w .";

/// Spec (docs/design/ql-rewriting.md §3): beside a label on both sides of a path, a row comes once for each match of a
/// variable that nobody reads.
#[test]
fn beside_a_shared_label_an_unread_variable_counts_its_matches() {
    let e = engine(PARTNERS);
    let body = "?x :p _:m . ?x :q ?z . ?x :e* ?k . ?k :p _:m";
    assert_eq!(
        rows(&e, &format!("SELECT ?x WHERE {{ {body} }}"), &on()),
        ["?x=<a>", "?x=<a>", "?x=<b>", "?x=<b>", "?x=<c>"]
    );
    let count = format!("SELECT (COUNT(?x) AS ?n) WHERE {{ {body} }}");
    let five = "?n=\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>";
    assert_eq!(rows(&e, &count, &on()), [five]);
}

/// Spec (docs/design/ql-rewriting.md §3): so it does for each match of another blank node, on one side of the path or
/// on both.
#[test]
fn beside_a_shared_label_another_blank_node_counts_its_matches() {
    let e = engine(PARTNERS);
    for more in ["", " ; :q _:n"] {
        let query =
            format!("SELECT ?x WHERE {{ ?x :p _:m ; :q _:n . ?x :e* ?k . ?k :p _:m{more} }}");
        assert_eq!(
            rows(&e, &query, &on()),
            ["?x=<a>", "?x=<a>", "?x=<b>", "?x=<b>", "?x=<c>"],
            "{query}"
        );
    }
}

/// Spec (docs/design/ql-rewriting.md §3): an `OFFSET` over patterns that a label joins counts solutions, whoever asks
/// for a set. `:c` is one, though its class and a statement both give it a `:p`.
#[test]
fn an_offset_over_a_shared_label_counts_solutions() {
    let e = engine(PARTNERS);
    let one = ":c :p _:m . ?x :e* :c . :c :p _:m . FILTER(?x = :c)";
    for tail in ["OFFSET 1", "LIMIT 1 OFFSET 1"] {
        let inner = format!("SELECT ?x WHERE {{ {one} }} {tail}");
        for (query, right) in [
            (format!("ASK {{ {one} }} {tail}"), "false"),
            (
                format!("ASK {{ :a :q :u FILTER EXISTS {{ {inner} }} }}"),
                "false",
            ),
            (
                format!("ASK {{ :a :q :u FILTER NOT EXISTS {{ {inner} }} }}"),
                "true",
            ),
            (format!("ASK {{ ?x :q :w MINUS {{ {inner} }} }}"), "true"),
        ] {
            assert_eq!(rows(&e, &query, &on()), [right], "{query}");
        }
        let query = format!("SELECT DISTINCT ?x WHERE {{ {{ {inner} }} }}");
        assert!(rows(&e, &query, &on()).is_empty(), "{query}");
    }
}

/// Spec (docs/design/ql-rewriting.md §3, §5): both hold too where a triple term with a variable stands among the
/// triples that a label joins: a row for each match, and as many blank nodes on each side as alone.
#[test]
fn a_triple_term_beside_a_shared_label_changes_no_count_and_no_bound() {
    let e = engine(&format!(
        "{PARTNERS} :a :id :i . :r :says <<( :a :is :o )>> ."
    ));
    let said = ":r :says <<( ?x :is :o )>> . ?x :e* ?k . ?k :p _:m";
    let query = format!("SELECT ?x WHERE {{ ?x :p _:m . ?x :q ?z . {said} }}");
    assert_eq!(rows(&e, &query, &on()), ["?x=<a>"; 2], "{query}");
    let nodes = vec!["[]"; 14].join(" , ");
    let query = format!("SELECT ?x WHERE {{ ?x :p _:m ; :id {nodes} . {said} ; :id {nodes} }}");
    assert_eq!(rows(&e, &query, &on()), ["?x=<a>"], "{query}");
}

/// Spec (docs/design/ql-rewriting.md §3): in a query where no label joins patterns, a pattern has one row for each
/// answer that only the rewriting finds; beside patterns that a label joins it counts solutions as they do, and so
/// does an `OFFSET` over it.
#[test]
fn a_pattern_counts_solutions_where_a_label_joins_others() {
    let e = engine(PARTNERS);
    let alone = "?x :p _:n . ?x :q ?z";
    let joined = "?y :p _:m . ?y :e* :a . ?y :p _:m";
    assert_eq!(
        rows(&e, &format!("SELECT ?x WHERE {{ {alone} }}"), &on()),
        ["?x=<a>", "?x=<b>", "?x=<b>", "?x=<c>"]
    );
    let query = format!("SELECT ?x ?y WHERE {{ {{ {alone} }} UNION {{ {joined} }} }}");
    assert_eq!(
        rows(&e, &query, &on()),
        ["?x=<a>", "?x=<a>", "?x=<b>", "?x=<b>", "?x=<c>", "?y=<a>"]
    );
    let query = format!(
        "ASK {{ {{ {alone} FILTER(?x = :a) }} UNION {{ {joined} FILTER(?y = :u) }} }} OFFSET 1"
    );
    assert_eq!(rows(&e, &query, &on()), ["true"], "{query}");
}

/// Spec (docs/design/ql-rewriting.md §3): three nodes of a pattern that may each be unnamed leave a fourth's matches
/// apart, whoever else is in the data. An answer that counts there says that a row may come too seldom, and under a
/// negation that it may be wrong.
#[test]
fn beside_a_shared_label_several_unnamed_nodes_keep_the_counts() {
    let some = |p: &str| {
        format!(
            ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :{p} ; owl:someValuesFrom owl:Thing ] . "
        )
    };
    let axioms = |of: &[&str]| of.iter().map(|p| some(p)).collect::<String>();
    let data = ":a a :C ; :r :u , :v . ";
    for more in ["", ":b a :C ."] {
        let e = engine(&format!("{}{data}{more}", axioms(&["p", "q", "r"])));
        let query = "SELECT ?x WHERE { ?x :p _:m ; :q _:n ; :r _:o . ?x :e* ?y . ?y :r _:o }";
        let a = rows(&e, query, &on()).into_iter().filter(|r| r == "?x=<a>");
        assert_eq!(a.count(), 2, "{more}");
    }
    let e = engine(&format!(
        "{}{data} :b a :C . owl:Thing rdfs:subClassOf :All .",
        axioms(&["p", "q", "r", "s"])
    ));
    let body = "?x :p _:m ; :q _:n ; :s [] ; :r _:o . ?x :e* ?y . ?y :r _:o";
    // The branch that leaves none of three unnamed asks whether `?x` is an individual: a kind of its own.
    let query = "SELECT ?x WHERE { ?x a :All ; :p _:m ; :q [] ; :r [] . ?x :e* :a . ?x :p _:m }";
    assert_eq!(rows(&e, query, &on()), ["?x=<a>"; 2]);
    for (query, word) in [
        (format!("SELECT ?x WHERE {{ {body} }}"), "sound-only"),
        (
            format!("ASK {{ FILTER NOT EXISTS {{ SELECT ?x WHERE {{ {body} }} OFFSET 2 }} }}"),
            "unsound",
        ),
    ] {
        let report = nrese_sparql::ql_report(&e.snapshot(), &parse(&query), &on()).unwrap();
        assert_eq!(report.unwrap().completeness.as_str(), word, "{query}");
    }
}

/// Spec (docs/design/ql-rewriting.md §3): a count doesn't hang on how a blank node is called.
#[test]
fn a_count_stays_where_a_blank_node_is_renamed() {
    let e = engine(
        ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :s ; owl:someValuesFrom owl:Thing ] .
         :D rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom owl:Thing ] .
         :s rdfs:subPropertyOf :p , [ owl:inverseOf :r ] .
         :a a :C ; :p :m1 . :m1 a :D ; :r :n2 . :d a :D .",
    );
    for m in ["_:m", "_:z"] {
        let query = format!("SELECT ?x WHERE {{ ?x :p {m} . {m} :r _:n . ?x :e* ?k . ?k :p {m} }}");
        assert_eq!(rows(&e, &query, &on()), ["?x=<a>"; 2], "{query}");
    }
}

/// Spec (docs/design/ql-rewriting.md §3): the branches whose names stand for the most different things come first: a
/// name that a fold makes one with another tells no rows apart.
#[test]
fn the_branches_that_tell_most_rows_apart_come_first() {
    let some = |c: &str, p: &str| {
        format!(
            ":{c} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty {p} ; owl:someValuesFrom owl:Thing ] . "
        )
    };
    let e = engine(&format!(
        "{}{} :s rdfs:subPropertyOf :p , [ owl:inverseOf :r ] .
         :a a :C ; :p :m1 , :m2 . :m1 a :D . :m2 a :D .",
        some("C", ":s"),
        some("D", ":r")
    ));
    for body in [
        "?x :p _:m . _:m :r _:n . ?x :e* ?k . ?k :p _:m",
        "?x :p _:z . _:z :r _:n . ?x :e* ?k . ?k :p _:z",
        "?x :p _:m . _:m :r _:n , _:o . ?x :e* ?k . ?k :p _:m",
    ] {
        let query = format!("SELECT ?x WHERE {{ {body} }}");
        assert_eq!(rows(&e, &query, &on()), ["?x=<a>"; 2], "{query}");
    }
}

/// Spec (docs/design/ql-rewriting.md §3, §7): where a label joins patterns and the axioms add to one, an answer that
/// counts solutions says that a row may come too seldom; one that counts none says `complete`, as one does to whose
/// pattern nothing was added.
#[test]
fn an_answer_that_counts_beside_a_joined_label_says_so() {
    let some = |c: &str, p: &str, f: &str| {
        format!(
            ":{c} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty {p} ; owl:someValuesFrom {f} ] . "
        )
    };
    let thing = "owl:Thing";
    let back = ":s rdfs:subPropertyOf :p , [ owl:inverseOf :r ] . ";
    let cases = [
        // Three nodes that may each be unnamed.
        (
            [
                some("C", ":p", thing),
                some("C", ":q", thing),
                some("C", ":r", thing),
            ]
            .concat()
                + ":a a :C ; :r :u , :v . :b a :C .",
            "?x :p _:m ; :q _:n ; :r _:o . ?x :e* ?y . ?y :r _:o",
        ),
        // A chain whose next node may be its start.
        (
            [some("C", ":s", thing), some("D", ":r", thing)].concat()
                + back
                + ":a a :C ; :p :m1 , :m2 . :m1 a :D . :m2 a :D .",
            "?x :p _:m . _:m :r _:n , _:o . ?x :e* ?k . ?k :p _:m",
        ),
        (
            [
                some("C", ":s", ":E"),
                some("D", ":r", ":F"),
                some("F", ":q", thing),
            ]
            .concat()
                + back
                + ":a a :C ; :p :m1 ; :q :u , :v . :m1 a :D .",
            "?x :p _:m . _:m :r _:n . _:n :q _:o . ?x :e* ?k . ?k :p _:m",
        ),
        // An edge that either end may be implied of.
        (
            [
                some("C", ":p", thing),
                some("D", "[ owl:inverseOf :p ]", thing),
            ]
            .concat()
                + ":a a :C . :b a :C . :d a :D .",
            "?x :id :one . _:m :p _:n . :a :e* :a . _:m :p _:n",
        ),
        // A class of the query states the edge that joins.
        (
            [some("C", ":p", thing), some("C", ":q", thing)].concat()
                + ":q rdfs:domain :B . :a a :C ; :p :u , :v .",
            "?x :p _:m . ?x :e* :a . ?x :p _:m . ?x a :C , :B",
        ),
        // A named subject, whose partners' next nodes may be itself.
        (
            [
                some("C", ":s", ":E1"),
                some("C", ":s2", ":E2"),
                some("E1", ":t", thing),
                some("E2", ":r", thing),
            ]
            .concat()
                + back
                + ":s2 rdfs:subPropertyOf :p , [ owl:inverseOf :t ] .
                   :a a :C ; :p :m1 , :m2 . :m1 a :E1 ; :r :d .",
            "?x :id :one . :a :p _:m . _:m :t _:w ; :r _:n . :a :e* :a . :a :p _:m",
        ),
    ];
    for (data, body) in cases {
        let e = engine(&format!("{data} :a :id :one ."));
        for (query, told) in [
            (format!("SELECT ?x WHERE {{ {body} }}"), "sound-only"),
            (
                format!("SELECT (COUNT(?x) AS ?n) WHERE {{ {body} }}"),
                "sound-only",
            ),
            (format!("ASK {{ {body} }} OFFSET 1"), "sound-only"),
            (
                format!("ASK {{ FILTER NOT EXISTS {{ SELECT ?x WHERE {{ {body} }} OFFSET 1 }} }}"),
                "unsound",
            ),
            (format!("SELECT DISTINCT ?x WHERE {{ {body} }}"), "complete"),
            (
                format!("SELECT (COUNT(DISTINCT ?x) AS ?n) WHERE {{ {body} }}"),
                "complete",
            ),
            (format!("ASK {{ {body} }}"), "complete"),
            (
                format!("ASK {{ FILTER NOT EXISTS {{ {body} }} }}"),
                "complete",
            ),
            (
                "SELECT ?x WHERE { ?x :id _:m . ?x :e* ?k . ?k :id _:m }".to_owned(),
                "complete",
            ),
        ] {
            let report = nrese_sparql::ql_report(&e.snapshot(), &parse(&query), &on()).unwrap();
            assert_eq!(report.unwrap().completeness.as_str(), told, "{query}");
        }
    }
}

/// Spec (docs/design/ql-rewriting.md §3, §7; SPARQL 1.1 §17.4.2.9, §17.4.2.12): where a label joins patterns, a value
/// drawn for each solution counts solutions, also under a `DISTINCT` or in a CONSTRUCT, and the answer says that a row
/// may come too seldom. An expression that is the same for equal solutions counts none.
#[test]
fn a_value_drawn_for_each_solution_counts_solutions_beside_a_joined_label() {
    let some = |p: &str| {
        format!(
            ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :{p} ; owl:someValuesFrom owl:Thing ] . "
        )
    };
    let stated = "?x a :C ; :p _:m . ?x :e* ?k . ?x :p _:m";
    let by_domain = "?x :p _:m . ?x :e* :a . ?x :p _:m . ?x a :C , :B";
    let keys = format!("SELECT ?id WHERE {{ {by_domain} }} GROUP BY (BNODE() AS ?id)");
    let one = "?n=\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>";
    let own = engine(&format!("{} :a a :C ; :p :m1 , :m2 .", some("p")));
    let domain = engine(&format!(
        "{}{} :q rdfs:domain :B . :a a :C ; :p :u , :v .",
        some("p"),
        some("q")
    ));
    // Each with how many rows it has, and its first where that isn't drawn.
    let drawn = [
        (
            &own,
            format!("SELECT DISTINCT ?x ?u WHERE {{ {stated} BIND(UUID() AS ?u) }}"),
            2,
            "",
            "sound-only",
        ),
        (
            &own,
            format!("CONSTRUCT {{ ?u :about ?x }} WHERE {{ {stated} BIND(UUID() AS ?u) }}"),
            2,
            "",
            "sound-only",
        ),
        (
            &own,
            format!("SELECT DISTINCT ?x ?u WHERE {{ {stated} LATERAL {{ BIND(UUID() AS ?u) }} }}"),
            2,
            "",
            "sound-only",
        ),
        (
            &own,
            format!("SELECT DISTINCT ?x WHERE {{ {stated} FILTER(RAND() < 2) }}"),
            1,
            "?x=<a>",
            "sound-only",
        ),
        (
            &own,
            format!("SELECT DISTINCT ?x ?u WHERE {{ {stated} BIND(STR(?x) AS ?u) }}"),
            1,
            "",
            "complete",
        ),
        (
            &own,
            format!("SELECT DISTINCT ?x WHERE {{ {stated} FILTER(STRLEN(STR(?x)) > 0) }}"),
            1,
            "?x=<a>",
            "complete",
        ),
        (
            &domain,
            format!("SELECT (COUNT(*) AS ?n) WHERE {{ {{ {keys} }} }}"),
            1,
            one,
            "sound-only",
        ),
        (
            &domain,
            format!("SELECT (COUNT(DISTINCT BNODE()) AS ?n) WHERE {{ {by_domain} }}"),
            1,
            one,
            "sound-only",
        ),
        (
            &domain,
            format!("ASK {{ FILTER NOT EXISTS {{ {{ {keys} OFFSET 1 }} }} }}"),
            1,
            "true",
            "unsound",
        ),
    ];
    // An endpoint asked for each solution gives each an answer of its own; one that is joined is asked once.
    for (call, told) in [
        (
            "LATERAL { SERVICE <urn:other> { ?b :about ?x } }",
            "sound-only",
        ),
        ("SERVICE <urn:other> { ?b :about ?x }", "complete"),
    ] {
        let query = parse(&format!(
            "SELECT DISTINCT ?x ?b WHERE {{ {stated} {call} }}"
        ));
        let report = nrese_sparql::ql_report(&own.snapshot(), &query, &on()).unwrap();
        assert_eq!(report.unwrap().completeness.as_str(), told, "{call}");
    }
    for (e, query, count, first, told) in drawn {
        let got = rows(e, &query, &on());
        assert_eq!(got.len(), count, "{query}: {got:?}");
        assert!(first.is_empty() || got[0] == first, "{query}: {got:?}");
        let report = nrese_sparql::ql_report(&e.snapshot(), &parse(&query), &on()).unwrap();
        assert_eq!(report.unwrap().completeness.as_str(), told, "{query}");
    }
}

/// Spec (docs/design/ql-rewriting.md §3): whether a pattern counts its solutions hangs on that pattern: not on a search
/// elsewhere in the query, nor on what an `OFFSET` elsewhere asks for.
#[test]
fn what_stands_elsewhere_changes_no_count() {
    let e = engine(
        ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
         :any owl:equivalentProperty owl:topObjectProperty .
         :a a :C ; :q :u , :v ; :r :o .",
    );
    let score = "<http://www.ontotext.com/owlim/lucene#score>";
    let body = "?x :p _:m . ?x :q [] . ?x :e* :a . ?x :p _:m";
    for query in [
        format!("ASK {{ {body} }} OFFSET 1"),
        format!("ASK {{ {{ {body} }} UNION {{ :s {score} [] }} }} OFFSET 1"),
        "ASK { :a :r _:m . :a :e* :a . :a :r _:m . :a :any :o } LIMIT 1".to_owned(),
    ] {
        assert_eq!(rows(&e, &query, &on()), ["true"], "{query}");
    }
    // The pair counts once in a query without such a label too.
    let query = "SELECT ?x WHERE { :a :r ?x . :a :any :o }";
    assert_eq!(rows(&e, query, &on()), ["?x=<o>"]);
}

/// Spec (docs/design/ql-rewriting.md §2, §5): a blank node label on both sides of a property path is one node, also
/// where each side has as many nodes without a name as one pattern may have, and along several paths.
#[test]
fn a_label_across_paths_keeps_its_rows_beside_many_nodes() {
    let e = engine(
        ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
         :a a :C ; :id :i . :b :id :i .",
    );
    let side = |labels: &str, nodes: usize| {
        let nodes = vec!["[]"; nodes].join(" , ");
        format!("?x :p {labels} ; :id {nodes} .")
    };
    let (path, last) = ("?x :e* :a .", side("_:n", 15));
    for body in [
        format!("{} {path} {}", side("_:n", 15), last),
        format!(
            "{} {path} {} {path} {last}",
            side("_:m", 15),
            side("_:m , _:n", 14)
        ),
    ] {
        let query = format!("SELECT ?x WHERE {{ {body} }}");
        assert_eq!(rows(&e, &query, &on()), ["?x=<a>"], "{query}");
    }
    // One pattern with more than 16 runs as written, and the answer says so: alone, and where the path goes for it
    // says nothing.
    let many = side("_:n", 16);
    for body in [many.clone(), format!("{many} _:n :e* _:n .")] {
        let query = parse(&format!("SELECT ?x WHERE {{ {body} }}"));
        let plan = plan_query(&e.snapshot(), &query, &on()).unwrap();
        assert!(plan.rewrites.contains(&"ql-limit"), "{body}");
    }
    // Where a label joins patterns, one of them may have more: beside it, and as a side of the path.
    for body in [
        format!("{{ ?y :p _:m . ?y :e* :b . ?y :p _:m }} UNION {{ {many} }}"),
        format!("{many} {path} ?x :p _:n ."),
    ] {
        let query = format!("SELECT ?x WHERE {{ {body} }}");
        assert_eq!(rows(&e, &query, &on()), ["?x=<a>"], "{query}");
    }
    // An `OFFSET` over it counts solutions.
    let star = vec!["[]"; 16].join(" , ");
    let e = engine(
        ":C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
         :a a :C ; :p :u ; :r :o . :z a :C .",
    );
    let query = format!(
        "ASK {{ :a :r _:m . :a :e* :a . :a :r _:m . FILTER NOT EXISTS {{ SELECT ?x WHERE {{ ?x :p [] ; :r {star} FILTER(?x = :a) }} OFFSET 1 }} }}"
    );
    assert_eq!(rows(&e, &query, &on()), ["true"], "{query}");
}

/// Spec (design §8: a printed query answers as the store with the rewriting does): the
/// printed query carries the rewriting's own word. `complete` where the rewriting follows all
/// that the query reads, over no data too; not where it reads what the rewriting doesn't follow.
#[test]
fn a_printed_query_carries_the_rewritings_word() {
    use nrese_sparql::ql::{PrintForm, Printed};
    let transitive = format!("{STAFF} :worksFor a owl:TransitiveProperty .");
    let reads = "SELECT ?x WHERE { ?x :worksFor ?y }";
    for (data, query, word) in [
        ("", "ASK {}", "complete"),
        (STAFF, "ASK {}", "complete"),
        (STAFF, reads, "complete"),
        (transitive.as_str(), reads, "sound-only"),
    ] {
        let snapshot = engine(data).snapshot();
        for form in [PrintForm::Values, PrintForm::Paths] {
            let printed = nrese_sparql::ql::print(&snapshot, &parse(query), form).unwrap();
            let Printed::Query { completeness, .. } = printed else {
                panic!("{query}: {printed:?}")
            };
            let told = (completeness.as_str(), completeness.reasons.is_empty());
            assert_eq!(told, (word, word == "complete"), "{query}, {}", form.name());
        }
    }
}

/// Incompleteness is never silent (design §7): what the rewriting doesn't follow is
/// reported with the plan, and the answers stay as they are.
#[test]
fn incompleteness_is_reported_never_silent() {
    let status = |e: &Engine, query: &str| {
        let plan = plan_query(&e.snapshot(), &parse(query), &on()).unwrap();
        let ql = plan.ql.expect("the rewriting applies");
        (
            ql.completeness.as_str(),
            ql.completeness
                .reasons
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" | "),
        )
    };
    let pure = engine(STAFF);
    assert_eq!(
        status(&pure, "SELECT ?x WHERE { ?x :worksFor ?y }"),
        ("complete", String::new())
    );
    // A transitive worksFor meets the existential: its answers may be missing.
    let mixed = engine(&format!("{STAFF} :worksFor a owl:TransitiveProperty ."));
    let (state, reasons) = status(&mixed, "SELECT ?x WHERE { ?x :worksFor ?y }");
    assert_eq!(state, "sound-only");
    assert!(reasons.contains("worksFor> is transitive"), "{reasons}");
    // A term no hazard reaches stays complete.
    assert_eq!(
        status(&mixed, "SELECT ?x WHERE { ?x :knows ?y }").0,
        "complete"
    );
    // Patterns the rewriting doesn't enter, and variable predicates.
    let (state, reasons) = status(&pure, "SELECT ?x WHERE { ?x a :Person ; :worksFor+ ?y }");
    assert_eq!(state, "sound-only");
    assert!(reasons.contains("inside a property path"), "{reasons}");
    assert_eq!(
        status(&pure, "SELECT ?x ?p WHERE { ?x ?p [] }").0,
        "sound-only"
    );
    // The answers don't change for it.
    assert_eq!(
        rows(&mixed, "SELECT ?x WHERE { ?x :worksFor ?y }", &on()),
        ["?x=<ann>", "?x=<bob>", "?x=<cat>"]
    );
}

/// The schema read at the snapshot includes what the rewriting doesn't follow: a chain
/// through the role of an existential is reported (found by the mixed differential test).
#[test]
fn chains_in_the_store_are_hazards() {
    let e = engine(&format!(
        "{STAFF} :leads owl:propertyChainAxiom ( :worksFor :partOf ) ."
    ));
    let plan = plan_query(
        &e.snapshot(),
        &parse("SELECT ?x WHERE { ?x :worksFor ?y }"),
        &on(),
    )
    .unwrap();
    let ql = plan.ql.expect("the rewriting applies");
    assert_eq!(ql.completeness.as_str(), "sound-only");
    assert!(
        ql.completeness
            .reasons
            .iter()
            .any(|r| r.text.contains("property chain")),
        "{:?}",
        ql.completeness
    );
}

/// The research review's case, with its names: existentials feeding a transitive role.
/// `e1` is a certain answer through two anonymous individuals and the transitive shortcut;
/// the closure (here: `e1 a Engine`, nothing more) and the rewriting miss it, and the
/// answer says so, naming `partOf`.
#[test]
fn existentials_feeding_a_transitive_role_are_flagged() {
    let e = engine(
        ":Engine rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :partOf ;
            owl:someValuesFrom :Car ] .
         :Car rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :partOf ;
            owl:someValuesFrom :Fleet ] .
         :partOf a owl:TransitiveProperty .
         :e1 a :Engine .",
    );
    let query = "SELECT ?x { ?x :partOf ?f . ?f a :Fleet }";
    assert_eq!(rows(&e, query, &on()), Vec::<String>::new());
    let plan = plan_query(&e.snapshot(), &parse(query), &on()).unwrap();
    let completeness = plan.ql.expect("the rewriting applies").completeness;
    assert_eq!(completeness.as_str(), "sound-only");
    assert!(
        completeness
            .reasons
            .iter()
            .any(|r| r.source == "ql" && r.text.contains("partOf> is transitive")),
        "{completeness:?}"
    );
}

/// A query's answer through the rewriting and its status: `(answer, status, reasons)`.
fn answered(e: &Engine, query: &str) -> (String, String, String) {
    let plan = plan_query(&e.snapshot(), &parse(query), &on()).unwrap();
    let ql = plan.ql.expect("the rewriting applies");
    let reasons: Vec<String> = ql
        .completeness
        .reasons
        .iter()
        .map(|r| r.to_string())
        .collect();
    (
        rows(e, query, &on()).join(" "),
        ql.completeness.as_str().to_owned(),
        reasons.join(" | "),
    )
}

/// The restriction `≥ n R.⊤` in Turtle.
fn at_least(n: u32, property: &str) -> String {
    format!(
        "[ a owl:Restriction ; owl:onProperty {property} ; owl:minCardinality \
         \"{n}\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> ]"
    )
}

/// An individual asserted to be in an existential has a successor there (OWL 2 Direct
/// Semantics): `p : ∃S.A` entails `ASK { :p :S ?y . ?y a :A }`, `ASK { :p :S+ ?y . ?y
/// a :A }` and `ASK { ?y a :A }`. A class assertion of a class expression is outside OWL 2 QL (OWL 2 Profiles
/// §3.2: a QL `ClassAssertion` names a class), so the rewriting needn't find the answer,
/// but then the status must say `sound-only` (design §7). The same for `p : ∃S.(≥ 2 R.⊤)`
/// with `≥ 2 R.⊤ ⊑ A`, a schema the rewriting has nothing to read in (#42's S3), and with a
/// schema it does read.
#[test]
fn asserted_existentials_are_answered_or_reported() {
    let some = |filler: &str| {
        format!(":p a [ a owl:Restriction ; owl:onProperty :S ; owl:someValuesFrom {filler} ] .")
    };
    let two = at_least(2, ":R");
    let elsewhere = ":Q rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :T ;
        owl:someValuesFrom :B ] .";
    let cases = [
        ("plain", some(":A")),
        (
            "minimum",
            format!("{} {two} rdfs:subClassOf :A .", some(&two)),
        ),
        ("with a schema", format!("{} {elsewhere}", some(":A"))),
        // Members with reserved names, which the OWL reader leaves out, before `:p`:
        // `:p`'s membership must still be read.
        (
            "behind reserved names",
            "_:e a owl:Restriction ; owl:onProperty :S ; owl:someValuesFrom :A .
            <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> a _:e . owl:Restriction a _:e .
            :p a _:e ."
                .to_owned(),
        ),
    ];
    let mut wrong = Vec::new();
    for (name, turtle) in &cases {
        let e = engine(turtle);
        for query in [
            "ASK { :p :S ?y . ?y a :A }",
            "ASK { :p :S+ ?y . ?y a :A }",
            "ASK { ?y a :A }",
        ] {
            let (answer, status, reasons) = answered(&e, query);
            if answer != "true" && status != "sound-only" {
                wrong.push(format!("{name}, {query}: {answer}, {status} ({reasons})"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A left side every individual is in classifies the anonymous ones too: with `P ⊑ ∃S` and
/// `p : P`, `L ⊑ A` entails `ASK { :p :S ?y . ?y a :A }` for `L` = `⊤ ⊓ ≥ 0 R.⊤`, `B ⊔ ¬B`
/// or `¬⊥`, each equivalent to `⊤` (OWL 2 Direct Semantics). Each is outside OWL 2 QL (OWL
/// 2 Profiles §3.2.3: a QL subclass expression is a class, `owl:Thing` included, or `∃R.⊤`),
/// so the answer is `true` or the status `sound-only`. Also without `P ⊑ ∃S`, where the
/// open left side's own conclusion is the existential: `¬⊥ ⊑ ∃S.A`.
///
/// Guards (they pass on the base too): `⊤ ⊑ A` the rewriting reads: `true`, complete.
/// `∃R.C ⊑ A` doesn't hold of `S`'s successor (a model gives it no `R` edge): `false`,
/// complete.
#[test]
fn left_sides_any_individual_is_in_are_answered_or_reported() {
    let base = ":P rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :S ;
            owl:someValuesFrom owl:Thing ] .
        :p a :P .";
    let some_r = "[ a owl:Restriction ; owl:onProperty :R ; owl:someValuesFrom :C ]";
    let not_nothing = "[ owl:complementOf owl:Nothing ]";
    let open = [
        format!("[ owl:intersectionOf ( owl:Thing {} ) ]", at_least(0, ":R")),
        "[ owl:unionOf ( :B [ owl:complementOf :B ] ) ]".to_owned(),
        not_nothing.to_owned(),
    ];
    let query = "ASK { :p :S ?y . ?y a :A }";
    let mut cases: Vec<(String, String)> = open
        .iter()
        .map(|left| (left.clone(), format!("{base} {left} rdfs:subClassOf :A .")))
        .collect();
    cases.push((
        format!("{not_nothing} ⊑ ∃S.A"),
        format!(
            ":p a :P . {not_nothing} rdfs:subClassOf [ a owl:Restriction ;
                owl:onProperty :S ; owl:someValuesFrom :A ] ."
        ),
    ));
    let mut wrong = Vec::new();
    for (name, turtle) in &cases {
        let e = engine(turtle);
        let (answer, status, reasons) = answered(&e, query);
        if answer != "true" && status != "sound-only" {
            wrong.push(format!("{name}: {answer}, {status} ({reasons})"));
        }
    }
    // Guards.
    for (left, expected) in [("owl:Thing", "true"), (some_r, "false")] {
        let e = engine(&format!("{base} {left} rdfs:subClassOf :A ."));
        let (answer, status, reasons) = answered(&e, query);
        if (answer.as_str(), status.as_str()) != (expected, "complete") {
            wrong.push(format!("{left}: {answer}, {status} ({reasons})"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the order of the reasons): with `⊤ ⊑ A` and `⊤ ⊑ B`, an answer variable in each
/// class is every individual, and the reader is told so for both classes; loaded in either
/// order, the two reasons are told in the same order.
#[test]
fn every_individual_reasons_are_told_in_the_same_order_in_every_load_order() {
    let (a, b) = (
        "owl:Thing rdfs:subClassOf :A .",
        "owl:Thing rdfs:subClassOf :B .",
    );
    let query = "SELECT ?x ?y WHERE { ?x a :A . ?y a :B }";
    let told = [format!("{a} {b} :x a :A ."), format!("{b} {a} :x a :A .")].map(|turtle| {
        let (_, _, reasons) = answered(&engine(&turtle), query);
        (reasons.split(" | "))
            .filter(|reason| reason.contains("are every individual"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    for (load, reasons) in ["A first", "B first"].iter().zip(&told) {
        let named = |class| reasons.iter().any(|r| r.contains(class));
        assert!(
            reasons.len() == 2 && named("example.org/A>") && named("example.org/B>"),
            "setup, {load}: both classes must be told as every individual: {reasons:#?}"
        );
    }
    assert_eq!(
        told[0], told[1],
        "A first, then B first: told in different orders"
    );
}

/// `EXISTS`, `NOT EXISTS`, `MINUS`'s right side and `GRAPH` naming the default graph read
/// the entailments as the query's other patterns do (design §2): a pattern there is a set,
/// its variables bound outside answer variables. Named graphs hold their asserted
/// statements only.
#[test]
fn negation_and_the_default_graph_alias_see_the_rewriting() {
    let e = engine(STAFF);
    let ask = |query: &str| {
        let plan = plan_query(&e.snapshot(), &parse(query), &on()).unwrap();
        let status = plan.ql.map(|ql| ql.completeness.as_str()).unwrap_or("none");
        (rows(&e, query, &on()), status)
    };
    let strings = |rows: &[&str]| rows.iter().map(|r| r.to_string()).collect::<Vec<_>>();
    let employed = strings(&["?x=<ann>", "?x=<bob>", "?x=<cat>"]);
    let (got, status) = ask("SELECT ?x WHERE { ?x a :Person FILTER EXISTS { ?x :worksFor [] } }");
    assert_eq!((got, status), (employed.clone(), "complete"));
    // Bob and Cat work for some organisation: no person but Dan is without an employer.
    for query in [
        "SELECT ?x WHERE { ?x a :Person FILTER NOT EXISTS { ?x :worksFor [] } }",
        "SELECT ?x WHERE { ?x a :Person FILTER (!EXISTS { ?x :worksFor ?y }) }",
        "SELECT ?x WHERE { ?x a :Person MINUS { ?x :worksFor ?y } }",
    ] {
        assert_eq!(ask(query), (strings(&["?x=<dan>"]), "complete"), "{query}");
    }
    assert_eq!(
        ask("SELECT ?x WHERE { GRAPH <urn:x-arq:DefaultGraph> { ?x :worksFor [] } }"),
        (employed.clone(), "complete")
    );
    let (got, _) =
        ask("SELECT ?x ?b WHERE { ?x a :Employee BIND(EXISTS { ?x :worksFor [] } AS ?b) }");
    assert!(got.iter().all(|row| row.contains("\"true\"")), "{got:?}");

    // What a negated pattern may miss can make an answer wrong: unsound, with the reason.
    let mixed = engine(&format!("{STAFF} :worksFor a owl:TransitiveProperty ."));
    for query in [
        "SELECT ?x WHERE { ?x a :Person FILTER NOT EXISTS { ?x :worksFor [] } }",
        "SELECT ?x WHERE { ?x a :Person MINUS { ?x :worksFor ?y } }",
        "SELECT ?x ?b WHERE { ?x a :Person BIND(EXISTS { ?x :worksFor [] } AS ?b) }",
    ] {
        let plan = plan_query(&mixed.snapshot(), &parse(query), &on()).unwrap();
        let ql = plan.ql.expect("the rewriting applies");
        assert_eq!(ql.completeness.as_str(), "unsound", "{query}");
        assert!(
            ql.completeness
                .reasons
                .iter()
                .any(|r| r.text.contains("may be wrong as well as missing")),
            "{query}: {:?}",
            ql.completeness.reasons
        );
    }
    // Under no negation, sound-only as anywhere else.
    let plan = plan_query(
        &mixed.snapshot(),
        &parse("SELECT ?x WHERE { ?x a :Person FILTER EXISTS { ?x :worksFor [] } }"),
        &on(),
    )
    .unwrap();
    assert_eq!(plan.ql.unwrap().completeness.as_str(), "sound-only");

    // A variable an outer solution may leave unbound is free inside the EXISTS: said.
    let plan = plan_query(
        &e.snapshot(),
        &parse(
            "SELECT ?p WHERE { ?p a :Person OPTIONAL { ?p :knows ?x } FILTER EXISTS { ?x :worksFor [] } }",
        ),
        &on(),
    )
    .unwrap();
    let ql = plan.ql.unwrap();
    assert_eq!(ql.completeness.as_str(), "sound-only");
    assert!(
        ql.completeness
            .reasons
            .iter()
            .any(|r| r.text.contains("may be unbound")),
        "{:?}",
        ql.completeness.reasons
    );

    // A named graph holds what was asserted in it, with nothing to say about it.
    let quads = engine_trig(&format!(
        "{PREFIXES} :Employee rdfs:subClassOf [ a owl:Restriction ;
            owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
         :g {{ :eve a :Employee . :fay :worksFor :acme }}"
    ));
    let query = "SELECT ?x WHERE { GRAPH ?g { ?x :worksFor [] } }";
    assert_eq!(rows(&quads, query, &on()), ["?x=<fay>"]);
    let plan = plan_query(&quads.snapshot(), &parse(query), &on()).unwrap();
    assert_eq!(plan.ql.map(|ql| ql.completeness.as_str()), Some("complete"));
}

fn engine_trig(trig: &str) -> Engine {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::TriG).for_reader(trig.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    engine
}

/// The guard of performance.md's "witnesses the data has" (design §3): a witness whose
/// tree the data has at every individual it folds to adds no answer, so the query runs as
/// written; one individual without it, and the rewriting is back.
#[test]
fn witnesses_the_data_has_are_not_folded() {
    let realised = ":Employee rdfs:subClassOf [ a owl:Restriction ;
            owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
        :ann a :Employee ; :worksFor :acme . :acme a :Organisation .";
    let query = "SELECT ?x WHERE { ?x :worksFor ?y }";
    let e = engine(realised);
    let plan = plan_query(&e.snapshot(), &parse(query), &on()).unwrap();
    let ql = plan.ql.unwrap();
    assert_eq!((ql.patterns, ql.realised, ql.checks), (0, 1, 1));
    assert!(
        !plan.rewrites.contains(&"ql-tree-witness"),
        "{:?}",
        plan.rewrites
    );
    assert_eq!(rows(&e, query, &on()), ["?x=<ann>"]);
    // Asked once per snapshot revision: the next query's answer is the cache's.
    let options = on();
    let snapshot = e.snapshot();
    plan_query(&snapshot, &parse(query), &options).unwrap();
    let again = plan_query(&snapshot, &parse(query), &options)
        .unwrap()
        .ql
        .unwrap();
    assert_eq!((again.realised, again.checks), (1, 0));

    let e = engine(&format!("{realised} :bob a :Employee ."));
    let plan = plan_query(&e.snapshot(), &parse(query), &on()).unwrap();
    let ql = plan.ql.unwrap();
    assert_eq!((ql.patterns, ql.realised), (1, 0));
    assert_eq!(rows(&e, query, &on()), ["?x=<ann>", "?x=<bob>"]);
    // A group no aggregate of which depends on how often a row comes reads a set.
    assert_eq!(
        rows(
            &e,
            "SELECT (COUNT(DISTINCT ?x) AS ?n) (SAMPLE(?x) AS ?s) WHERE { ?x :worksFor [] } HAVING (COUNT(DISTINCT ?x) > 0)",
            &on()
        )
        .len(),
        1
    );
    assert_eq!(
        rows(
            &e,
            "SELECT (COUNT(DISTINCT ?x) AS ?n) WHERE { ?x :worksFor [] }",
            &on()
        ),
        ["?n=\"2\"^^<http://www.w3.org/2001/XMLSchema#integer>"]
    );
}

fn with_limits(limits: Limits) -> QueryOptions {
    QueryOptions {
        ql: Some(Arc::new(
            QlRewriting::new(Closure { lists: true }).with_limits(limits),
        )),
        ..QueryOptions::default()
    }
}

/// Every rewriting path ends in a status at its budget (merge checklist §4): the query's
/// work, the data check's questions and statements, and, under a negation, `unsound`.
#[test]
fn the_rewriting_paths_end_in_a_status_at_their_budgets() {
    let query = "SELECT ?x WHERE { ?x :worksFor ?y }";
    let e = engine(STAFF);
    // No work left for the query: its patterns run as written, said.
    let none = with_limits(Limits {
        query_work: 0,
        ..Limits::default()
    });
    let ql = plan_query(&e.snapshot(), &parse(query), &none)
        .unwrap()
        .ql
        .unwrap();
    assert_eq!(ql.limits, ["the query's work"]);
    assert_eq!(ql.completeness.as_str(), "sound-only");
    assert_eq!(rows(&e, query, &none), ["?x=<ann>"]);
    // Under a negation the same makes the answers unsound.
    let negated = "SELECT ?x WHERE { ?x a :Employee FILTER NOT EXISTS { ?x :worksFor [] } }";
    let ql = plan_query(&e.snapshot(), &parse(negated), &none)
        .unwrap()
        .ql
        .unwrap();
    assert_eq!(ql.completeness.as_str(), "unsound", "{:?}", ql.completeness);

    // The data check: no question left, or one reading more than it may: the witness is
    // folded unasked (Ann has her employer, so asking would leave it out).
    let realised = engine(
        ":Employee rdfs:subClassOf [ a owl:Restriction ;
            owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
         :ann a :Employee ; :worksFor :acme .",
    );
    for limits in [
        Limits {
            checks: 0,
            ..Limits::default()
        },
        Limits {
            check_rows: 1,
            ..Limits::default()
        },
    ] {
        let options = with_limits(limits);
        let ql = plan_query(&realised.snapshot(), &parse(query), &options)
            .unwrap()
            .ql
            .unwrap();
        assert_eq!((ql.patterns, ql.realised, ql.checks), (1, 0, 0));
        assert_eq!(rows(&realised, query, &options), ["?x=<ann>"]);
    }
}

/// Spec: OWL 2 Profiles §3 and ADR-0012, decision 1. Every individual is in `:A`
/// (`owl:Thing rdfs:subClassOf :A`), so `?v a :A` holds of any individual a statement binds
/// to `?v`, and of no literal. A query that types six bound variables by `:A` has one row:
/// the statements also bind each `?v` to the literal `"x"`, which each variable's condition
/// keeps out, so a condition lost gives a second row. Asked as a set (`SELECT DISTINCT`,
/// rewritten to its branches alone, without the bag form's own `FILTER NOT EXISTS`), its
/// branch puts its six conditions in one filter: a level or two, not a level per condition.
#[test]
fn a_branchs_conditions_are_one_filter_and_give_its_row() {
    let e = engine("owl:Thing rdfs:subClassOf :A . :s :p :o . :s :p \"x\" .");
    let n = 6;
    let statements: String = (1..=n).map(|i| format!("?s :p ?v{i} . ")).collect();
    let types: String = (1..=n).map(|i| format!("?v{i} a :A . ")).collect();
    let query = format!("SELECT DISTINCT * WHERE {{ {statements}{types}}}");
    let row: Vec<String> = std::iter::once("?s=<s>".to_owned())
        .chain((1..=n).map(|i| format!("?v{i}=<o>")))
        .collect();
    assert_eq!(rows(&e, &query, &on()), [row.join(" ")]);
    let parsed = parse(&query);
    let (prepared, _) = nrese_sparql::prepare_ql_query(&e.snapshot(), &parsed, &on()).unwrap();
    let text = prepared.to_string();
    assert!(
        matches!(prepared, std::borrow::Cow::Owned(_)),
        "not rewritten: {text}"
    );
    assert_eq!(text.matches("FILTER").count(), 1, "{text}");
}
