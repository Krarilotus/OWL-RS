//! The printer on small stores: what it writes, and what the printed query answers on
//! the data as asserted, without any reasoning (the differential test against NRESE with
//! reasoning is the store's).

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql_syntax::SparqlParser;

use super::{PrintForm, Printed, print};
use crate::query::{QueryOptions, evaluate_query};
use crate::results::QueryResults;

const PREFIXES: &str = "@prefix : <http://e/> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
";

/// A store holding `turtle` as asserted: nothing materialised.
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

fn printed(e: &Engine, query: &str, form: PrintForm) -> Printed {
    print(&e.snapshot(), &parsed(query), form).unwrap()
}

fn parsed(query: &str) -> nrese_sparql_syntax::Query {
    SparqlParser::new()
        .parse_query(&format!("PREFIX : <http://e/> {query}"))
        .unwrap()
}

/// `query` (a `SELECT` with expressions over a group) without its `SELECT` expressions:
/// the group keeps its aggregates, which nothing reads any more. Text can't say that (each
/// aggregate it names stands in an expression); the algebra can.
fn unused_aggregates(query: &str) -> nrese_sparql_syntax::Query {
    use nrese_sparql_syntax::algebra::GraphPattern;
    let nrese_sparql_syntax::Query::Select {
        dataset,
        pattern: GraphPattern::Project { inner, variables },
        base_iri,
    } = parsed(query)
    else {
        panic!("a SELECT: {query}")
    };
    let GraphPattern::Extend {
        inner: group,
        bindings,
    } = *inner
    else {
        panic!("SELECT expressions: {query}")
    };
    let variables = variables
        .into_iter()
        .filter(|v| bindings.iter().all(|(bound, _)| bound != v))
        .collect();
    nrese_sparql_syntax::Query::Select {
        dataset,
        pattern: GraphPattern::Project {
            inner: group,
            variables,
        },
        base_iri,
    }
}

/// The answers of `query` on the store as asserted, as sorted local names.
fn answers(e: &Engine, query: &str) -> Vec<String> {
    let query = SparqlParser::new()
        .parse_query(query)
        .unwrap_or_else(|error| panic!("{error}: {query}"));
    let snapshot = e.snapshot();
    let QueryResults::Solutions(solutions) =
        evaluate_query(&snapshot, &query, &QueryOptions::default()).unwrap()
    else {
        panic!("a SELECT");
    };
    let mut out: Vec<String> = solutions
        .map(|s| {
            s.unwrap()
                .iter()
                .map(|(_, t)| t.to_string().replace("http://e/", ""))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    out.sort();
    out
}

/// The printed query, in both forms, answers `expected` on the asserted data.
fn answers_as(turtle: &str, query: &str, expected: &[&str]) -> String {
    let e = engine(turtle);
    let mut text = String::new();
    for form in [PrintForm::Paths, PrintForm::Values] {
        let Printed::Query { text: q, .. } = printed(&e, query, form) else {
            panic!("{query}: {:?}", printed(&e, query, form));
        };
        assert_eq!(answers(&e, &q), expected, "{}:\n{q}", form.name());
        if form == PrintForm::Paths {
            text = q;
        }
    }
    text
}

/// Sub-properties, an inverse, a transitive property and a chain, with their data.
const PROPERTIES: &str = ":headOf rdfs:subPropertyOf :worksFor .
    :worksFor rdfs:subPropertyOf :memberOf .
    :member owl:inverseOf :memberOf .
    :subOrganizationOf a owl:TransitiveProperty .
    :memberOf a owl:ObjectProperty .
    :inUniversity owl:propertyChainAxiom ( :memberOf :subOrganizationOf ) .
    :ann :headOf :dept . :dept2 :member :bob .
    :dept :subOrganizationOf :school . :school :subOrganizationOf :uni .";

/// LUBM's shape: a class defined by an intersection with a qualified existential.
const STUDENTS: &str = ":Student owl:equivalentClass [ owl:intersectionOf ( :Person
        [ a owl:Restriction ; owl:onProperty :takesCourse ; owl:someValuesFrom :Course ] ) ] .
    :GraduateStudent rdfs:subClassOf :Student .
    :takesCourse rdfs:domain :Person .
    :UndergraduateCourse rdfs:subClassOf :Course .
    :sam :takesCourse :c1 . :c1 a :UndergraduateCourse .
    :gil a :GraduateStudent .
    :pat a :Person .";

/// An existential on the right of an axiom, with its data.
const EMPLOYEES: &str = ":Employee rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
    :Manager rdfs:subClassOf :Employee .
    :ann :worksFor :acme . :cat a :Manager .";

/// An existential and two subclasses of one class, with their data.
const VISITORS: &str = ":Employee rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
    :Manager rdfs:subClassOf :Employee , :Person .
    :Visitor rdfs:subClassOf :Person .
    :cat a :Manager . :dan a :Visitor .";

/// The round-trip tests' stores and queries.
const ROUND_TRIPS: [(&str, &str); 11] = [
    (PROPERTIES, "SELECT ?x ?y WHERE { ?x :memberOf ?y }"),
    (
        PROPERTIES,
        "SELECT ?y WHERE { :dept :subOrganizationOf ?y }",
    ),
    (PROPERTIES, "SELECT ?x ?u WHERE { ?x :inUniversity ?u }"),
    (STUDENTS, "SELECT ?x WHERE { ?x a :Student }"),
    (STUDENTS, "SELECT ?x WHERE { ?x a :Person }"),
    (EMPLOYEES, "SELECT ?x WHERE { ?x :worksFor [] }"),
    (EMPLOYEES, "SELECT ?x WHERE { ?x :worksFor ?y }"),
    (
        VISITORS,
        "SELECT ?x WHERE { ?x a :Person FILTER NOT EXISTS { ?x :worksFor [] } }",
    ),
    (
        VISITORS,
        "SELECT ?x WHERE { ?x a :Person MINUS { ?x :worksFor ?y } }",
    ),
    (
        VISITORS,
        "SELECT ?x WHERE { GRAPH <urn:x-arq:DefaultGraph> { ?x :worksFor [] } }",
    ),
    (EMPLOYEES, "ASK { :cat :worksFor [] }"),
];

#[test]
fn properties_print_as_paths_of_sub_properties_inverses_transitivity_and_chains() {
    let text = answers_as(
        PROPERTIES,
        "SELECT ?x ?y WHERE { ?x :memberOf ?y }",
        &["<ann> <dept>", "<bob> <dept2>"],
    );
    assert!(text.contains("^(<http://e/member>)"), "{text}");
    answers_as(
        PROPERTIES,
        "SELECT ?y WHERE { :dept :subOrganizationOf ?y }",
        &["<school>", "<uni>"],
    );
    answers_as(
        PROPERTIES,
        "SELECT ?x ?u WHERE { ?x :inUniversity ?u }",
        &["<ann> <school>", "<ann> <uni>"],
    );
}

