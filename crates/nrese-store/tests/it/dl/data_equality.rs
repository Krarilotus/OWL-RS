//! The upper bound and data values a data equality may fix (D16-1368). U1 has no theory of data
//! values: a data existential derives a Skolem constant, and a head over values (a data
//! equality, a data at-most) is dropped. Where an equality would make that constant one of the
//! data's literals, U1 lacks the data property atom with the literal, so it doesn't contain
//! every certain answer, and must say so: the read is `sound-only`, with the reason, never
//! `complete` (`docs/spec/reasoning-semantics.md`: a complete answer holds every certain one).
//!
//! The cases, by hand from the Direct Semantics:
//! - **Smallest.** `p1`'s range is `∃d1.xsd:integer`, `d1 ⊑ d0`, `d0` functional, `a1 d0 1`,
//!   `a0 p1 a1`: `a1` has some integer `d1`-value, which is a `d0`-value of `a1`, so 1. `(a1, 1)`
//!   is entailed.
//! - **Seed 541855242 as kept** (the outside comparison's fresh seed, shrunk): the smallest case
//!   with a key on `d0` over `C2 ∋ a1, a2`, `a2 d0 "+1"` (the integer 1), and a chain. `(a1, 1)`
//!   and, by the key, `(a2, 1)`.
//! - **Asserted.** The seed with `d1(a1, 1)` asserted and no functional property: both rows by
//!   assertion and the key, no value to fix; it stays complete.
//! - **Controls.** A functional data property with no data existential (U1 built off the RL
//!   route by an object existential); and a data existential with no equality of data values
//!   (the smallest case without the functional property, where no `d1`-value is entailed).
//!   Neither has a value an equality may fix: each stays complete, U1 available.
//!
//! Each case commits through the update path in its two commits, then reads
//! `SELECT ?v0 ?v1 { ?v0 f:d1 ?v1 }` as the outside comparison does.

use std::collections::BTreeSet;
use std::time::Duration;

use nrese_store::{DlConfig, MutationPipeline, SparqlQueryRequest};
use serde_json::Value;

use super::{Status, pipeline_with, run_dl, update};

