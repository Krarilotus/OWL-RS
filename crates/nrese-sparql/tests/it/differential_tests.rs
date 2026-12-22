//! Q1 evidence: queries and update sequences give the same results through NRESE's query
//! and update path over the engine as on the reference evaluator (`nrese-sparql-reference`)
//! over the same quads: term identity, graph handling, dataset clauses, update semantics.
//!
//! Blank-node labels are normalised, since fresh labels legitimately differ between stores.
//!
//! The shared dataset uses canonical lexical forms only; NRESE preserves lexical forms
//! (ADR-0002), which `non_canonical_literals_keep_their_identity` pins separately.

use nrese_engine::{Engine, EngineConfig};
use nrese_sparql::{QueryOptions, QueryResults, UpdateOptions, apply_update, evaluate_query};
use std::cell::RefCell;

use nrese_rdf::vocab::xsd;
use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad, Term};
use nrese_sparql_reference::Dataset;
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::{Query, SparqlParser};

const EX: &str = "http://example.com/";

fn ex(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("{EX}{local}"))
}

fn dataset() -> Vec<Quad> {
    let g1: GraphName = ex("g1").into();
    let g2: GraphName = ex("g2").into();
    let dg = GraphName::DefaultGraph;
    let int = |v: &str| Literal::new_typed_literal(v, xsd::INTEGER);
    let typed = |v: &str, datatype| Term::from(Literal::new_typed_literal(v, datatype));
    let q = |s: NamedNode, p: &str, o: Term, g: &GraphName| Quad::new(s, ex(p), o, g.clone());
    let mut quads = vec![
        q(ex("alice"), "knows", ex("bob").into(), &dg),
        q(ex("bob"), "knows", ex("carol").into(), &dg),
        q(ex("carol"), "knows", ex("dave").into(), &dg),
        q(ex("alice"), "age", int("30").into(), &dg),
        q(ex("bob"), "age", int("31").into(), &dg),
        q(ex("carol"), "age", int("25").into(), &dg),
        q(
            ex("dave"),
            "age",
            Literal::new_typed_literal("25.5", xsd::DECIMAL).into(),
            &dg,
        ),
        q(
            ex("alice"),
            "name",
            Literal::new_language_tagged_literal_unchecked("Alice", "en").into(),
            &dg,
        ),
        q(
            ex("alice"),
            "name",
            Literal::new_language_tagged_literal_unchecked("Alicia", "es").into(),
            &dg,
        ),
        q(
            ex("bob"),
            "name",
            Literal::new_simple_literal("Bob").into(),
            &dg,
        ),
        q(
            ex("alice"),
            "active",
            Literal::new_typed_literal("true", xsd::BOOLEAN).into(),
            &dg,
        ),
        q(
            ex("bob"),
            "active",
            Literal::new_typed_literal("false", xsd::BOOLEAN).into(),
            &dg,
        ),
        q(ex("alice"), "memberOf", ex("org1").into(), &g1),
        q(ex("bob"), "memberOf", ex("org1").into(), &g1),
        q(ex("carol"), "memberOf", ex("org2").into(), &g2),
        q(
            ex("org1"),
            "label",
            Literal::new_simple_literal("Org One").into(),
            &g2,
        ),
        q(ex("alice"), "knows", ex("bob").into(), &g2), // same triple in two graphs
        // Inline value kinds (E1): canonical dates, dateTimes and decimals.
        q(ex("alice"), "born", typed("1990-05-01", xsd::DATE), &dg),
        q(ex("bob"), "born", typed("1991-12-31Z", xsd::DATE), &dg),
        q(
            ex("carol"),
            "born",
            typed("1985-02-28+05:30", xsd::DATE),
            &dg,
        ),
        q(
            ex("alice"),
            "seen",
            typed("2026-09-25T14:03:07.5+02:00", xsd::DATE_TIME),
            &dg,
        ),
        q(
            ex("bob"),
            "seen",
            typed("2026-09-25T09:00:00Z", xsd::DATE_TIME),
            &dg,
        ),
        q(
            ex("carol"),
            "seen",
            typed("2026-09-24T23:59:59", xsd::DATE_TIME),
            &dg,
        ),
        q(ex("alice"), "score", typed("-0.125", xsd::DECIMAL), &dg),
        q(ex("bob"), "score", typed("7.25", xsd::DECIMAL), &dg), // Oxigraph rewrites "7.0" to "7"
    ];
    quads.push(Quad::new(
        ex("alice"),
        ex("address"),
        BlankNode::new_unchecked("addr1"),
        dg.clone(),
    ));
    quads.push(Quad::new(
        BlankNode::new_unchecked("addr1"),
        ex("city"),
        Literal::new_simple_literal("Berlin"),
        dg,
    ));
    quads
}