#[test]
fn classes_print_with_their_hierarchy_and_rl_rules_unfolded() {
    let turtle = STUDENTS;
    let text = answers_as(
        turtle,
        "SELECT ?x WHERE { ?x a :Student }",
        &["<gil>", "<sam>"],
    );
    assert!(
        text.contains(
            "rdf-syntax-ns#type> / ((<http://www.w3.org/2000/01/rdf-schema#subClassOf> | "
        ),
        "{text}"
    );
    // The path reaches an intersection's members: nothing below Person is enumerated.
    let text = answers_as(
        turtle,
        "SELECT ?x WHERE { ?x a :Person }",
        &["<gil>", "<pat>", "<sam>"],
    );
    assert!(
        text.contains("intersectionOf> / (<http://www.w3.org/1999/02/22-rdf-syntax-ns#rest>)* / "),
        "{text}"
    );
    assert!(!text.contains("type> <http://e/"), "{text}");
}

#[test]
fn answers_through_existentials_print_with_the_tree_witnesses() {
    let turtle = EMPLOYEES;
    answers_as(
        turtle,
        "SELECT ?x WHERE { ?x :worksFor [] }",
        &["<ann>", "<cat>"],
    );
    // Bags: the stated rows as they are, the rest once.
    let bag = format!("{turtle} :ann :worksFor :initech .");
    answers_as(
        &bag,
        "SELECT ?x WHERE { ?x :worksFor ?y }",
        &["<ann>", "<ann>", "<cat>"],
    );
}

#[test]
fn what_the_printer_cant_write_exactly_it_reports() {
    let not = |turtle: &str, query: &str, why: &str| {
        let e = engine(turtle);
        match printed(&e, query, PrintForm::Paths) {
            Printed::NotExpressible(reasons) => {
                assert!(
                    reasons.iter().any(|r| r.contains(why)),
                    "{why}: {reasons:?}"
                );
            }
            Printed::Query { text, .. } => panic!("printed, but shouldn't be:\n{text}"),
        }
    };
    not(
        ":p a owl:FunctionalProperty . :a :p :b .",
        "SELECT ?x WHERE { ?x :p ?y }",
        "equality",
    );
    not(
        ":a owl:sameAs :b . :a :p :c .",
        "SELECT ?x WHERE { ?x :p ?y }",
        "sameAs",
    );
    not(
        ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:allValuesFrom :B ] .",
        "SELECT ?x WHERE { ?x a :B }",
        "allValuesFrom",
    );
    not(
        ":p owl:propertyChainAxiom ( :q :p ) .",
        "SELECT ?x WHERE { ?x :p ?y }",
        "recursive",
    );
    // A chain through itself with a reflexive link: of the two faults, the one met first in
    // the chain's order is the one reported.
    for (links, why) in [
        (
            "( :p :x )",
            "<http://e/p> is defined through itself (a recursive property chain)",
        ),
        ("( :x :p )", "<http://e/x> is reflexive"),
    ] {
        let e = engine(&format!(
            ":p a owl:ObjectProperty ; owl:propertyChainAxiom {links} .
             :x a owl:ObjectProperty , owl:ReflexiveProperty ."
        ));
        match printed(&e, "SELECT ?s ?o WHERE { ?s :p ?o }", PrintForm::Paths) {
            Printed::NotExpressible(reasons) => assert_eq!(reasons, [why], "{links}"),
            Printed::Query { text, .. } => panic!("printed, but shouldn't be:\n{text}"),
        }
    }
    not(
        ":p rdfs:subPropertyOf :q .",
        "SELECT ?x ?p WHERE { ?x ?p ?y }",
        "variable predicate",
    );
    let search = "SELECT ?x WHERE { ?x <http://jena.apache.org/text#query> \"b\" ; :p ?y }";
    not(":a :p :b .", search, "a text search");
    // Where NRESE's own answers are sound-only (here a transitive property meets an
    // existential), the printed query gives the same answers and says so.
    let e = engine(
        ":p a owl:TransitiveProperty .
         :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :A ] .",
    );
    let Printed::Query { completeness, .. } =
        printed(&e, "SELECT ?x WHERE { ?x :p ?y }", PrintForm::Paths)
    else {
        panic!("printable: the same answers as NRESE's");
    };
    assert_eq!(completeness.as_str(), "sound-only");
    assert!(
        completeness
            .reasons
            .iter()
            .any(|r| r.text.contains("is transitive")),
        "{completeness:?}"
    );
    // A query the closure adds nothing to prints as it is.
    let e = engine(":a :p :b .");
    let Printed::Query { text: q, .. } =
        printed(&e, "SELECT ?x WHERE { ?x :p ?y }", PrintForm::Values)
    else {
        panic!("printable");
    };
    assert!(!q.contains("DISTINCT"), "{q}");
}

/// Two ways from `:a` to `:z`, one from `:a` to `:y` and from `:d` to `:z`.
const WAYS: &str = ":a :p :b , :c . :b :q :z . :c :q :z , :y . :d :p :b .";

/// Spec (SPARQL 1.1 §18.5): `COUNT(DISTINCT *)` compares the query's variables. The text names a
/// path's inner node, so its count stands over a subquery without it, which leaves every row to
/// what stands beside the count: another aggregate, a key, a `HAVING`, an `EXISTS`, a `LIMIT`.
#[test]
fn a_printed_count_of_distinct_solutions_leaves_the_rest_of_its_group_as_it_was() {
    for (select, body, after, expected) in [
        ("(COUNT(DISTINCT *) AS ?d)", "", "", &["3"][..]),
        (
            "(COUNT(DISTINCT *) AS ?d) (COUNT(?z) AS ?n) (MIN(?z) AS ?m)",
            "",
            "",
            &["3 4 <y>"],
        ),
        (
            "?x (COUNT(DISTINCT *) AS ?d)",
            "",
            "GROUP BY ?x HAVING (COUNT(?z) > 1)",
            &["<a> 2"],
        ),
        (
            "?x (COUNT(DISTINCT *) AS ?d)",
            "",
            "GROUP BY ?x ?x",
            &["<a> 2", "<d> 1"],
        ),
        (
            "?k (COUNT(DISTINCT *) AS ?d)",
            "",
            "GROUP BY (STRLEN(STR(?x)) + IF(?z = :y, 1, 0) AS ?k)",
            &["10 2", "11 1"],
        ),
        (
            "(COUNT(DISTINCT *) AS ?d) (COUNT(?z) AS ?n)",
            "FILTER EXISTS { ?x :p :c }",
            "",
            &["2 3"],
        ),
        (
            "(COUNT(DISTINCT *) AS ?d) (COUNT(?z) AS ?n)",
            "{ SELECT ?x WHERE { ?x :p ?w } ORDER BY ?x ?w LIMIT 1 }",
            "",
            &["2 3"],
        ),
    ] {
        let query = format!("SELECT {select} WHERE {{ ?x :p/:q ?z {body} }} {after}");
        let integer = "^^<http://www.w3.org/2001/XMLSchema#integer>";
        let e = engine(WAYS);
        for form in [PrintForm::Paths, PrintForm::Values] {
            let Printed::Query { text, .. } = printed(&e, &query, form) else {
                panic!("{query}: {:?}", printed(&e, &query, form));
            };
            for text in [format!("PREFIX : <http://e/> {query}"), text] {
                let got: Vec<String> = (answers(&e, &text).iter())
                    .map(|row| row.replace(integer, "").replace('"', ""))
                    .collect();
                assert_eq!(got, expected, "{}: {text}", form.name());
            }
        }
    }
}

