//! Four cases for an OWL 2 QL consistency check, through the product route: each case is one
//! commit into a store under `owl2-ql`, as a user's update would make it, under each QL
//! consistency setting. Each run prints what the store said: the commit's outcome, the
//! store's consistency, and the status `ASK { ?s ?p ?o }` gets. Each test holds the case to
//! its verdict under the OWL 2 Direct Semantics: a satisfiable case is accepted and not
//! called inconsistent; an unsatisfiable one is not accepted as consistent (it may be refused,
//! or accepted without a verdict).
//!
//! Sources, cited per case: OWL 2 Direct Semantics (Second Edition,
//! <https://www.w3.org/TR/owl2-direct-semantics/>), OWL 2 Structural Specification
//! (<https://www.w3.org/TR/owl2-syntax/>) and OWL 2 Profiles
//! (<https://www.w3.org/TR/owl2-profiles/>).

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    MutationPipeline, QlConsistency, ReadScope, SparqlQueryRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://e/> \
                        PREFIX owl: <http://www.w3.org/2002/07/owl#> \
                        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
                        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

/// The QL consistency settings, by name.
fn settings() -> Vec<(&'static str, StoreConfig)> {
    vec![
        ("off (default)", StoreConfig::in_memory()),
        (
            "on",
            StoreConfig::in_memory().with_ql_consistency(QlConsistency::On),
        ),
    ]
}

/// What the store said of one commit, and whether it accepted the commit, called the store
/// inconsistent, or claimed a consistent store.
struct Said {
    text: String,
    accepted: bool,
    inconsistent: bool,
    consistent: bool,
}

fn commit(config: StoreConfig, data: &str) -> Said {
    let store = Arc::new(StoreService::new(config).unwrap());
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Ql,
        ))),
    );
    let mut text = String::new();
    let accepted = match pipeline.execute_update_str(&format!("{PREFIXES}INSERT DATA {{ {data} }}"))
    {
        Ok(report) => {
            text += &format!(
                "commit: applied = {}, revision {}\n",
                report.applied, report.revision
            );
            report.applied
        }
        Err(error) => {
            text += &format!("commit: refused: {error}\n  detail: {error:?}\n");
            false
        }
    };
    if let Some(run) = pipeline.last_reasoning_run() {
        text += &format!(
            "last run: status {:?}, violations {}, primary reject {:?}\n",
            run.status, run.consistency_violations, run.primary_reject
        );
    }
    let consistency = store.consistency();
    text += &format!(
        "store: consistency {} ({consistency:?}), quarantined {}\n",
        consistency.as_str(),
        store.is_quarantined()
    );
    let mut claimed_consistent = false;
    match store.execute_query(&SparqlQueryRequest::new(
        format!("{PREFIXES}ASK {{ ?s ?p ?o }}"),
        ReadScope::All,
    )) {
        Ok(result) => {
            text += &format!("ASK: {}\n", String::from_utf8_lossy(&result.payload));
            match &result.completeness {
                Some(claim) => {
                    let header = claim.header();
                    claimed_consistent = header.starts_with("complete");
                    text += &format!("ASK status: {header}\n");
                }
                None => text += "ASK status: none\n",
            }
        }
        Err(error) => text += &format!("ASK refused: {error:?}\n"),
    }
    Said {
        text,
        accepted,
        inconsistent: consistency.as_str() == "inconsistent",
        consistent: consistency.as_str() == "consistent" || claimed_consistent,
    }
}

/// Runs `data` under each setting, prints what the store said, and returns the settings
/// where it broke the case's verdict (`satisfiable` or not).
fn run(case: &str, data: &str, satisfiable: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    for (setting, config) in settings() {
        let said = commit(config, data);
        let right = if satisfiable {
            said.accepted && !said.inconsistent
        } else {
            !(said.accepted && said.consistent)
        };
        eprintln!(
            "=== {case}; setting {setting}; expected {}\n--- data: {data}\n{}OUTCOME {case} | {setting} | {}",
            if satisfiable {
                "satisfiable"
            } else {
                "unsatisfiable"
            },
            said.text,
            if right { "right" } else { "wrong" }
        );
        if !right {
            wrong.push(format!("{case}, setting {setting}"));
        }
    }
    wrong
}