const QUERIES: &[&str] = &[
    "PREFIX ex: <http://example.com/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?s WHERE { ?s ex:born \"1990-05-01\"^^xsd:date }",
    "PREFIX ex: <http://example.com/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?s ?d WHERE { ?s ex:born ?d FILTER(?d < \"1991-01-01\"^^xsd:date) }",
    "PREFIX ex: <http://example.com/> SELECT ?s ?t WHERE { ?s ex:seen ?t } ORDER BY ?t",
    "PREFIX ex: <http://example.com/> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ?s WHERE { ?s ex:seen ?t FILTER(?t >= \"2026-09-25T00:00:00Z\"^^xsd:dateTime) }",
    "PREFIX ex: <http://example.com/> SELECT ?s (YEAR(?d) AS ?y) (MONTH(?d) AS ?m) WHERE { ?s ex:born ?d }",
    "PREFIX ex: <http://example.com/> SELECT ?s (?v * 2 AS ?double) WHERE { ?s ex:score ?v } ORDER BY ?v",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:score 7.25 }",
    "SELECT * WHERE { ?s ?p ?o }",
    "SELECT * WHERE { GRAPH ?g { ?s ?p ?o } }",
    "SELECT ?g WHERE { GRAPH ?g { } }",
    "SELECT DISTINCT ?g WHERE { GRAPH ?g { ?s ?p ?o } }",
    "PREFIX ex: <http://example.com/> SELECT ?a ?c WHERE { ?a ex:knows ?b . ?b ex:knows ?c }",
    "PREFIX ex: <http://example.com/> SELECT ?x WHERE { ex:alice ex:knows+ ?x }",
    "PREFIX ex: <http://example.com/> SELECT ?x WHERE { ?x ex:knows* ex:dave }",
    "PREFIX ex: <http://example.com/> SELECT ?s ?age WHERE { ?s ex:age ?age FILTER(?age = 30) }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:age 30 }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:age ?a FILTER(?a > 25) }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { BIND(25 AS ?v) ?s ex:age ?v }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { VALUES ?v { 25 30 25.5 } ?s ex:age ?v }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:active true }",
    "PREFIX ex: <http://example.com/> SELECT ?s ?n WHERE { ?s ex:knows ?o OPTIONAL { ?s ex:name ?n FILTER(lang(?n) = 'en') } }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:age ?a MINUS { ?s ex:memberOf ?o } }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:age ?a FILTER NOT EXISTS { GRAPH ?g { ?s ex:memberOf ?o } } }",
    "PREFIX ex: <http://example.com/> SELECT ?o (COUNT(?s) AS ?n) WHERE { GRAPH ?g { ?s ex:memberOf ?o } } GROUP BY ?o",
    "PREFIX ex: <http://example.com/> SELECT (SUM(?a) AS ?total) (AVG(?a) AS ?avg) WHERE { ?s ex:age ?a }",
    "PREFIX ex: <http://example.com/> SELECT ?s ?a WHERE { ?s ex:age ?a } ORDER BY DESC(?a) ?s LIMIT 3",
    "PREFIX ex: <http://example.com/> SELECT * FROM ex:g1 WHERE { ?s ?p ?o }",
    "PREFIX ex: <http://example.com/> SELECT * FROM NAMED ex:g2 WHERE { GRAPH ?g { ?s ?p ?o } }",
    "PREFIX ex: <http://example.com/> SELECT * WHERE { GRAPH ex:missing { ?s ?p ?o } }",
    "PREFIX ex: <http://example.com/> SELECT ?city WHERE { ex:alice ex:address [ ex:city ?city ] }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:name ?n FILTER(STR(?n) = 'Bob') }",
    "PREFIX ex: <http://example.com/> SELECT ?s WHERE { ?s ex:unknownPredicate ?o }",
    "PREFIX ex: <http://example.com/> SELECT ?x WHERE { { SELECT ?x WHERE { ?x ex:knows ?y } ORDER BY ?x ?y LIMIT 2 } ?x ex:age ?a }",
    "PREFIX ex: <http://example.com/> ASK { ex:alice ex:knows ex:bob }",
    "PREFIX ex: <http://example.com/> ASK { GRAPH ex:g1 { ex:carol ?p ?o } }",
    "PREFIX ex: <http://example.com/> CONSTRUCT { ?b ex:knownBy ?a } WHERE { ?a ex:knows ?b }",
    "PREFIX ex: <http://example.com/> DESCRIBE ex:alice",
];