/// Spec (SPARQL 1.1 §18.6): an `EXISTS` puts the values of a solution into its pattern, by a key
/// that the group's pattern only reads too: here `?y`, which is `:w`, so `?z != ?y` holds.
#[test]
fn a_printed_count_of_distinct_solutions_still_gets_the_key_an_exists_puts_in() {
    let e = engine(":s :v :w . :a :p :b . :b :q :z .");
    let query = "SELECT ?s WHERE { ?s :v ?y FILTER EXISTS {
        SELECT ?y (COUNT(DISTINCT *) AS ?n) WHERE { ?x :p/:q ?z FILTER(?z != ?y) } GROUP BY ?y } }";
    assert_eq!(
        answers(&e, &format!("PREFIX : <http://e/> {query}")),
        ["<s>"]
    );
    for form in [PrintForm::Paths, PrintForm::Values] {
        let Printed::Query { text, .. } = printed(&e, query, form) else {
            panic!("{:?}", printed(&e, query, form));
        };
        assert_eq!(answers(&e, &text), ["<s>"], "{}: {text}", form.name());
    }
}

/// Spec: the same in the block of a `SERVICE`, which is printed as the query writes it otherwise:
/// what the endpoint reads there counts one solution, not one for each inner node.
#[test]
fn a_printed_service_counts_what_its_block_names() {
    use nrese_sparql_syntax::Query;
    use nrese_sparql_syntax::algebra::GraphPattern;
    use nrese_sparql_syntax::visit::Node;
    let e = engine(":a :p :b , :c . :b :q :z . :c :q :z .");
    let query = "SELECT ?n WHERE { SERVICE <urn:e> {
        SELECT (COUNT(DISTINCT *) AS ?n) WHERE { ?x :p/:q ?z } } }";
    let Printed::Query { text, .. } = printed(&e, query, PrintForm::Paths) else {
        panic!("{:?}", printed(&e, query, PrintForm::Paths));
    };
    let Query::Select { pattern, .. } = parsed(&text) else {
        panic!("a SELECT: {text}")
    };
    let block = pattern.find_local(|node| match node {
        Node::Pattern(GraphPattern::Service { inner, .. }) => Some((**inner).clone()),
        _ => None,
    });
    let block = Query::Select {
        dataset: None,
        pattern: block.expect("the call"),
        base_iri: None,
    };
    let snapshot = e.snapshot();
    let found = evaluate_query(&snapshot, &block, &QueryOptions::default()).unwrap();
    let QueryResults::Solutions(mut found) = found else {
        panic!("solutions")
    };
    let row = found.next().expect("a row").unwrap();
    assert_eq!(
        row.get("n"),
        Some(&nrese_rdf::Literal::from(1).into()),
        "{text}"
    );
}

#[test]
fn negations_and_the_default_graph_alias_print_with_the_rewriting() {
    let turtle = VISITORS;
    answers_as(
        turtle,
        "SELECT ?x WHERE { ?x a :Person FILTER NOT EXISTS { ?x :worksFor [] } }",
        &["<dan>"],
    );
    answers_as(
        turtle,
        "SELECT ?x WHERE { ?x a :Person MINUS { ?x :worksFor ?y } }",
        &["<dan>"],
    );
    answers_as(
        turtle,
        "SELECT ?x WHERE { GRAPH <urn:x-arq:DefaultGraph> { ?x :worksFor [] } }",
        &["<cat>"],
    );
}

/// The printer's budget: RL rules unfolded into each other can make the printed query
/// exponential (each class here has two rules over the one below: 2^18 copies of the
/// bottom); past its bound it says so instead of printing.
#[test]
fn the_printer_stops_at_its_size_bound() {
    let mut turtle = String::new();
    for i in 1..=18 {
        for p in ["p", "q"] {
            turtle.push_str(&format!(
                "[ owl:intersectionOf ( :C{} [ a owl:Restriction ; owl:onProperty :{p} ;
                    owl:someValuesFrom :X ] ) ] rdfs:subClassOf :C{i} .\n",
                i - 1
            ));
        }
    }
    let e = engine(&turtle);
    match printed(&e, "SELECT ?x WHERE { ?x a :C18 }", PrintForm::Paths) {
        Printed::NotExpressible(reasons) => {
            assert!(
                reasons.iter().any(|r| r.contains("class expansions")),
                "{reasons:?}"
            );
        }
        Printed::Query { text, .. } => panic!("printed {} bytes", text.len()),
    }
}

/// `f` on a thread of 512 KiB, a stack no printed length is to need more of. A stack
/// overflow aborts the process.
fn on_small_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    on_stack(512 << 10, f)
}

/// The stack the server's queries run on (tokio's blocking threads), as the depth tests
/// have it.
const QUERY_STACK: usize = 2 << 20;

/// `f` on a thread of `stack` bytes. A stack overflow aborts the process.
fn on_stack<T: Send>(stack: usize, f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(stack)
            .spawn_scoped(scope, f)
            .expect("a thread")
            .join()
            .expect("no panic")
    })
}