/// Spec: unsatisfiable. The inverse of `owl:topObjectProperty` is the universal relation on
/// a nonempty domain, which no interpretation makes asymmetric. Source: Direct Semantics
/// §2.2 (the top object property is ΔI × ΔI; `ObjectInverseOf`) and Table 5
/// (`AsymmetricObjectProperty`); Structural Specification §11.1 admits the axiom, the
/// inverse having no other property below it.
#[test]
fn case_1a_asymmetric_inverse_of_top_is_unsatisfiable() {
    let wrong = run(
        "1a AsymmetricObjectProperty(ObjectInverseOf(owl:topObjectProperty))",
        "[ owl:inverseOf owl:topObjectProperty ] a owl:AsymmetricProperty .",
        false,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: satisfiable. The inverse of `owl:bottomObjectProperty` is empty, so asymmetric.
/// Source: Direct Semantics §2.2 (the bottom object property is empty) and Table 5.
#[test]
fn case_1b_asymmetric_inverse_of_bottom_is_satisfiable() {
    let wrong = run(
        "1b AsymmetricObjectProperty(ObjectInverseOf(owl:bottomObjectProperty))",
        "[ owl:inverseOf owl:bottomObjectProperty ] a owl:AsymmetricProperty .",
        true,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: satisfiable. An inclusion into `owl:topDataProperty` holds in every interpretation.
/// Source: Direct Semantics §2.2 (the top data property is ΔI × ΔD) and Table 6
/// (`SubDataPropertyOf`); Structural Specification §11.2.
#[test]
fn case_2_subproperty_of_top_data_property_is_satisfiable() {
    let wrong = run(
        "2 SubDataPropertyOf(:p owl:topDataProperty) with :a :p 1",
        ":p a owl:DatatypeProperty ; rdfs:subPropertyOf owl:topDataProperty . \
         :a :p \"1\"^^xsd:integer .",
        true,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: satisfiable under disjoint data properties. Two `xsd:dateTime` literals for one
/// instant at different timezone offsets compare equal but are distinct data values.
/// Source: Structural Specification §4.7 (time instants: equality and identity differ) and
/// Direct Semantics Table 6 (`DisjointDataProperties`).
#[test]
fn case_3a_one_instant_at_two_offsets_is_satisfiable_under_disjoint_properties() {
    let wrong = run(
        "3a DisjointDataProperties(:p :q), one instant at two offsets",
        ":p a owl:DatatypeProperty ; owl:propertyDisjointWith :q . :q a owl:DatatypeProperty . \
         :a :p \"2000-01-01T10:00:00+01:00\"^^xsd:dateTime ; \
         :q \"2000-01-01T09:00:00Z\"^^xsd:dateTime .",
        true,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: unsatisfiable under disjoint data properties. `"01"^^xsd:integer` and
/// `"1.0"^^xsd:decimal` are one data value. Source: Structural Specification §4.1 (the
/// numeric datatypes' value spaces nest in `owl:real`) and Direct Semantics Table 6
/// (`DisjointDataProperties`).
#[test]
fn case_3b_one_number_in_two_datatypes_is_unsatisfiable_under_disjoint_properties() {
    let wrong = run(
        "3b DisjointDataProperties(:p :q), 01 integer against 1.0 decimal",
        ":p a owl:DatatypeProperty ; owl:propertyDisjointWith :q . :q a owl:DatatypeProperty . \
         :a :p \"01\"^^xsd:integer ; :q \"1.0\"^^xsd:decimal .",
        false,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: unsatisfiable. The domain forces an integer `:q` value at `:a`; an integer is a
/// decimal, and the last axiom forbids a decimal `:q` value. Source: OWL 2 Profiles §3.2.3
/// to §3.2.5 (QL's data property domain and its qualified existential), Direct Semantics
/// Tables 4 to 6.
#[test]
fn case_4_a_qualified_data_domain_is_unsatisfiable() {
    let wrong = run(
        "4 DataPropertyDomain(:p DataSomeValuesFrom(:q xsd:integer)), \
         DataSomeValuesFrom(:q xsd:decimal) SubClassOf owl:Nothing",
        ":p a owl:DatatypeProperty . :q a owl:DatatypeProperty . \
         :p rdfs:domain [ a owl:Restriction ; owl:onProperty :q ; owl:someValuesFrom xsd:integer ] . \
         [ a owl:Restriction ; owl:onProperty :q ; owl:someValuesFrom xsd:decimal ] \
         rdfs:subClassOf owl:Nothing . \
         :a :p \"s\"^^xsd:string .",
        false,
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}