/// Update scripts, applied in sequence; contents are compared after each.
const UPDATES: &[&str] = &[
    "PREFIX ex: <http://example.com/> INSERT DATA { ex:erin ex:knows ex:alice . GRAPH ex:g3 { ex:erin ex:age 41 } }",
    "PREFIX ex: <http://example.com/> DELETE DATA { ex:alice ex:knows ex:bob }",
    "PREFIX ex: <http://example.com/> DELETE { ?s ex:age ?a } INSERT { ?s ex:age ?b } WHERE { ?s ex:age ?a FILTER(isNumeric(?a)) BIND(?a + 1 AS ?b) }",
    "PREFIX ex: <http://example.com/> INSERT { GRAPH ex:g4 { ?s ex:copied true } } WHERE { GRAPH ex:g1 { ?s ?p ?o } }",
    "PREFIX ex: <http://example.com/> INSERT DATA { ex:x ex:p ex:y } ; DELETE WHERE { ex:x ex:p ?o } ; INSERT DATA { ex:z ex:p ex:y }",
    "PREFIX ex: <http://example.com/> INSERT { ?s ex:tag _:t . _:t ex:value ?s } WHERE { ?s ex:knows ex:carol }",
    "PREFIX ex: <http://example.com/> DELETE { GRAPH ?g { ?s ?p ?o } } USING NAMED ex:g2 WHERE { GRAPH ?g { ?s ?p ?o } }",
    "PREFIX ex: <http://example.com/> WITH ex:g1 DELETE { ?s ex:memberOf ?o } WHERE { ?s ex:memberOf ?o }",
    "PREFIX ex: <http://example.com/> CLEAR GRAPH ex:g3",
    "CLEAR SILENT GRAPH <http://example.com/nothing>",
    "PREFIX ex: <http://example.com/> DROP GRAPH ex:g4",
    "CLEAR NAMED",
    "INSERT DATA { GRAPH <http://example.com/g5> { <http://example.com/a> <http://example.com/b> _:x } }",
    "DROP ALL",
];

fn term_key(term: &Term) -> String {
    match term {
        Term::BlankNode(_) => "_:b".to_owned(),
        other => other.to_string(),
    }
}

#[derive(Debug, PartialEq)]
enum Normalized {
    Solutions(Vec<String>),
    Boolean(bool),
    Graph(Vec<String>),
}

fn normalize(results: QueryResults<'_>, ordered: bool) -> Normalized {
    match results {
        QueryResults::Solutions(solutions) => {
            let mut rows: Vec<String> = solutions
                .map(|solution| {
                    let solution = solution.expect("solution");
                    let mut row: Vec<String> = solution
                        .iter()
                        .map(|(variable, term)| format!("{variable}={}", term_key(term)))
                        .collect();
                    row.sort();
                    row.join(" ")
                })
                .collect();
            if !ordered {
                rows.sort();
            }
            Normalized::Solutions(rows)
        }
        QueryResults::Boolean(value) => Normalized::Boolean(value),
        QueryResults::Graph(triples) => {
            let mut rows: Vec<String> = triples
                .map(|triple| {
                    let triple = triple.expect("triple");
                    format!(
                        "{} {} {}",
                        term_key(&triple.subject.into()),
                        triple.predicate,
                        term_key(&triple.object)
                    )
                })
                .collect();
            rows.sort();
            Normalized::Graph(rows)
        }
    }
}

fn load_both() -> (Engine, RefCell<Dataset>) {
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let store = RefCell::new(Dataset::default());
    let mut tx = engine.transaction();
    for quad in dataset() {
        tx.insert(quad.as_ref());
        store.borrow_mut().insert(quad);
    }
    tx.commit().unwrap();
    (engine, store)
}

fn ours(engine: &Engine, query: &str) -> Normalized {
    let parsed = SparqlParser::new().parse_query(query).unwrap();
    let snapshot = engine.snapshot();
    let results = evaluate_query(&snapshot, &parsed, &QueryOptions::default()).unwrap();
    normalize(results, query.contains("ORDER BY"))
}