/// How deep `text` nests braces.
fn depth(text: &str) -> usize {
    let (mut depth, mut deepest) = (0usize, 0usize);
    for c in text.chars() {
        match c {
            '{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// `:D` over `n` existentials on `:r`, each the filler of the one before and the innermost
/// on `:B` (labelled blank nodes: the text doesn't nest); `:n0` has `n` edges over `:r` to a
/// `:B`, `:m0` one fewer.
fn existential_chain(n: usize) -> String {
    let mut turtle = String::from("_:e0 rdfs:subClassOf :D .\n");
    for i in 0..n {
        let filler = match i + 1 < n {
            true => format!("_:e{}", i + 1),
            false => ":B".to_owned(),
        };
        turtle.push_str(&format!(
            "_:e{i} a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom {filler} .\n"
        ));
    }
    for (start, edges) in [("n", n), ("m", n - 1)] {
        for i in 0..edges {
            turtle.push_str(&format!(":{start}{i} :r :{start}{} .\n", i + 1));
        }
        turtle.push_str(&format!(":{start}{edges} a :B .\n"));
    }
    turtle
}

/// Spec: an existential is its edge joined with its filler, each filler a group in the one
/// before, as the closure's algebra has it: a class defined by a chain of two existentials
/// prints in both forms and answers as the closure does, and a chain of 2,000, as many
/// groups deep, is reported for its nesting in the same small stack.
#[test]
fn an_existential_chain_prints_as_nested_groups_up_to_the_limit() {
    let query = "SELECT ?x WHERE { ?x a :D }";
    for form in [PrintForm::Paths, PrintForm::Values] {
        let e = engine(&existential_chain(2));
        let Printed::Query { text, .. } = on_small_stack(|| printed(&e, query, form)) else {
            panic!("{}, 2: not printed", form.name());
        };
        assert_eq!(answers(&e, &text), ["<n0>"], "{}", form.name());
        let e = engine(&existential_chain(2_000));
        match on_small_stack(|| printed(&e, query, form)) {
            Printed::NotExpressible(reasons) => {
                assert!(
                    reasons.iter().any(|r| r.contains("nest")),
                    "{}: {reasons:?}",
                    form.name()
                );
            }
            Printed::Query { text, .. } => {
                panic!("{}, 2,000: printed, {} deep", form.name(), depth(&text))
            }
        }
    }
}

/// `:C0` to `:C{n}`, each class's members those with an edge over `:r` to one of the next;
/// `:x0` reaches `:x{n}`, a `:C{n}`, along `n` edges.
fn class_chain(n: usize) -> String {
    let mut turtle = String::new();
    for i in 0..n {
        turtle.push_str(&format!(
            "[ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom :C{} ]
                rdfs:subClassOf :C{i} .
             :x{i} :r :x{} .\n",
            i + 1,
            i + 1
        ));
    }
    turtle.push_str(&format!(":x{n} a :C{n} .\n"));
    turtle
}

/// Each class defined through the next nests the printed query's alternatives one level
/// deeper. 32 levels print and answer as the closure does; past 128, deeper than SPARQL
/// parsers read by default, the printer reports it instead of printing, in the same stack.
#[test]
fn alternatives_nested_past_their_bound_are_reported() {
    let query = "SELECT ?x WHERE { ?x a :C0 }";
    let e = engine(&class_chain(32));
    let Printed::Query { text, .. } = on_small_stack(|| printed(&e, query, PrintForm::Paths))
    else {
        panic!("32 levels: not printed");
    };
    assert_eq!(answers(&e, &text), ["<x0>"]);
    let e = engine(&class_chain(200));
    match on_small_stack(|| printed(&e, query, PrintForm::Paths)) {
        Printed::NotExpressible(reasons) => {
            assert!(reasons.iter().any(|r| r.contains("nest")), "{reasons:?}");
        }
        Printed::Query { text, .. } => panic!("printed, {} deep", depth(&text)),
    }
}

/// Spec: what the printer prints, the parser reads back at its default settings. Over the
/// lengths of chain where the nesting reaches what SPARQL parsers read by default, each is
/// either printed as text the parser accepts, or reported as not expressible because of
/// its nesting; both happen.
#[test]
fn printed_queries_read_back_up_to_the_nesting_parsers_accept() {
    let query = "SELECT ?x WHERE { ?x a :C0 }";
    let (mut printed_some, mut refused_some) = (false, false);
    for n in (16..=144).step_by(4) {
        let e = engine(&class_chain(n));
        match on_small_stack(|| printed(&e, query, PrintForm::Paths)) {
            Printed::Query { text, .. } => {
                if let Err(error) = SparqlParser::new().parse_query(&text) {
                    panic!("{n} classes: printed, and the parser refused it: {error}");
                }
                printed_some = true;
            }
            Printed::NotExpressible(reasons) => {
                assert!(
                    reasons.iter().any(|r| r.contains("nest")),
                    "{n} classes: {reasons:?}"
                );
                refused_some = true;
            }
        }
    }
    assert!(printed_some && refused_some);
}

/// Spec: alternatives of alternatives are one set of alternatives, as SPARQL's algebra
/// joins a union of unions into one. A class implied by a chain of binary unions, as deep
/// as the parser nests, over values of a property, is printed in both forms as text the
/// parser reads back, and the printed query answers the first value's subject and the
/// last one's. (The chain is written flat, each union and value a labelled node, so that
/// only the classes nest.)
#[test]
fn unions_of_unions_print_as_one_union() {
    answers_as(
        &union_chain(nrese_sparql_syntax::DEFAULT_MAX_NESTING),
        "SELECT ?x WHERE { ?x a :D }",
        &["<first>", "<last>"],
    );
}

/// `:D` implied by a chain of `n` binary unions over `hasValue` restrictions on `:p`, each
/// union the second branch of the one before; `:first` has the first value, `:last` the
/// last. Written flat, each union and value a labelled node.
fn union_chain(n: usize) -> String {
    let mut turtle = String::from("_:u0 rdfs:subClassOf :D .\n:first :p :v0 .\n");
    for i in 0..=n {
        turtle.push_str(&format!(
            "_:r{i} a owl:Restriction ; owl:onProperty :p ; owl:hasValue :v{i} .\n"
        ));
    }
    for i in 0..n {
        let rest = if i + 1 < n {
            format!("_:u{}", i + 1)
        } else {
            format!("_:r{n}")
        };
        turtle.push_str(&format!("_:u{i} owl:unionOf ( _:r{i} {rest} ) .\n"));
    }
    turtle.push_str(&format!(":last :p :v{n} .\n"));
    turtle
}

/// `:C0` to `:C{n}`, each `:Ci` implied by a union of a value of `:p` and an edge over `:r`
/// to `owl:Nothing` or the next class, written flat; `:first` has the first value, and
/// `:z0` reaches, along `:r`, `:z{n-1}`, which has the last value.
fn nothing_union_chain(n: usize) -> String {
    let mut turtle = String::from(":first :p :v0 .\n");
    for i in 0..n {
        turtle.push_str(&format!(
            "_:h{i} a owl:Restriction ; owl:onProperty :p ; owl:hasValue :v{i} .
             _:n{i} owl:unionOf ( owl:Nothing :C{} ) .
             _:e{i} a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom _:n{i} .
             _:u{i} owl:unionOf ( _:h{i} _:e{i} ) ; rdfs:subClassOf :C{i} .
             :z{i} :r :z{} .\n",
            i + 1,
            i + 1
        ));
    }
    turtle.push_str(&format!(":z{} :p :v{} .\n", n - 1, n - 1));
    turtle
}

/// Spec: a union with `owl:Nothing` is its other branch, and a union beside the others a
/// class is implied by is one of them, as the closure and SPARQL's algebra have it: each
/// link of the chain above nests the printed query as one class over the next does, not
/// once for each union written. With more links than three levels a link would allow
/// within the parser's limit, the query is printed in both forms as text the parser reads
/// back, and answers the first value's subject and the start of the chain.
#[test]
fn unions_with_nothing_print_as_the_branches_they_keep() {
    answers_as(
        &nothing_union_chain(nrese_sparql_syntax::DEFAULT_MAX_NESTING / 3 + 1),
        "SELECT ?x WHERE { ?x a :C0 }",
        &["<first>", "<z0>"],
    );
}

/// Spec: a query nested far past what the parser reads is reported, not built and then
/// dropped: a chain of classes, each defined through the next, many times longer than the
/// parser's limit (within the printer's bound on class expansions), is reported for its
/// nesting in the same small stack.
#[test]
fn a_chain_far_past_the_limit_is_reported_in_the_same_stack() {
    let e = engine(&class_chain(50_000));
    let query = "SELECT ?x WHERE { ?x a :C0 }";
    for form in [PrintForm::Paths, PrintForm::Values] {
        match on_small_stack(|| printed(&e, query, form)) {
            Printed::NotExpressible(reasons) => {
                assert!(
                    reasons.iter().any(|r| r.contains("nest")),
                    "{}: {reasons:?}",
                    form.name()
                );
            }
            Printed::Query { text, .. } => {
                panic!("{}: printed, {} deep", form.name(), depth(&text))
            }
        }
    }
}

/// Whether `printed` is a query the parser reads at its default settings, and how deep the
/// parser nests it.
fn read_back(printed: &Printed) -> Option<usize> {
    let Printed::Query { text, .. } = printed else {
        return None;
    };
    match SparqlParser::new().parse_query(text).ok()? {
        nrese_sparql_syntax::Query::Select { pattern, .. } => Some(pattern.depth()),
        _ => None,
    }
}

/// The longest of `prints`'s chains, from one link up, that it prints: the longer ones
/// don't.
fn longest(prints: impl Fn(usize) -> bool) -> usize {
    let (mut printed, mut refused) = (0, 1);
    while prints(refused) {
        (printed, refused) = (refused, refused * 2);
    }
    while refused - printed > 1 {
        let middle = (printed + refused) / 2;
        match prints(middle) {
            true => printed = middle,
            false => refused = middle,
        }
    }
    printed
}

/// The data of a chain of `n` links.
type Chain = fn(usize) -> String;

/// Spec: the printer refuses only what the parser refuses. Of each shape whose
/// alternatives nest deeper with each link (a chain of classes, each defined through the
/// next; the chain of unions with `owl:Nothing` above), in each form, for the query and
/// the same query `DISTINCT` (a level more above the chain): at the longest chain the
/// printer prints, the text reads back and answers as the closure does; one link more,
/// nesting it as much deeper as the link before did, would be past the parser's limit, and
/// is reported for its nesting. The chain of classes, two levels a link, reaches the limit
/// itself with one of the two queries.
#[test]
fn printed_queries_reach_the_parsers_limit_and_no_further() {
    let limit = nrese_sparql_syntax::DEFAULT_MAX_NESTING;
    let queries = [
        "SELECT ?x WHERE { ?x a :C0 }",
        "SELECT DISTINCT ?x WHERE { ?x a :C0 }",
    ];
    let shapes: [(&str, Chain, &[&str]); 2] = [
        ("classes", class_chain, &["<x0>"]),
        (
            "unions with nothing",
            nothing_union_chain,
            &["<first>", "<z0>"],
        ),
    ];
    for (name, shape, expected) in shapes {
        for form in [PrintForm::Paths, PrintForm::Values] {
            let mut deepest_of = Vec::new();
            for query in queries {
                let print = |n: usize| {
                    let e = engine(&shape(n));
                    let printed = on_small_stack(|| printed(&e, query, form));
                    (e, printed)
                };
                let what = |n: usize| format!("{name} in {}, {n} links: {query}", form.name());
                let n = longest(|n| matches!(print(n).1, Printed::Query { .. }));
                assert!(n > 1, "{}", what(n));
                let (e, at_most) = print(n);
                let deepest = read_back(&at_most).unwrap_or_else(|| panic!("{}", what(n)));
                let before =
                    read_back(&print(n - 1).1).unwrap_or_else(|| panic!("{}", what(n - 1)));
                assert!(
                    deepest <= limit && deepest > before,
                    "{}: {before}, then {deepest}",
                    what(n)
                );
                assert!(
                    deepest + (deepest - before) > limit,
                    "{}: {before}, then {deepest}: one more is read",
                    what(n)
                );
                let Printed::Query { text, .. } = &at_most else {
                    unreachable!("read back")
                };
                assert_eq!(answers(&e, text), *expected, "{}", what(n));
                match print(n + 1).1 {
                    Printed::NotExpressible(reasons) => {
                        assert!(
                            reasons.iter().any(|r| r.contains("nest")),
                            "{}: {reasons:?}",
                            what(n + 1)
                        );
                    }
                    Printed::Query { .. } => unreachable!("the longest printed"),
                }
                deepest_of.push(deepest);
            }
            if name == "classes" {
                assert!(
                    deepest_of.contains(&limit),
                    "{name} in {}: {deepest_of:?}",
                    form.name()
                );
            }
        }
    }
}

/// [`class_chain`] of `n` links, and `:D` implied by the intersection of `:C0` with an
/// edge over `:s` to the intersection of `owl:Nothing` and `:C0`; `:d` is a `:D`.
fn nothing_beside_a_chain(n: usize) -> String {
    format!(
        "{}[ owl:intersectionOf ( :C0 [ a owl:Restriction ; owl:onProperty :s ;
            owl:someValuesFrom [ owl:intersectionOf ( owl:Nothing :C0 ) ] ] ) ]
            rdfs:subClassOf :D .
         :d a :D .\n",
        class_chain(n)
    )
}

