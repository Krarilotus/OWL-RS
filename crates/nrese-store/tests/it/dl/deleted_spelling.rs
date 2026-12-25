//! A deleted statement on a value a functional data property holds in two spellings.
//!
//! The spec (`docs/spec/reasoning-semantics.md`): an answer not told `unsound` holds only
//! entailed rows. `d1` is functional and `a1` has the `d1` values `"1"` and `"+1"`, one integer
//! in two spellings; `a3 d0 1` is inserted and then deleted. After the delete `d0` occurs in no
//! axiom but its declaration, so a model of the rest with `d0` read as empty is a model: no `d0`
//! row is entailed, in either spelling.

use std::collections::BTreeSet;
use std::time::Duration;

use nrese_store::{DlConfig, SparqlQueryRequest};
use serde_json::Value;

use super::{pipeline_with, run_dl, update};

const DATA: &str = "PREFIX f: <http://example.org/fuzz#> INSERT DATA {
    f:d0 a owl:DatatypeProperty . f:d1 a owl:DatatypeProperty , owl:FunctionalProperty .
    f:a1 a owl:NamedIndividual ; f:d1 \"1\"^^xsd:integer , \"+1\"^^xsd:integer .
    f:a3 a owl:NamedIndividual ; f:d0 \"1\"^^xsd:integer . }";
const DELETE: &str =
    "PREFIX f: <http://example.org/fuzz#> DELETE DATA { f:a3 f:d0 \"1\"^^xsd:integer . }";
const READS: [&str; 2] = [
    "SELECT ?s ?p ?o FROM <http://www.ontotext.com/implicit> { ?s ?p ?o }",
    "SELECT ?s ?o { ?s <http://example.org/fuzz#d0> ?o }",
];

#[test]
#[ignore = "known open fault, run by the nightly tier: scripts/lib/known-faults.tsv"]
fn a_deleted_value_leaves_no_copy_under_another_spelling() {
    let dl = pipeline_with(DlConfig {
        timeout: Some(Duration::from_secs(5)),
        ..DlConfig::default()
    });
    update(&dl, DATA).expect("the insert");
    update(&dl, DELETE).expect("the delete");
    let mut wrong = Vec::new();
    for read in READS {
        let (s, mut out) = (dl.store(), Vec::new());
        let prepared = s.prepare_query(&SparqlQueryRequest::all(read.to_owned()));
        let status = run_dl(s, &prepared.expect("the read"), &mut out).expect("it runs");
        let label = status.map_or("none".into(), |s| s.shared.as_str().to_owned());
        let json: Value = serde_json::from_slice(&out).expect("JSON results");
        let bindings = json["results"]["bindings"].as_array().into_iter().flatten();
        let d0 = |b: &&Value| b["p"].is_null() || b["p"]["value"] == "http://example.org/fuzz#d0";
        let rows: BTreeSet<String> = bindings
            .filter(d0)
            .map(|b| format!("{} {}", b["s"]["value"], b["o"]["value"]))
            .collect();
        if label != "unsound" && !rows.is_empty() {
            wrong.push(format!("{read}: {label} {rows:?}"));
        }
    }
    assert!(wrong.is_empty(), "d0 rows after the delete: {wrong:#?}");
}
