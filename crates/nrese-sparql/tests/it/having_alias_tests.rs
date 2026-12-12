//! A HAVING that reads a SELECT alias (`nrese_sparql::compat`), where the query around it
//! reads the subquery it stands in.

use nrese_engine::{Engine, EngineConfig};
use nrese_sparql::{QueryOptions, QueryResults, evaluate_query};

/// `text`, read with the HAVING extension, asked of an empty store.
fn ask(text: &str) -> bool {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let query = nrese_sparql::compat::parse_query(text, None).expect("parsed");
    let snapshot = engine.snapshot();
    match evaluate_query(&snapshot, &query, &QueryOptions::default()).expect("evaluated") {
        QueryResults::Boolean(answer) => answer,
        _ => panic!("an ASK"),
    }
}

/// Spec: EXISTS puts the outer solution's values into its pattern (SPARQL 1.1 §18.6), and
/// a subquery lets in the values of the variables it projects. That holds where the
/// subquery's HAVING reads a SELECT alias as where it reads none: the outer value reaches
/// the rows the subquery aggregates, with GROUP BY and without it.
#[test]
fn a_correlated_exists_reaches_the_rows_a_having_on_an_alias_aggregates() {
    // Without GROUP BY (`?z` is projected through the trailing VALUES): the outer value
    // leaves one of the two rows to count.
    assert!(!ask(
        "ASK { VALUES ?z { 1 } FILTER EXISTS { SELECT ?z (COUNT(*) AS ?a) \
         WHERE { VALUES ?z { 1 2 } } HAVING (?a > 1) LIMIT 1 VALUES ?z { 1 2 } } }"
    ));
    // An outer row with no value for `?z` leaves both rows to count, and the HAVING keeps
    // them. (Read as standard, `?a` is unbound in the HAVING and nothing passes.)
    assert!(ask(
        "ASK { VALUES ?y { 1 } FILTER EXISTS { SELECT ?z (COUNT(*) AS ?a) \
         WHERE { VALUES ?z { 1 2 } } HAVING (?a > 1) LIMIT 1 VALUES ?z { 1 2 } } }"
    ));
    // Grouped by `?z`: the outer value selects its group, of one row or of two.
    let grouped = |z: u32| {
        ask(&format!(
            "ASK {{ VALUES ?z {{ {z} }} FILTER EXISTS {{ SELECT ?z (COUNT(*) AS ?a) \
             WHERE {{ VALUES (?z ?w) {{ (1 1) (1 2) (2 1) }} }} GROUP BY ?z HAVING (?a > 1) \
             LIMIT 1 }} }}"
        ))
    };
    assert!(!grouped(2));
    assert!(grouped(1));
}

/// Spec: the outer value reaches the rows a subquery aggregates also where the subquery's
/// pattern reads it only in a filter: the filter on the outer value decides which rows the
/// group counts, and the HAVING on the count decides whether the subquery has a row.
#[test]
fn a_correlated_exists_reaches_a_filter_in_the_rows_a_having_on_an_alias_aggregates() {
    let counted = |z: u32| {
        ask(&format!(
            "ASK {{ VALUES ?z {{ {z} }} FILTER EXISTS {{ SELECT ?z (COUNT(*) AS ?a) \
             WHERE {{ VALUES ?w {{ 1 2 }} FILTER(?z = 1) }} HAVING (?a > 1) LIMIT 1 \
             VALUES ?z {{ 1 2 }} }} }}"
        ))
    };
    assert!(counted(1));
    assert!(!counted(2));
}

/// Spec: an aggregate's alias may have the name of a variable of the pattern it groups:
/// above the group the name is the aggregate's, and a HAVING on it reads the aggregate.
#[test]
fn a_having_reads_an_aggregate_named_as_a_variable_of_its_pattern() {
    assert!(ask(
        "ASK { { SELECT (COUNT(*) AS ?x) WHERE { VALUES ?x { 1 2 } } HAVING (?x > 0) } \
         FILTER(?x = 2) }"
    ));
}

/// Spec: a HAVING reads a SELECT alias as the expression it names (`nrese_sparql::compat`),
/// so each mention is an evaluation of its own: a function that gives a new value at each
/// call (`UUID`) gives one at each mention, in the HAVING and in an alias it reads. `NOW`
/// is one value per query, and so is any alias that calls no such function.
#[test]
fn a_having_evaluates_an_alias_at_each_mention() {
    let having = |aliases: &str, condition: &str| {
        let text = format!(
            "ASK {{ {{ SELECT ?x {aliases} WHERE {{ VALUES ?x {{ 1 }} }} GROUP BY ?x \
             HAVING ({condition}) }} }}"
        );
        let answer = ask(&text);
        println!("{answer}: {aliases} HAVING ({condition})");
        answer
    };
    assert!(!having("(UUID() AS ?u)", "sameTerm(?u, ?u)"));
    assert!(!having("(UUID() AS ?u) (sameTerm(?u, ?u) AS ?d)", "?d"));
    assert!(having("(NOW() AS ?n)", "sameTerm(?n, ?n)"));
    assert!(having(
        "(STR(?x) AS ?s) (CONCAT(?s, ?s) AS ?d)",
        "sameTerm(?d, ?d)"
    ));
}

/// The number of answers to `text`, read with the HAVING extension, asked of an empty store.
fn count(text: &str) -> usize {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let query = nrese_sparql::compat::parse_query(text, None).expect("parsed");
    let snapshot = engine.snapshot();
    match evaluate_query(&snapshot, &query, &QueryOptions::default()).expect("evaluated") {
        QueryResults::Solutions(solutions) => solutions.count(),
        _ => panic!("solutions"),
    }
}

/// Spec: a HAVING reads an alias that calls `BNODE` with a label as the call itself, where
/// the HAVING stands: the same label gives the same blank node within one solution
/// (SPARQL 1.1 §17.4.2.9), so the alias and a call beside it in the HAVING agree, in each
/// group.
#[test]
fn a_having_reads_a_labelled_blank_node_alias_where_it_stands() {
    let groups = count(
        "SELECT ?g (BNODE(\"x\") AS ?b) WHERE { VALUES ?g { 1 2 } } GROUP BY ?g \
         HAVING (sameTerm(?b, BNODE(\"x\")))",
    );
    println!("{groups} groups: sameTerm(?b, BNODE(\"x\"))");
    assert_eq!(groups, 2);
}