/// Spec: an intersection with a part that can't hold is dropped whole, as the closure
/// drops it, before anything in it is refused: `:D`'s left side intersects `:C0` of a chain
/// nested past the parser's limit with an edge to `owl:Nothing`, so it prints in both
/// forms as `:D`'s other branches, and answers `:d`.
#[test]
fn an_intersection_that_cant_hold_drops_what_is_past_the_limit() {
    answers_as(
        &nothing_beside_a_chain(70),
        "SELECT ?x WHERE { ?x a :D }",
        &["<d>"],
    );
}

/// A count of the members of `:C0` per subject of `:r`.
const COUNTED: &str = "SELECT ?x (COUNT(EXISTS { ?x a :C0 }) AS ?c) WHERE { ?x :r ?y } GROUP BY ?x";

/// Spec: what the writer leaves out of the text is not refused for what is in it: an
/// aggregate nothing reads ([`unused_aggregates`]) over a class nested past the parser's
/// limit is left out, so the query prints in both forms as its pattern and its groups and
/// answers each subject of `:r`; the same aggregate read is written, and refused for the
/// class's nesting.
#[test]
fn an_aggregate_left_out_isnt_refused_for_what_is_in_it() {
    let e = engine(&class_chain(70));
    for form in [PrintForm::Paths, PrintForm::Values] {
        let Printed::Query { text, .. } =
            on_small_stack(|| print(&e.snapshot(), &unused_aggregates(COUNTED), form).unwrap())
        else {
            panic!("{}: not printed", form.name());
        };
        assert!(!text.contains("C0"), "{}: {text}", form.name());
        assert_eq!(answers(&e, &text).len(), 70, "{}: {text}", form.name());
        let read = on_small_stack(|| printed(&e, COUNTED, form));
        assert!(
            matches!(&read, Printed::NotExpressible(reasons) if reasons.iter().any(|r| r.contains("would nest deeper"))),
            "{}: {read:?}",
            form.name()
        );
    }
}

/// Spec: a printed query is refused for its nesting only where the pattern it writes holds
/// the mark ([`print`]); a string in the query is a value, whatever its text. An aggregate
/// nothing reads over a class nested past the parser's limit is left out, and the query's
/// filter compares with a string spelling the mark's text: it prints in both forms and
/// answers each subject of `:r`.
#[test]
fn a_string_is_never_read_as_the_mark() {
    let e = engine(&class_chain(70));
    let mark = super::past_the_limit();
    let query = format!(
        "SELECT ?x (COUNT(EXISTS {{ ?x a :C0 }}) AS ?c) \
         WHERE {{ ?x :r ?y FILTER(?y != \"{mark}\") }} GROUP BY ?x"
    );
    for form in [PrintForm::Paths, PrintForm::Values] {
        let printed = on_small_stack(|| print(&e.snapshot(), &unused_aggregates(&query), form));
        let text = match printed {
            Ok(Printed::Query { text, .. }) => text,
            other => panic!("{}: not printed: {other:?}", form.name()),
        };
        assert_eq!(answers(&e, &text).len(), 70, "{}: {text}", form.name());
    }
}