fn oracle(store: &RefCell<Dataset>, query: &str) -> Normalized {
    let parsed = SparqlParser::new().parse_query(query).unwrap();
    let results = store
        .borrow()
        .query(&parsed, &QueryOptions::default())
        .unwrap();
    normalize(results, query.contains("ORDER BY"))
}

const ALL_QUADS: &str = "SELECT * WHERE { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }";

#[test]
fn queries_match_the_oracle() {
    let (engine, store) = load_both();
    for query in QUERIES {
        assert_eq!(
            ours(&engine, query),
            oracle(&store, query),
            "query: {query}"
        );
    }
}

#[test]
fn update_sequences_match_the_oracle() {
    let (engine, store) = load_both();
    for update in UPDATES {
        let parsed = SparqlParser::new().parse_update(update).unwrap();
        let mut tx = engine.transaction();
        apply_update(&mut tx, &parsed, &UpdateOptions::default()).unwrap();
        tx.commit().unwrap();
        store
            .borrow_mut()
            .update(&parsed, &QueryOptions::default())
            .unwrap();
        assert_eq!(
            ours(&engine, ALL_QUADS),
            oracle(&store, ALL_QUADS),
            "after: {update}"
        );
        let mismatches: Vec<_> = QUERIES
            .iter()
            .filter(|query| **query != EMPTY_GRAPH_PATTERN)
            .filter(|query| ours(&engine, query) != oracle(&store, query))
            .collect();
        assert!(mismatches.is_empty(), "after {update}: {mismatches:#?}");
    }
}

/// Lists graphs by existence. Oxigraph keeps a graph registered after its last quad is
/// deleted; NRESE, like QLever and RDF4J/GraphDB, treats a graph as existing iff it holds a
/// quad (ADR-0002). Compared before updates only, and pinned by the test below.
const EMPTY_GRAPH_PATTERN: &str = "SELECT ?g WHERE { GRAPH ?g { } }";