const F: &str = "http://example.org/fuzz#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const READ: &str = "SELECT ?v0 ?v1 { ?v0 <http://example.org/fuzz#d1> ?v1 . }";
/// The reason U1 gives where a data existential's value meets a dropped equality of data values.
const WHY: &str = "a data existential's value that an equality of data values may fix";

const DECLARATIONS: &str = "f:C0 rdf:type owl:Class . f:C1 rdf:type owl:Class .
    f:C2 rdf:type owl:Class . f:C3 rdf:type owl:Class .
    f:p0 rdf:type owl:ObjectProperty . f:p1 rdf:type owl:ObjectProperty .
    f:p2 rdf:type owl:ObjectProperty . f:p3 rdf:type owl:ObjectProperty .
    f:d0 rdf:type owl:DatatypeProperty . f:d1 rdf:type owl:DatatypeProperty .
    f:a0 rdf:type owl:NamedIndividual . f:a1 rdf:type owl:NamedIndividual .
    f:a2 rdf:type owl:NamedIndividual . f:a3 rdf:type owl:NamedIndividual .";
const RANGE: &str = "_:w106 rdf:type owl:Restriction . _:w106 owl:onProperty f:d1 .
    _:w106 owl:someValuesFrom xsd:integer . f:p1 rdfs:range _:w106 .";
/// An object existential in the same place: off the RL route, no data existential.
const OBJECT_RANGE: &str = "_:w7 rdf:type owl:Restriction . _:w7 owl:onProperty f:p2 .
    _:w7 owl:someValuesFrom f:C0 . f:p1 rdfs:range _:w7 .";
const FUNCTIONAL: &str = "f:d0 rdf:type owl:FunctionalProperty .";
const KEY: &str = "f:C2 owl:hasKey ( f:d0 ) .";
const A1: &str = "f:a1 a f:C2 ; f:d0 \"1\"^^xsd:integer .";
const A2: &str = "f:a2 a f:C2 ; f:d0 \"+1\"^^xsd:integer .";
const A1_VALUE: &str = "f:a1 f:d0 \"1\"^^xsd:integer .";
const SUB: &str = "f:d1 rdfs:subPropertyOf f:d0 .";
const CHAIN: &str = "f:p3 owl:propertyChainAxiom ( f:p1 f:p2 ) .";
const A0_P1_A1: &str = "f:a0 f:p1 f:a1 .";
const A1_P2_A2: &str = "f:a1 f:p2 f:a2 .";
const ASSERTED: &str = "f:a1 f:d1 \"1\"^^xsd:integer .";

/// The store after `first` and then `second` (each a list of Turtle groups, one commit), with
/// the outside comparison's DL configuration.
fn committed(first: &[&str], second: &[&str]) -> MutationPipeline {
    let dl = pipeline_with(DlConfig {
        timeout: Some(Duration::from_secs(5)),
        max_nodes: Some(100_000),
        max_branch_points: Some(100_000),
        ..DlConfig::default()
    });
    for groups in [first, second] {
        let groups = groups.join(" ");
        let write = format!("PREFIX f: <{F}> PREFIX rdf: <{RDF}> INSERT DATA {{ {groups} }}");
        update(&dl, &write).unwrap_or_else(|e| panic!("a commit is refused: {e}"));
    }
    dl
}

/// [`READ`]'s rows (an IRI by its local name, an integer by its value) and status.
fn read(dl: &MutationPipeline) -> (BTreeSet<(String, String)>, Status) {
    let (s, mut out) = (dl.store(), Vec::new());
    let prepared = s.prepare_query(&SparqlQueryRequest::all(READ.to_owned()));
    let status = run_dl(s, &prepared.expect("the read"), &mut out).expect("the read runs");
    let json: Value = serde_json::from_slice(&out).expect("JSON results");
    let term = |x: &Value| {
        let value = x["value"].as_str().unwrap_or("");
        match x["datatype"] == INT {
            true => value
                .trim()
                .parse::<i128>()
                .map_or(value.to_owned(), |n| n.to_string()),
            false => value.strip_prefix(F).unwrap_or(value).to_owned(),
        }
    };
    let bindings = json["results"]["bindings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let rows = bindings
        .iter()
        .map(|b| (term(&b["v0"]), term(&b["v1"])))
        .collect();
    (rows, status.expect("an owl2-dl read has a status"))
}

fn rows(of: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    of.iter()
        .map(|(x, n)| ((*x).to_owned(), (*n).to_owned()))
        .collect()
}

/// U1 says it doesn't bound the answers, for [`WHY`]; the read is `sound-only` with that
/// reason, and whatever rows it gives are entailed ones (`entailed`).
fn says_sound_only(dl: &MutationPipeline, entailed: &[(&str, &str)]) {
    let bounds = dl.store().dl_bounds();
    let unavailable = bounds.unavailable.clone().unwrap_or_default();
    assert!(
        unavailable.contains(WHY),
        "U1 says why it bounds nothing: {bounds:?}"
    );
    let (got, status) = read(dl);
    let reasons = status.reasons();
    assert!(
        !status.is_complete() && status.shared.as_str() == "sound-only",
        "told {} [{}] with {got:?}; {entailed:?} entailed: {reasons:?}",
        status.shared.as_str(),
        status.paths.join("+")
    );
    assert!(reasons.iter().any(|r| r.contains(WHY)), "{reasons:?}");
    assert!(got.is_subset(&rows(entailed)), "{got:?}");
}

/// The read is complete with exactly `entailed`, U1 available.
fn stays_complete(dl: &MutationPipeline, entailed: &[(&str, &str)]) -> Status {
    let bounds = dl.store().dl_bounds();
    assert_eq!(bounds.unavailable, None, "{bounds:?}");
    let (got, status) = read(dl);
    assert!(
        status.is_complete(),
        "{:?} {:?}",
        status.paths,
        status.reasons()
    );
    assert_eq!(got, rows(entailed), "{:?}", status.paths);
    status
}

#[test]
fn the_smallest_case_is_sound_only_for_a_value_an_equality_may_fix() {
    let dl = committed(
        &[DECLARATIONS, SUB, A0_P1_A1],
        &[RANGE, FUNCTIONAL, A1_VALUE],
    );
    says_sound_only(&dl, &[("a1", "1")]);
}

#[test]
fn seed_541855242_as_kept_is_sound_only_for_a_value_an_equality_may_fix() {
    let first = [DECLARATIONS, SUB, CHAIN, A0_P1_A1, A1_P2_A2];
    let dl = committed(&first, &[RANGE, FUNCTIONAL, KEY, A1, A2]);
    says_sound_only(&dl, &[("a1", "1"), ("a2", "1")]);
}

#[test]
fn an_asserted_value_with_no_functional_property_stays_complete() {
    let first = [DECLARATIONS, SUB, CHAIN, A0_P1_A1, A1_P2_A2];
    let dl = committed(&first, &[RANGE, KEY, A1, A2, ASSERTED]);
    let status = stays_complete(&dl, &[("a1", "1"), ("a2", "1")]);
    assert_eq!(status.paths, ["exact-ground-entailment"]);
}

#[test]
fn a_functional_data_property_with_no_data_existential_stays_complete() {
    let first = [DECLARATIONS, SUB, A0_P1_A1];
    let dl = committed(&first, &[OBJECT_RANGE, FUNCTIONAL, A1_VALUE, ASSERTED]);
    stays_complete(&dl, &[("a1", "1")]);
}

#[test]
fn a_data_existential_with_no_equality_of_data_values_stays_complete() {
    let dl = committed(&[DECLARATIONS, SUB, A0_P1_A1], &[RANGE, A1_VALUE]);
    stays_complete(&dl, &[]);
}