/// Spec: the mark the printer leaves where a pattern is past the limit is a term the grammar
/// can't name, so no query is refused for naming it: it isn't an IRI, and the parser reads no
/// query that writes it where a query names a term (a string may still spell its text).
#[test]
fn no_query_text_holds_the_mark() {
    let mark = super::past_the_limit();
    assert!(nrese_rdf::NamedNode::new(mark.as_str()).is_err());
    for text in [
        format!("SELECT * WHERE {{ ?s {mark} {mark} }}"),
        format!("SELECT * WHERE {{ ?s ?p ?o FILTER(?o = {mark}) }}"),
        format!("SELECT * WHERE {{ VALUES ?v {{ {mark} }} }}"),
    ] {
        assert!(SparqlParser::new().parse_query(&text).is_err(), "{text}");
    }
}

/// Spec: an existential's filler is written as a group after its edge, kept apart from the
/// edge: a class implied by an edge to the next class prints in the values form as exactly
/// this text, and answers the edge's subject.
#[test]
fn a_filler_prints_as_a_group_after_its_edge() {
    let e = engine(&class_chain(1));
    let query = "SELECT ?x WHERE { ?x a :C0 }";
    let Printed::Query { text, .. } = printed(&e, query, PrintForm::Values) else {
        panic!("not printed");
    };
    let expected = concat!(
        "SELECT ?x WHERE { { SELECT DISTINCT ?x WHERE { ",
        "{ VALUES ( ?_m3 ) { ( <http://e/C0> ) } ",
        "?x <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> ?_m3 . } UNION ",
        "{ VALUES ( ?_m2 ) { ( <http://e/r> ) } ?x ?_m2 ?_m0 . ",
        "{ VALUES ( ?_m1 ) { ( <http://e/C1> ) } ",
        "?_m0 <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> ?_m1 . } } } } }"
    );
    assert_eq!(text, expected);
    assert_eq!(answers(&e, &text), ["<x0>"]);
}

/// Spec: unions of unions are one union however deep they are written: a class implied by
/// a chain of 1,000 binary unions over values of a property prints in both forms, in the
/// same small stack, as text the parser reads back, and answers the first value's subject
/// and the last one's.
#[test]
fn unions_of_unions_print_as_one_union_at_any_depth() {
    let e = engine(&union_chain(1_000));
    let query = "SELECT ?x WHERE { ?x a :D }";
    for form in [PrintForm::Paths, PrintForm::Values] {
        let Printed::Query { text, .. } = on_small_stack(|| printed(&e, query, form)) else {
            panic!("{}: not printed", form.name());
        };
        assert_eq!(answers(&e, &text), ["<first>", "<last>"], "{}", form.name());
    }
}

/// `:C0` to `:C{n}`, each `:Ci` implied by the intersection of `owl:Thing` with the union of
/// `:C{i+1}` and a value of `:p`, written flat; `:first` has the first value, `:x` is a
/// `:C{n}`.
fn thing_union_chain(n: usize) -> String {
    let mut turtle = String::from(":first :p :v0 .\n");
    for i in 0..n {
        turtle.push_str(&format!(
            "_:h{i} a owl:Restriction ; owl:onProperty :p ; owl:hasValue :v{i} .
             _:u{i} owl:unionOf ( :C{} _:h{i} ) .
             _:a{i} owl:intersectionOf ( owl:Thing _:u{i} ) ; rdfs:subClassOf :C{i} .\n",
            i + 1
        ));
    }
    turtle.push_str(&format!(":x a :C{n} .\n"));
    turtle
}

/// Spec: what the printer builds is written, read back and dropped on the stack the
/// server's queries run on, however deep the parser would read it. Its shape here is the
/// one whose text nests slowest against the levels the printer builds: each link an
/// intersection with `owl:Thing` (a join) around a union, which the parser takes into the
/// union around it, so that each link nests the text one level and the algebra the parser
/// builds none ([`thing_union_chain`]). Each form writes levels of its own around the
/// chain (the query's wrappers; in the paths form, the subclass path too), so its chains
/// reach the parser's limit at lengths of their own, set by the limit: in the paths form
/// the printer prints up to `limit - 9` links and builds up to `limit - 6`, in the values
/// form up to `limit - 4` and `limit - 1`. At each of those lengths: the longest chain it
/// prints answers the first value's subject and the last class's member, its text one
/// level deeper than one link fewer and the parser's algebra no deeper; one link more, and
/// the longest chain whose pattern it builds, are refused only when the parser reads their
/// text back; one link more than that is refused before it is built.
#[test]
fn the_deepest_pattern_built_is_written_and_dropped_on_a_query_stack() {
    let query = "SELECT ?x WHERE { ?x a :C0 }";
    let limit = nrese_sparql_syntax::DEFAULT_MAX_NESTING;
    for (form, built) in [
        (PrintForm::Paths, limit - 6),
        (PrintForm::Values, limit - 1),
    ] {
        let printable = built - 3;
        let print = |n: usize| {
            let e = engine(&thing_union_chain(n));
            let printed = on_stack(QUERY_STACK, || printed(&e, query, form));
            (e, printed)
        };
        let refused_for = |printed: &Printed, why: &str| matches!(printed, Printed::NotExpressible(reasons) if reasons.iter().any(|r| r.contains(why)));
        let what = |n: usize| format!("{}, {n} links", form.name());
        for n in [printable + 1, built] {
            assert!(
                refused_for(&print(n).1, "isn't read back"),
                "{}: {:?}",
                what(n),
                print(n).1
            );
        }
        assert!(
            refused_for(&print(built + 1).1, "would nest deeper"),
            "{}: {:?}",
            what(built + 1),
            print(built + 1).1
        );
        let (e, at_most) = print(printable);
        let Printed::Query { text, .. } = &at_most else {
            unreachable!("printed")
        };
        assert_eq!(answers(&e, text), ["<first>", "<x>"], "{}", what(printable));
        let Printed::Query { text: before, .. } = print(printable - 1).1 else {
            panic!("{}: not printed", what(printable - 1))
        };
        assert_eq!(depth(text), depth(&before) + 1, "{}", what(printable));
        assert_eq!(
            read_back(&at_most),
            read_back(&print(printable - 1).1),
            "{}",
            what(printable)
        );
    }
}

// --- The printed text against the line's -----------------------------------------------

/// A left side over the next class of a chain ([`linked`]): the next class, `owl:Nothing`,
/// `owl:Thing`, a value of `:p`, an existential over `:r`, and the intersection and the union
/// of two.
#[derive(Clone)]
enum Side {
    Next,
    Nothing,
    Thing,
    Value,
    Exists(Box<Side>),
    And(Box<Side>, Box<Side>),
    Or(Box<Side>, Box<Side>),
}

impl Side {
    fn turtle(&self, i: usize) -> String {
        match self {
            Self::Next => format!(":C{}", i + 1),
            Self::Nothing => "owl:Nothing".to_owned(),
            Self::Thing => "owl:Thing".to_owned(),
            Self::Value => {
                format!("[ a owl:Restriction ; owl:onProperty :p ; owl:hasValue :v{i} ]")
            }
            Self::Exists(filler) => format!(
                "[ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom {} ]",
                filler.turtle(i)
            ),
            Self::And(a, b) => {
                format!("[ owl:intersectionOf ( {} {} ) ]", a.turtle(i), b.turtle(i))
            }
            Self::Or(a, b) => format!("[ owl:unionOf ( {} {} ) ]", a.turtle(i), b.turtle(i)),
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Next => "next".to_owned(),
            Self::Nothing => "nothing".to_owned(),
            Self::Thing => "thing".to_owned(),
            Self::Value => "value".to_owned(),
            Self::Exists(filler) => format!("some({})", filler.name()),
            Self::And(a, b) => format!("and({},{})", a.name(), b.name()),
            Self::Or(a, b) => format!("or({},{})", a.name(), b.name()),
        }
    }
}