#[test]
fn graphs_exist_while_they_hold_quads() {
    let (engine, _) = load_both();
    let graphs = |engine: &Engine| match ours(engine, EMPTY_GRAPH_PATTERN) {
        Normalized::Solutions(rows) => rows,
        other => panic!("{other:?}"),
    };
    assert_eq!(graphs(&engine).len(), 2);
    for update in [
        "DELETE WHERE { GRAPH <http://example.com/g2> { ?s ?p ?o } }",
        "CREATE GRAPH <http://example.com/g9>",
    ] {
        let parsed = SparqlParser::new().parse_update(update).unwrap();
        let mut tx = engine.transaction();
        apply_update(&mut tx, &parsed, &UpdateOptions::default()).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(graphs(&engine), vec!["?g=<http://example.com/g1>"]);
}

#[test]
fn a_failed_update_leaves_nothing_to_commit() {
    let (engine, _) = load_both();
    let before = ours(&engine, ALL_QUADS);
    let update = SparqlParser::new()
        .parse_update("INSERT DATA { <http://example.com/new> <http://example.com/p> 1 } ; CREATE GRAPH <http://example.com/g1>")
        .unwrap();
    let mut tx = engine.transaction();
    let error = apply_update(&mut tx, &update, &UpdateOptions::default()).unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");
    drop(tx); // the caller aborts on error
    assert_eq!(ours(&engine, ALL_QUADS), before);
}

/// The store doesn't record empty graphs, so clearing or dropping a graph that holds
/// nothing succeeds and changes nothing, without `SILENT` too. RDF4J clients (and so
/// ResearchSpace) clear a graph before they write it, whether it exists or not.
#[test]
fn clearing_a_graph_that_holds_nothing_succeeds() {
    let (engine, _) = load_both();
    let before = ours(&engine, ALL_QUADS);
    for text in [
        "CLEAR GRAPH <http://example.com/missing>",
        "DROP GRAPH <http://example.com/missing>",
        "DROP GRAPH <http://example.com/missing> ; INSERT DATA { GRAPH <http://example.com/missing> { <http://example.com/a> <http://example.com/p> 1 } } ; DROP GRAPH <http://example.com/missing>",
    ] {
        let update = SparqlParser::new().parse_update(text).unwrap();
        let mut tx = engine.transaction();
        apply_update(&mut tx, &update, &UpdateOptions::default())
            .unwrap_or_else(|e| panic!("{text}: {e}"));
        tx.commit().unwrap();
        assert_eq!(ours(&engine, ALL_QUADS), before, "{text}");
    }
}

#[test]
fn cancelled_updates_stop_before_the_next_operation() {
    let (engine, _) = load_both();
    let token = nrese_sparql::CancellationToken::new();
    token.cancel();
    let options = UpdateOptions {
        resources: nrese_sparql::Resources {
            cancellation: Some(token),
            ..Default::default()
        },
        ..UpdateOptions::default()
    };
    let update = SparqlParser::new()
        .parse_update("INSERT DATA { <http://example.com/new> <http://example.com/p> 1 }")
        .unwrap();
    let mut tx = engine.transaction();
    assert!(matches!(
        apply_update(&mut tx, &update, &options),
        Err(nrese_sparql::UpdateError::Cancelled)
    ));
}

#[test]
fn protocol_dataset_overrides_from_clauses() {
    let (engine, _) = load_both();
    let query = SparqlParser::new()
        .parse_query("SELECT * FROM <http://example.com/g1> WHERE { ?s ?p ?o }")
        .unwrap();
    let mut dataset = nrese_sparql::QueryDatasetSpecification::new();
    dataset.set_default_graph(vec![ex("g2").into()]);
    let options = QueryOptions {
        dataset: Some(dataset),
        ..QueryOptions::default()
    };
    let snapshot = engine.snapshot();
    let Normalized::Solutions(rows) =
        normalize(evaluate_query(&snapshot, &query, &options).unwrap(), false)
    else {
        panic!("solutions")
    };
    assert_eq!(rows.len(), 3, "g2 has three quads: {rows:?}");
}

#[test]
fn non_canonical_dates_and_decimals_keep_their_identity() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (subject, lexical, datatype) in [
        ("a", "2026-09-25Z", xsd::DATE),      // canonical: inline
        ("b", "2026-09-25+00:00", xsd::DATE), // same value, dictionary term
        ("c", "1.5", xsd::DECIMAL),           // canonical: inline
        ("d", "1.50", xsd::DECIMAL),          // same value, dictionary term
    ] {
        let literal = Literal::new_typed_literal(lexical, datatype);
        tx.insert(Quad::new(ex(subject), ex("v"), literal, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let solutions = |query: &str| match ours(&engine, query) {
        Normalized::Solutions(rows) => rows,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        solutions("SELECT ?o WHERE { ?s ?p ?o }"),
        vec![
            "?o=\"1.5\"^^<http://www.w3.org/2001/XMLSchema#decimal>",
            "?o=\"1.50\"^^<http://www.w3.org/2001/XMLSchema#decimal>",
            "?o=\"2026-09-25+00:00\"^^<http://www.w3.org/2001/XMLSchema#date>",
            "?o=\"2026-09-25Z\"^^<http://www.w3.org/2001/XMLSchema#date>",
        ]
    );
    let date = "\"2026-09-25Z\"^^<http://www.w3.org/2001/XMLSchema#date>";
    assert_eq!(
        solutions(&format!(
            "SELECT ?s WHERE {{ ?s <http://example.com/v> {date} }}"
        )),
        vec!["?s=<http://example.com/a>"]
    );
    assert_eq!(
        solutions(&format!(
            "SELECT ?s WHERE {{ ?s <http://example.com/v> ?o FILTER(?o = {date}) }}"
        ))
        .len(),
        2
    );
    assert_eq!(
        solutions("SELECT ?s WHERE { ?s <http://example.com/v> ?o FILTER(?o = 1.5) }").len(),
        2
    );
}

#[test]
fn non_canonical_literals_keep_their_identity() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (subject, lexical) in [("a", "30"), ("b", "030"), ("c", "+30")] {
        let literal = Literal::new_typed_literal(lexical, xsd::INTEGER);
        tx.insert(Quad::new(ex(subject), ex("age"), literal, GraphName::DefaultGraph).as_ref());
    }
    tx.commit().unwrap();
    let solutions = |query: &str| match ours(&engine, query) {
        Normalized::Solutions(rows) => rows,
        other => panic!("{other:?}"),
    };
    // Stored lexical forms come back unchanged.
    assert_eq!(
        solutions("SELECT ?o WHERE { ?s ?p ?o }"),
        vec![
            "?o=\"+30\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            "?o=\"030\"^^<http://www.w3.org/2001/XMLSchema#integer>",
            "?o=\"30\"^^<http://www.w3.org/2001/XMLSchema#integer>",
        ]
    );
    // Graph pattern matching is by RDF term (sameTerm) ...
    assert_eq!(
        solutions("SELECT ?s WHERE { ?s <http://example.com/age> 30 }"),
        vec!["?s=<http://example.com/a>"]
    );
    // ... while `=` compares values, so all three match.
    assert_eq!(
        solutions("SELECT ?s WHERE { ?s <http://example.com/age> ?a FILTER(?a = 30) }").len(),
        3
    );
    // A computed value joins with the stored canonical term only.
    assert_eq!(
        solutions("SELECT ?s WHERE { BIND(30 AS ?v) ?s <http://example.com/age> ?v }"),
        vec!["?s=<http://example.com/a>"]
    );
}

/// The engine and the reference evaluator over the same `quads`, answering `query` as
/// [`nrese_sparql::compat::parse_query`] reads it (the store's way in).
fn both_over(quads: &[Quad], query: &str) -> (Normalized, Normalized) {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut store = Dataset::default();
    let mut tx = engine.transaction();
    for quad in quads {
        tx.insert(quad.as_ref());
        store.insert(quad.clone());
    }
    tx.commit().unwrap();
    let parsed = nrese_sparql::compat::parse_query(query, None).unwrap();
    let ordered = query.contains("ORDER BY");
    let snapshot = engine.snapshot();
    let ours = evaluate_query(&snapshot, &parsed, &QueryOptions::default()).unwrap();
    let theirs = store.query(&parsed, &QueryOptions::default()).unwrap();
    (normalize(ours, ordered), normalize(theirs, ordered))
}

/// Groups `:a`, `:b` and `:c` with members (`:member`) of ages (`:age`).
fn members_and_ages() -> Vec<Quad> {
    let int = |v: u32| Term::from(Literal::new_typed_literal(v.to_string(), xsd::INTEGER));
    let mut quads = Vec::new();
    for (group, members) in [("a", &[1, 2, 3][..]), ("b", &[4]), ("c", &[5, 6])] {
        for m in members {
            let member = ex(&format!("m{m}"));
            quads.push(Quad::new(
                ex(group),
                ex("member"),
                member.clone(),
                GraphName::DefaultGraph,
            ));
        }
    }
    for (m, age) in [(1, 10), (2, 20), (3, 30), (4, 90), (5, 1), (6, 2)] {
        quads.push(Quad::new(
            ex(&format!("m{m}")),
            ex("age"),
            int(age),
            GraphName::DefaultGraph,
        ));
    }
    quads
}

/// `HAVING` may name a `SELECT` alias, as Jena and QLever allow: the alias means its
/// expression (`compat`). Read by the standard, the alias is unbound there and no group
/// passes.
#[test]
fn having_may_name_a_select_alias() {
    let quads = members_and_ages();
    let groups = |having: &str| {
        let query = format!(
            "PREFIX : <{EX}> SELECT ?g (COUNT(?m) AS ?members) (SUM(?age) / COUNT(?m) AS ?mean)
             WHERE {{ ?g :member ?m . ?m :age ?age }} GROUP BY ?g HAVING ({having}) ORDER BY ?g"
        );
        let (ours, theirs) = both_over(&quads, &query);
        assert_eq!(ours, theirs, "{query}");
        let Normalized::Solutions(rows) = ours else {
            panic!("solutions")
        };
        rows.iter()
            .map(|row| {
                row.split(&format!("?g=<{EX}"))
                    .nth(1)
                    .unwrap_or("")
                    .split('>')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(groups("?members >= 2"), ["a", "c"]);
    assert_eq!(groups("?members >= 2 && ?mean > 5"), ["a"]);
    assert_eq!(groups("?mean > 5 || ?g = :c"), ["a", "b", "c"]);
    // The same, written as the standard has it.
    assert_eq!(groups("COUNT(?m) >= 2 && SUM(?age) / COUNT(?m) > 5"), ["a"]);
    // `BOUND` of an alias asks about the alias, which is unbound there.
    assert_eq!(groups("?members >= 2 && !BOUND(?members)"), ["a", "c"]);
}

/// Wherever a `SELECT` with `HAVING` stands (a subquery, `EXISTS`, under `ORDER BY`,
/// before a `VALUES`, inside a `CONSTRUCT`), an alias in its `HAVING` means its expression.
#[test]
fn having_names_an_alias_wherever_a_select_can_stand() {
    let quads = members_and_ages();
    let inner = |having: &str| {
        format!(
            "SELECT ?g (COUNT(?m) AS ?n) WHERE {{ ?g :member ?m }} GROUP BY ?g \
             HAVING ({having} > 1)"
        )
    };
    let around: [&dyn Fn(&str) -> String; 5] = [
        &|q| format!("SELECT ?g WHERE {{ {{ {q} }} ?g :member ?o }}"),
        &|q| format!("ASK {{ ?g :member ?o FILTER NOT EXISTS {{ {q} }} }}"),
        &|q| format!("{q} ORDER BY DESC(?n) LIMIT 3"),
        &|q| format!("{q} VALUES ?g {{ :a :c }}"),
        &|q| format!("CONSTRUCT {{ ?g :p ?n }} WHERE {{ ?g :member ?o OPTIONAL {{ {q} }} }}"),
    ];
    for wrap in around {
        let query = |having| format!("PREFIX : <{EX}> {}", wrap(&inner(having)));
        let (with_alias, written_out) = (query("?n"), query("COUNT(?m)"));
        let (ours, theirs) = both_over(&quads, &with_alias);
        assert_eq!(ours, theirs, "{with_alias}");
        assert_eq!(ours, both_over(&quads, &written_out).0, "{with_alias}");
    }
}

/// A BGP of more than 64 patterns plans and runs (the planner's greedy path had a 64-bit
/// membership mask: the review of 3 October 2026, P2): a chain of 70 links over a path
/// of 71 nodes has one solution.
#[test]
fn a_bgp_of_70_patterns_runs() {
    let quads: Vec<Quad> = (0..70)
        .map(|i| {
            let (from, to) = (ex(&format!("n{i}")), ex(&format!("n{}", i + 1)));
            Quad::new(from, ex("next"), to, GraphName::DefaultGraph)
        })
        .collect();
    let chain: String = (0..70)
        .map(|i| format!("?v{i} <{EX}next> ?v{} . ", i + 1))
        .collect();
    let (ours, theirs) = both_over(
        &quads,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ {chain} }}"),
    );
    assert_eq!(ours, theirs);
    assert_eq!(
        ours,
        Normalized::Solutions(vec![
            "?n=\"1\"^^<http://www.w3.org/2001/XMLSchema#integer>".to_owned()
        ])
    );
}

/// Spec: SPARQL 1.1 §15.4 (OFFSET 1 skips one solution), §15.5 (LIMIT is an upper bound on the
/// solutions left) and §18.5 (Slice): of three solutions two are left, and no limit above two
/// drops one of them, however large it is. 2^63 - 1 and 2^64 - 1, each over the shapes a limit
/// is pushed into. A query's text always has a projection over its ORDER BY; the algebra needn't.
#[test]
fn a_limit_of_any_size_keeps_every_solution_after_the_offset() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    for (name, rank) in [("a", 1), ("b", 2), ("c", 3)] {
        let (rank, graph) = (Literal::from(rank), GraphName::DefaultGraph);
        tx.insert(Quad::new(ex(name), ex("rank"), rank, graph).as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for (shape, projected) in [
        ("{ ?s :rank ?n }", true),
        ("{ ?s :rank ?n } ORDER BY ?n", false),
        ("{ ?s :rank ?n } ORDER BY ?n", true),
        ("{ ?s :rank ?n OPTIONAL { ?s :note ?m } }", true),
    ] {
        for limit in [i64::MAX as u64, u64::MAX] {
            let text = format!("PREFIX : <{EX}> SELECT ?s {shape} LIMIT {limit} OFFSET 1");
            let mut query = SparqlParser::new().parse_query(&text).unwrap();
            if !projected
                && let Query::Select { pattern, .. } = &mut query
                && let GraphPattern::Slice { inner, .. } = pattern
                && let GraphPattern::Project { inner: ordered, .. } = &**inner
            {
                *inner = ordered.clone();
            }
            let Ok(QueryResults::Solutions(solutions)) =
                evaluate_query(&snapshot, &query, &QueryOptions::default())
            else {
                panic!("solutions: {text}");
            };
            let rows = solutions.map(Result::unwrap).count();
            assert_eq!(rows, 2, "projected: {projected}, {text}");
        }
    }
}