/// The left sides of the chains compared: each plain one and each of two plain ones, and
/// each of those of two with the next class, a value, `owl:Thing` or `owl:Nothing` around it.
fn sides() -> Vec<Side> {
    let plain = [Side::Next, Side::Nothing, Side::Thing, Side::Value];
    let b = |s: &Side| Box::new(s.clone());
    let mut two: Vec<Side> = plain.iter().map(|s| Side::Exists(b(s))).collect();
    for (i, x) in plain.iter().enumerate() {
        for y in &plain[i..] {
            two.push(Side::And(b(x), b(y)));
            two.push(Side::Or(b(x), b(y)));
        }
    }
    let mut all: Vec<Side> = plain.to_vec();
    all.extend(two.iter().cloned());
    for s in &two {
        all.push(Side::Exists(b(s)));
        all.push(Side::And(b(s), b(&Side::Next)));
        all.push(Side::Or(b(s), b(&Side::Value)));
        all.push(Side::And(b(s), b(&Side::Thing)));
        all.push(Side::And(b(s), b(&Side::Nothing)));
    }
    all
}

/// `:C0` to `:C{n}`, each `:Ci` implied by `side` over `:C{i+1}`.
fn linked(side: &Side, n: usize) -> String {
    let mut turtle = String::new();
    for i in 0..n {
        turtle.push_str(&format!("{} rdfs:subClassOf :C{i} .\n", side.turtle(i)));
    }
    turtle
}

/// What is compared with the line's text: a name, a store, a query.
type Compared = (String, String, Asked);

/// A compared query: its text, or its text without its `SELECT` expressions
/// ([`unused_aggregates`]).
#[derive(Clone, Copy)]
enum Asked {
    Text(&'static str),
    Unused(&'static str),
}

impl Asked {
    fn printed(self, e: &Engine, form: PrintForm) -> Printed {
        match self {
            Self::Text(query) => printed(e, query, form),
            Self::Unused(query) => print(&e.snapshot(), &unused_aggregates(query), form).unwrap(),
        }
    }
}

/// The round-trip tests' stores and queries; the chains of each of [`sides`] at lengths
/// around the parser's limit; the chains of the tests above at every length up to past it,
/// and at lengths up to many times it; `owl:Nothing` beside a chain past it; a count over a
/// chain of classes around the limit, read and nothing reading it.
fn compared() -> Vec<Compared> {
    let c0 = Asked::Text("SELECT ?x WHERE { ?x a :C0 }");
    let d = Asked::Text("SELECT ?x WHERE { ?x a :D }");
    let mut cases: Vec<Compared> = ROUND_TRIPS
        .iter()
        .enumerate()
        .map(|(i, (turtle, query))| {
            let query = Asked::Text(query);
            (format!("round trip {i}"), (*turtle).to_owned(), query)
        })
        .collect();
    let lengths = [
        1, 2, 3, 8, 32, 62, 63, 64, 65, 100, 126, 127, 128, 129, 200, 512,
    ];
    for side in sides() {
        for n in lengths {
            cases.push((format!("{} x{n}", side.name()), linked(&side, n), c0));
        }
    }
    let chains: [(&str, Chain, Asked); 5] = [
        ("classes", class_chain, c0),
        ("existentials", existential_chain, d),
        ("unions", union_chain, d),
        ("unions with nothing", nothing_union_chain, c0),
        ("thing and union", thing_union_chain, c0),
    ];
    let far = [256, 1_024, 4_096, 16_384, 65_536];
    for (name, chain, query) in chains {
        for n in (1..=140).chain(far) {
            cases.push((format!("{name} x{n}"), chain(n), query));
        }
    }
    for n in [1, 32, 60, 63, 64, 65, 70, 128, 200] {
        cases.push((
            format!("nothing beside classes x{n}"),
            nothing_beside_a_chain(n),
            d,
        ));
    }
    for n in [1, 32, 60, 63, 64, 65, 70, 128, 200] {
        let counted = [
            ("read", Asked::Text(COUNTED)),
            ("unread", Asked::Unused(COUNTED)),
        ];
        for (how, query) in counted {
            cases.push((
                format!("count {how} over classes x{n}"),
                class_chain(n),
                query,
            ));
        }
    }
    cases
}

/// FNV-1a: a text's hash, the same on every build.
fn hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The printed text of each of [`compared`] in each form, for the comparison with the
/// line's (`NRESE_PRINT_DUMP=<file>`, appended to, from the case `NRESE_PRINT_FROM` on).
/// Per case a line `start`, then `case` with its number, name and form, then `text` with
/// its length, its hash and how deep the parser reads it back (or `unread` and why), the
/// text itself if short; or `refused` and the reasons. Each case runs on a thread of the
/// command line's stack (8 MiB, Linux's main thread): one that ends its thread ends the
/// process after its `start` line.
#[test]
#[ignore = "run by the comparison with the line's text"]
fn printed_texts_for_the_comparison() {
    use std::io::Write;
    let Some(path) = std::env::var_os("NRESE_PRINT_DUMP") else {
        return;
    };
    let from: usize = std::env::var("NRESE_PRINT_FROM")
        .ok()
        .and_then(|from| from.parse().ok())
        .unwrap_or(0);
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("the dump");
    let forms = [PrintForm::Paths, PrintForm::Values];
    let cases = compared();
    for (at, (name, turtle, query)) in cases.iter().enumerate() {
        for (f, form) in forms.into_iter().enumerate() {
            let number = 2 * at + f;
            if number < from {
                continue;
            }
            writeln!(out, "start\t{number}").expect("written");
            out.flush().expect("flushed");
            let e = engine(turtle);
            let printed = on_stack(8 << 20, || query.printed(&e, form));
            let mut lines = vec![format!("case\t{number}\t{name}\t{}", form.name())];
            match printed {
                Printed::Query { text, .. } => {
                    let reads = match SparqlParser::new().parse_query(&text) {
                        Ok(nrese_sparql_syntax::Query::Select { pattern, .. }) => {
                            format!("reads {}", pattern.depth())
                        }
                        Ok(_) => "reads".to_owned(),
                        Err(error) => format!("unread {error}"),
                    };
                    lines.push(format!(
                        "text\t{}\t{:016x}\t{reads}",
                        text.len(),
                        hash(&text)
                    ));
                    if text.len() <= 4_096 {
                        lines.push(format!("full\t{}", text.replace('\n', "\\n")));
                    }
                }
                Printed::NotExpressible(reasons) => {
                    lines.push(format!("refused\t{}", reasons.join(" | ")));
                }
            }
            for line in lines {
                writeln!(out, "{line}").expect("written");
            }
            out.flush().expect("flushed");
        }
    }
    writeln!(out, "done\t{}", 2 * cases.len()).expect("written");
}

// --- Property chains nested deep ----------------------------------------------------------

/// `:a0` to `:a{n}`, each `:ai` implied by the chain of `:bi` and `:z`, and `:a{i+1}` a
/// sub-property of `:bi`: the paths of `:a0` nest two levels deeper with each link. Closed,
/// `:a{n}` is implied by the chain of `:b{n}` and `:z` too, and `:a0` is a sub-property of
/// `:b{n}`, so that `:a0` is implied through itself.
fn property_chain(n: usize, closed: bool) -> String {
    let mut turtle = String::from(":z a owl:ObjectProperty .\n");
    let links = if closed { n + 1 } else { n };
    for i in 0..links {
        let sub = if i < n { i + 1 } else { 0 };
        turtle.push_str(&format!(
            ":a{i} a owl:ObjectProperty ; owl:propertyChainAxiom ( :b{i} :z ) .
             :b{i} a owl:ObjectProperty .
             :a{sub} rdfs:subPropertyOf :b{i} .\n"
        ));
    }
    turtle.push_str(&format!(":a{n} a owl:ObjectProperty .\n"));
    turtle
}

/// What `printed` refuses for, in a small stack.
fn refused_on_small_stack(turtle: &str, query: &str, form: PrintForm) -> Vec<String> {
    let e = engine(turtle);
    match on_small_stack(|| printed(&e, query, form)) {
        Printed::NotExpressible(reasons) => reasons,
        Printed::Query { text, .. } => panic!("{}: printed, {} deep", form.name(), depth(&text)),
    }
}

/// Spec: a property's paths nested past what the parser reads are refused with the parser's
/// own reason, at the place where it stops reading, however much deeper they nest: a
/// property over a chain of 64 links (each nesting its paths two levels deeper, so the text
/// nests past the limit) and over one of 2,000 are refused alike in both forms, in the
/// same small stack. Closed, both are refused as defined through themselves.
#[test]
fn a_property_chain_past_the_limit_is_refused_where_the_parser_stops() {
    let query = "SELECT ?x ?y WHERE { ?x :a0 ?y }";
    for form in [PrintForm::Paths, PrintForm::Values] {
        let short = refused_on_small_stack(&property_chain(64, false), query, form);
        assert!(
            short.iter().any(|r| r.contains("isn't read back")),
            "{}: {short:?}",
            form.name()
        );
        let long = refused_on_small_stack(&property_chain(2_000, false), query, form);
        assert_eq!(long, short, "{}", form.name());
        for n in [64, 2_000] {
            assert_eq!(
                refused_on_small_stack(&property_chain(n, true), query, form),
                ["<http://e/a0> is defined through itself (a recursive property chain)"],
                "{}, closed, {n} links",
                form.name()
            );
        }
    }
}

/// Spec: a class's branch over a property whose paths nest past what the parser reads is
/// refused for its nesting, however much deeper they nest: a class implied by an existential
/// over a property of a chain of 64 links and of 2,000 are refused alike in both forms, in
/// the same small stack.
#[test]
fn an_existential_over_a_property_chain_past_the_limit_is_refused_for_its_nesting() {
    let query = "SELECT ?x WHERE { ?x a :D }";
    let existential = "[ a owl:Restriction ; owl:onProperty :a0 ; owl:someValuesFrom owl:Thing ]
        rdfs:subClassOf :D .\n";
    for form in [PrintForm::Paths, PrintForm::Values] {
        let reasons = |n: usize| {
            let turtle = format!("{existential}{}", property_chain(n, false));
            refused_on_small_stack(&turtle, query, form)
        };
        let short = reasons(64);
        assert!(
            short.iter().any(|r| r.contains("would nest deeper")),
            "{}: {short:?}",
            form.name()
        );
        assert_eq!(reasons(2_000), short, "{}", form.name());
    }
}

/// `:a0` to `:a{n}`, the inverse of each `:ai` implied by the chain of `:a{i+1}` and `:z`: the
/// paths of `:a0` go through the inverse of `:a1`, then `:a2` itself, then the inverse of
/// `:a3`, the orientations alternating, two levels deeper with each link, with no
/// sub-property in the hierarchy. Closed, the inverse of `:a{n}` is implied by the
/// chain of `:a0` and `:z` too, so that `:a0` is implied through itself.
fn inverse_chain(n: usize, closed: bool) -> String {
    let mut turtle = String::from(":z a owl:ObjectProperty .\n");
    let links = if closed { n + 1 } else { n };
    for i in 0..links {
        let next = if i < n { i + 1 } else { 0 };
        turtle.push_str(&format!(
            ":a{i} a owl:ObjectProperty .
             _:inverse{i} owl:inverseOf :a{i} ; owl:propertyChainAxiom ( :a{next} :z ) .\n"
        ));
    }
    turtle.push_str(&format!(":a{n} a owl:ObjectProperty .\n"));
    turtle
}

/// Spec: a property's paths are walked in the same stack however deep its chains nest: in a
/// thread the test starts with a stack of 1 MiB, a property over a chain of 10,000 links and
/// one over 100,000 are refused as one of 64 links is, with the parser's own reason at the
/// place it stops reading; closed, both are refused as defined through themselves.
#[test]
fn a_property_chain_is_walked_in_the_same_stack_at_any_depth() {
    let query = "SELECT ?x ?y WHERE { ?x :a0 ?y }";
    let refused = |turtle: String| {
        let e = engine(&turtle);
        match on_stack(1 << 20, || printed(&e, query, PrintForm::Paths)) {
            Printed::NotExpressible(reasons) => reasons,
            Printed::Query { text, .. } => panic!("printed, {} deep", depth(&text)),
        }
    };
    let short = refused(inverse_chain(64, false));
    assert!(
        short.iter().any(|r| r.contains("isn't read back")),
        "{short:?}"
    );
    for n in [10_000, 100_000] {
        assert_eq!(refused(inverse_chain(n, false)), short, "{n} links");
        assert_eq!(
            refused(inverse_chain(n, true)),
            ["<http://e/a0> is defined through itself (a recursive property chain)"],
            "closed, {n} links"
        );
    }
}

/// Spec: the parts of an intersection on the right of an axiom are each implied, however
/// deep intersections nest there: `:C` implied the intersection of `:A0` and the next
/// intersection, 10,000 deep (labelled blank nodes: the text doesn't nest), prints in both
/// forms, in the same small stack, and the innermost part's members are `:C`'s.
#[test]
fn intersections_nested_on_the_right_print_at_any_depth() {
    let n = 10_000;
    let mut turtle = String::from(":C rdfs:subClassOf _:i0 .\n:x a :C .\n");
    for i in 0..n {
        let rest = match i + 1 < n {
            true => format!("_:i{}", i + 1),
            false => format!(":A{}", i + 1),
        };
        turtle.push_str(&format!("_:i{i} owl:intersectionOf ( :A{i} {rest} ) .\n"));
    }
    let e = engine(&turtle);
    let query = format!("SELECT ?x WHERE {{ ?x a :A{n} }}");
    for form in [PrintForm::Paths, PrintForm::Values] {
        let Printed::Query { text, .. } = on_small_stack(|| printed(&e, &query, form)) else {
            panic!("{}: not printed", form.name());
        };
        assert_eq!(answers(&e, &text), ["<x>"], "{}", form.name());
    }
}
