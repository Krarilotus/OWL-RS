//! The upper bound and the data values it invents. U1 has no theory of data values:
//! a data existential over a range that isn't an enumeration derives a Skolem constant, and the
//! heads over values (a data range, an equality or exclusion of values, a data at-most) are
//! dropped. Any of those can fix the invented value to one of the data's literals, or to two,
//! and then U1 lacks a named atom, so it doesn't contain every certain answer. A program that
//! invents a data value therefore says so of itself (`incomplete`): reads are `sound-only`, with
//! the reason, never `complete` (`docs/spec/reasoning-semantics.md`: a complete answer holds every
//! certain one), and EXPLAIN's plan says the same before it runs.
//!
//! Where the invented value is U1's only gap, U1's candidates are still put to the exact
//! engines, and those they prove are returned: a proved row is entailed whatever fixes the value.
//! The read stays `sound-only` (U1 may lack a certain answer). A read U1 adds no candidate to is
//! streamed over L as before; any other gap keeps the read to L.
//!
//! The cases, by hand from the Direct Semantics:
//! - **Smallest.** `p1`'s range is `∃d1.xsd:integer`, `d1 ⊑ d0`, `d0` functional, `a1 d0 1`,
//!   `a0 p1 a1`: `a1`'s `d1`-value is a `d0`-value of `a1`, so 1: `(a1, 1)`.
//! - **Seed 541855242 as kept** (the outside comparison's fresh seed, shrunk): the smallest case
//!   with a key on `d0` over `C2 ∋ a1, a2`, `a2 d0 "+1"` (the integer 1), and a chain: `(a1, 1)`
//!   and, by the key, `(a2, 1)`.
//! - **A singleton range.** `C0 ⊑ ∃d0.xsd:string`, `d0`'s range `{"fixed"}`, `a0 ∈ C0`:
//!   `(a0, "fixed")`.
//! - **Disjoint data properties.** `C0 ⊑ ∃d0.xsd:boolean`, `a0 ∈ C0`, `a0 d1 true`, `d0` and `d1`
//!   disjoint: `a0`'s `d0`-value isn't `true`, so `(a0, false)`.
//! - **Two values of a finite range.** `C0 ⊑ ≥ 2 d0.xsd:boolean`, `a0 ∈ C0`: `(a0, true)` and
//!   `(a0, false)`.
//! - **Three values of a range of two.** `C0 ⊑ (≥ 3 d0.xsd:boolean) ⊔ C1`, `a0 ∈ C0`: the first
//!   disjunct is a contradiction, so `C1(a0)`.
//! - **A key over a fixed value.** The singleton range, `C1 hasKey (d0)`, `a0 ∈ C0, C1`, `a1 ∈ C1,
//!   C2`, `a1 d0 "fixed"`: `a0`'s value is `"fixed"`, so the key makes `a0 = a1` and `a0 ∈ C2`.
//!   Read `?x a C2`: `a0`, `a1`.
//! - **Stays complete:** an existential over an enumeration, `∃d0.{"x", "y"}`, `d0` functional
//!   (its values are the enumeration's, named; none is certain); a functional data property with
//!   no data existential (U1 built off the RL route by an object existential).
//! - **The cost, by design:** the program invents a value whatever fixes it, and nothing
//!   narrower is built. So the seed with `d1(a1, 1)` asserted and no functional property (both
//!   rows by assertion and the key), and the smallest case without the functional property (no
//!   `d1`-value entailed), are `sound-only` too, with the reason.
//!
//! Each case commits through the update path in its two commits, then reads its query as the
//! outside comparison does.

use std::collections::BTreeSet;
use std::time::Duration;

use nrese_store::{CancellationToken, DlConfig, MutationPipeline, SparqlQueryRequest};
use serde_json::Value;

use super::{Status, pipeline_with, run_dl, update};

const F: &str = "http://example.org/fuzz#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const INT: &str = "http://www.w3.org/2001/XMLSchema#integer";
const D1: &str = "SELECT ?v0 ?v1 { ?v0 <http://example.org/fuzz#d1> ?v1 . }";
const D0: &str = "SELECT ?v0 ?v1 { ?v0 <http://example.org/fuzz#d0> ?v1 . }";
const IN_C2: &str = "SELECT ?v0 { ?v0 a <http://example.org/fuzz#C2> . }";
const IN_C1: &str = "SELECT ?v0 { ?v0 a <http://example.org/fuzz#C1> . }";
/// The reason U1 gives where its program invents a data value.
const WHY: &str = "a data value the upper bound invents may be fixed by a data range, an \
    equality or exclusion of data values, a cardinality or a key";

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
/// `C0 ⊑ ∃d0.R` for the data range `R`, and `a0 ∈ C0`.
fn some_d0(range: &str) -> String {
    format!(
        "f:C0 rdfs:subClassOf [ rdf:type owl:Restriction ; owl:onProperty f:d0 ; \
        owl:someValuesFrom {range} ] . f:a0 a f:C0 ."
    )
}
const SINGLETON: &str = "f:d0 rdfs:range [ rdf:type rdfs:Datatype ; owl:oneOf ( \"fixed\" ) ] .";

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

/// `query`'s rows (an IRI by its local name, an integer by its value, another literal by its
/// lexical form) and status.
fn read(dl: &MutationPipeline, query: &str) -> (BTreeSet<Vec<String>>, Status) {
    let (s, mut out) = (dl.store(), Vec::new());
    let prepared = s.prepare_query(&SparqlQueryRequest::all(query.to_owned()));
    let status = run_dl(s, &prepared.expect("the read"), &mut out).expect("the read runs");
    let json: Value = serde_json::from_slice(&out).expect("JSON results");
    let status = status.expect("an owl2-dl read has a status");
    // An ASK's answer as the one row `true` or `false`.
    if let Some(answer) = json["boolean"].as_bool() {
        let answer = if answer { "true" } else { "false" };
        return (rows(&[&[answer]]), status);
    }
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
    let vars = json["head"]["vars"].as_array().cloned().unwrap_or_default();
    let bindings = json["results"]["bindings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let row = |b: &Value| -> Vec<String> {
        vars.iter()
            .map(|v| term(&b[v.as_str().unwrap_or("")]))
            .collect()
    };
    (bindings.iter().map(row).collect(), status)
}

fn rows(of: &[&[&str]]) -> BTreeSet<Vec<String>> {
    of.iter()
        .map(|r| r.iter().map(|x| (*x).to_owned()).collect())
        .collect()
}

/// `query` is `sound-only`, its rows entailed ones (`entailed`), with the reason [`WHY`], which
/// U1's report gives too.
fn says_sound_only(dl: &MutationPipeline, query: &str, entailed: &[&[&str]]) {
    let (got, status) = read(dl, query);
    let reasons = status.reasons();
    assert!(
        !status.is_complete() && status.shared.as_str() == "sound-only",
        "told {} [{}] with {got:?}; {entailed:?} entailed: {reasons:?}",
        status.shared.as_str(),
        status.paths.join("+")
    );
    assert!(got.is_subset(&rows(entailed)), "{got:?}");
    assert!(reasons.iter().any(|r| r.contains(WHY)), "{reasons:?}");
    let bounds = dl.store().dl_bounds();
    let unavailable = bounds.unavailable.clone().unwrap_or_default();
    assert!(unavailable.contains(WHY), "U1's report: {bounds:?}");
}

/// `query` is complete with exactly `entailed`, U1 available.
fn stays_complete(dl: &MutationPipeline, query: &str, entailed: &[&[&str]]) {
    let bounds = dl.store().dl_bounds();
    assert_eq!(bounds.unavailable, None, "{bounds:?}");
    let (got, status) = read(dl, query);
    assert!(
        status.is_complete(),
        "{:?} {:?}",
        status.paths,
        status.reasons()
    );
    assert_eq!(got, rows(entailed), "{:?}", status.paths);
}

fn smallest() -> MutationPipeline {
    committed(
        &[DECLARATIONS, SUB, A0_P1_A1],
        &[RANGE, FUNCTIONAL, A1_VALUE],
    )
}

#[test]
fn the_smallest_case_is_sound_only_for_an_invented_value() {
    says_sound_only(&smallest(), D1, &[&["a1", "1"]]);
}

#[test]
fn seed_541855242_as_kept_is_sound_only_for_an_invented_value() {
    let first = [DECLARATIONS, SUB, CHAIN, A0_P1_A1, A1_P2_A2];
    let dl = committed(&first, &[RANGE, FUNCTIONAL, KEY, A1, A2]);
    says_sound_only(&dl, D1, &[&["a1", "1"], &["a2", "1"]]);
}

#[test]
fn a_value_a_singleton_range_fixes_is_sound_only() {
    let dl = committed(
        &[DECLARATIONS],
        &[some_d0("xsd:string").as_str(), SINGLETON],
    );
    says_sound_only(&dl, D0, &[&["a0", "fixed"]]);
}

#[test]
fn a_value_disjoint_data_properties_fix_is_sound_only() {
    let disjoint = "f:d0 owl:propertyDisjointWith f:d1 . f:a0 f:d1 true .";
    let dl = committed(
        &[DECLARATIONS],
        &[some_d0("xsd:boolean").as_str(), disjoint],
    );
    says_sound_only(&dl, D0, &[&["a0", "false"]]);
}

#[test]
fn two_values_of_a_finite_range_are_sound_only() {
    let at_least = "f:C0 rdfs:subClassOf [ rdf:type owl:Restriction ; owl:onProperty f:d0 ;
        owl:minQualifiedCardinality \"2\"^^xsd:nonNegativeInteger ; owl:onDataRange xsd:boolean ] .
        f:a0 a f:C0 .";
    let dl = committed(&[DECLARATIONS], &[at_least]);
    says_sound_only(&dl, D0, &[&["a0", "true"], &["a0", "false"]]);
}

/// `≥ 3` over a range of two values is a contradiction U1 leaves unchecked, so `C0 ⊑ (≥ 3
/// d0.xsd:boolean) ⊔ C1`, `a0 ∈ C0` entails `C1(a0)`; U1 splits the union, inventing a value in
/// the first disjunct, and the read of `C1` says so.
#[test]
fn three_values_of_a_range_of_two_are_sound_only() {
    let union =
        "f:C0 rdfs:subClassOf [ rdf:type owl:Class ; owl:unionOf ( [ rdf:type owl:Restriction ;
        owl:onProperty f:d0 ; owl:minQualifiedCardinality \"3\"^^xsd:nonNegativeInteger ;
        owl:onDataRange xsd:boolean ] f:C1 ) ] . f:a0 a f:C0 .";
    let dl = committed(&[DECLARATIONS], &[union]);
    says_sound_only(&dl, IN_C1, &[&["a0"]]);
}

#[test]
fn a_key_over_a_fixed_value_is_sound_only() {
    let key = "f:C1 owl:hasKey ( f:d0 ) . f:a0 a f:C1 . f:a1 a f:C1 , f:C2 ; f:d0 \"fixed\" .";
    let dl = committed(
        &[DECLARATIONS],
        &[some_d0("xsd:string").as_str(), SINGLETON, key],
    );
    says_sound_only(&dl, IN_C2, &[&["a0"], &["a1"]]);
}

#[test]
fn the_plan_says_the_upper_bound_is_incomplete_before_it_runs() {
    let dl = smallest();
    let store = dl.store();
    let prepared = store
        .prepare_query(&SparqlQueryRequest::all(D1.to_owned()))
        .expect("prepared");
    let planned = store
        .plan_query(&prepared, &CancellationToken::new())
        .expect("planned");
    let claim = planned.completeness.expect("a status");
    let reasons: Vec<&str> = claim.reasons.iter().map(|r| r.text.as_str()).collect();
    assert!(!claim.complete, "{reasons:?}");
    assert!(reasons.iter().any(|r| r.contains(WHY)), "{reasons:?}");
    assert!(
        !reasons.iter().any(|r| r.contains("has candidates")),
        "{reasons:?}"
    );
}

#[test]
fn an_existential_over_an_enumeration_stays_complete() {
    let enumeration = "[ rdf:type rdfs:Datatype ; owl:oneOf ( \"x\" \"y\" ) ]";
    let dl = committed(
        &[DECLARATIONS],
        &[some_d0(enumeration).as_str(), FUNCTIONAL],
    );
    stays_complete(&dl, D0, &[]);
}

#[test]
fn a_functional_data_property_with_no_data_existential_stays_complete() {
    let first = [DECLARATIONS, SUB, A0_P1_A1];
    let dl = committed(&first, &[OBJECT_RANGE, FUNCTIONAL, A1_VALUE, ASSERTED]);
    stays_complete(&dl, D1, &[&["a1", "1"]]);
}

/// The cost, by design: the program invents a value whatever fixes it, so the seed with its
/// rows asserted and no functional property is `sound-only` too.
#[test]
fn an_asserted_value_beside_an_invented_one_is_sound_only_by_design() {
    let first = [DECLARATIONS, SUB, CHAIN, A0_P1_A1, A1_P2_A2];
    let dl = committed(&first, &[RANGE, KEY, A1, A2, ASSERTED]);
    says_sound_only(&dl, D1, &[&["a1", "1"], &["a2", "1"]]);
}

/// The cost, by design: nothing constrains the invented value, and no `d1`-value is entailed.
#[test]
fn a_data_existential_with_no_constraint_on_its_value_is_sound_only_by_design() {
    let dl = committed(&[DECLARATIONS, SUB, A0_P1_A1], &[RANGE, A1_VALUE]);
    says_sound_only(&dl, D1, &[]);
}

/// A ground `owl:sameAs` read of a name the data holds nowhere leaves before the bounds' paths;
/// it gives the reason too.
#[test]
fn a_ground_same_as_read_gives_the_reason_too() {
    let same = "SELECT * { <http://example.org/fuzz#a1> \
        <http://www.w3.org/2002/07/owl#sameAs> <http://example.org/fuzz#nowhere> . }";
    says_sound_only(&smallest(), same, &[]);
}

/// An invented value no read below touches: `C9 ⊑ ∃d1.xsd:integer`, `a9 ∈ C9`.
const INVENTED: &str = "f:C9 rdf:type owl:Class . f:a9 rdf:type owl:NamedIndividual .
    f:C9 rdfs:subClassOf [ rdf:type owl:Restriction ; owl:onProperty f:d1 ;
    owl:someValuesFrom xsd:integer ] . f:a9 a f:C9 .";

/// `C1` is the disjoint union of itself and `≤0 p1.C1`, so that second class is in `C1` and
/// disjoint from it: empty. So every element has a `p1` link to some `C1`, `a3` too (an unnamed
/// element may stand for the unprojected `?y0`), and `?y2` is `a3`: the ASK holds.
const EVERY_P1: &str = "f:C1 owl:disjointUnionOf ( f:C1 [ rdf:type owl:Restriction ;
    owl:onProperty f:p1 ; owl:maxQualifiedCardinality \"0\"^^xsd:nonNegativeInteger ;
    owl:onClass f:C1 ] ) . f:a3 a f:C1 .";
const EVERY_P1_ASK: &str = "ASK { <http://example.org/fuzz#a3> <http://example.org/fuzz#p1> ?y0 .
    <http://example.org/fuzz#a3> a <http://example.org/fuzz#C1> .
    ?y2 <http://example.org/fuzz#p1> ?y0 }";

/// `C2 ≡ {a0, a1} ⊔ ∃p2.C2`, `a0, a2 ∈ C2`, `a0 p2 a2`, `a1 p2 a2`. If `a2` is `a0`, it has `a0`'s
/// `p2` link; if `a1`, `a1`'s; else it is in `∃p2.C2`. So `a2` has a `p2` link in every model, as
/// `a0` and `a1` (in `C2` by the enumeration) have theirs: `a0`, `a1`, `a2`.
const BY_CASES: &str = "f:C2 owl:equivalentClass [ rdf:type owl:Class ; owl:unionOf (
    [ rdf:type owl:Class ; owl:oneOf ( f:a0 f:a1 ) ]
    [ rdf:type owl:Restriction ; owl:onProperty f:p2 ; owl:someValuesFrom f:C2 ] ) ] .
    f:a0 a f:C2 . f:a2 a f:C2 . f:a0 f:p2 f:a2 . f:a1 f:p2 f:a2 .";
const BY_CASES_READ: &str = "SELECT ?x WHERE { ?x <http://example.org/fuzz#p2> ?y0 .
    ?x a <http://example.org/fuzz#C2> . ?x <http://example.org/fuzz#p2> ?y2 }";

/// `p1`'s inverse is a subproperty of `p2`, so `a2 p1 a2` gives `a2 p2 a2`; `≥0 p0.(∃d0.xsd:integer)`
/// holds of every element, so `∃p2.(≥0 p0.(∃d0.xsd:integer)) ⊑ C0` puts `a2` in `C0`: `a2`.
const INVERSE_SUB: &str = "_:inverse owl:inverseOf f:p1 . _:inverse rdfs:subPropertyOf f:p2 .
    [ rdf:type owl:Restriction ; owl:onProperty f:p2 ; owl:someValuesFrom [
    rdf:type owl:Restriction ; owl:onProperty f:p0 ;
    owl:minQualifiedCardinality \"0\"^^xsd:nonNegativeInteger ; owl:onClass [
    rdf:type owl:Restriction ; owl:onProperty f:d0 ; owl:someValuesFrom xsd:integer ] ] ]
    rdfs:subClassOf f:C0 . f:a2 f:p1 f:a2 .";
const INVERSE_SUB_READ: &str = "SELECT ?x WHERE { ?x a <http://example.org/fuzz#C0> .
    ?x <http://example.org/fuzz#p2> ?y1 }";

/// The invented value in the proof: `a1 p2 a2` and `p2`'s range `∃d0.(xsd:integer ≤ 0)` give
/// `a2` a `d0` value; `d0`'s domain `∃p1.Self` gives `a2 p1 a2`, so `a2 p0 a2` (`p0` is `p1`'s
/// inverse); `a2 ∈ C2`, so `a2 ∈ ∃p0.C2 ⊑ C0`: `a2` for `C0 ⊓ C2`.
const SELF_LINK: &str = "f:p0 owl:inverseOf f:p1 .
    f:p2 rdfs:range [ rdf:type owl:Restriction ; owl:onProperty f:d0 ; owl:someValuesFrom [
    rdf:type rdfs:Datatype ; owl:onDatatype xsd:integer ;
    owl:withRestrictions ( [ xsd:maxInclusive \"0\"^^xsd:integer ] ) ] ] .
    f:d0 rdfs:domain [ rdf:type owl:Restriction ; owl:onProperty f:p1 ; owl:hasSelf true ] .
    [ rdf:type owl:Restriction ; owl:onProperty f:p0 ; owl:someValuesFrom f:C2 ]
    rdfs:subClassOf f:C0 . f:a2 a f:C2 . f:a1 f:p2 f:a2 .";
const SELF_LINK_READ: &str = "SELECT ?x WHERE { ?x a <http://example.org/fuzz#C0> .
    ?x a <http://example.org/fuzz#C2> }";

/// `query`'s rows are exactly `entailed`, `sound-only`, with the reason [`WHY`].
fn proves(dl: &MutationPipeline, query: &str, entailed: &[&[&str]]) -> Status {
    let (got, status) = read(dl, query);
    let reasons = status.reasons();
    assert_eq!(
        got,
        rows(entailed),
        "the rows: {:?} {reasons:?}",
        status.paths
    );
    assert_eq!(
        status.shared.as_str(),
        "sound-only",
        "the word: {reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r.contains(WHY)),
        "the reason: {reasons:?}"
    );
    status
}

#[test]
fn beside_an_invented_value_an_ask_an_unnamed_link_answers_holds() {
    let dl = committed(&[DECLARATIONS], &[INVENTED, EVERY_P1]);
    proves(&dl, EVERY_P1_ASK, &[&["true"]]);
}

#[test]
fn beside_an_invented_value_a_link_proved_by_cases_is_returned() {
    let dl = committed(&[DECLARATIONS], &[INVENTED, BY_CASES]);
    proves(&dl, BY_CASES_READ, &[&["a0"], &["a1"], &["a2"]]);
}

/// A key compares the date `a9` has, which U1 can't read, so U1 may miss an equality and bounds
/// no answer. What it adds is still put to the exact engines: the links by cases are returned,
/// and the read says why it isn't complete.
#[test]
fn beside_a_key_value_the_bound_cant_read_a_link_proved_by_cases_is_returned() {
    let unread = "f:C9 rdf:type owl:Class ; owl:hasKey ( f:d1 ) .
        f:a9 a f:C9 ; f:d1 \"2020-01-01\"^^xsd:date .";
    let dl = committed(&[DECLARATIONS], &[unread, BY_CASES]);
    let (got, status) = read(&dl, BY_CASES_READ);
    let reasons = status.reasons();
    assert_eq!(got, rows(&[&["a0"], &["a1"], &["a2"]]), "{reasons:?}");
    assert_eq!(status.shared.as_str(), "sound-only", "{reasons:?}");
    let why = "a data value the upper bound compares can't be read";
    assert!(reasons.iter().any(|r| r.contains(why)), "{reasons:?}");
}

/// The data domain may hold values outside the datatype map (Direct Semantics §2.2), and `M` here
/// is every datatype of the map, so `¬M` may have some. In each case U1 adds a row that a model
/// with such a value lacks, and none may be returned:
/// - **An invented value.** `C0 ⊑ ∃d1.¬M ⊔ ∃d0.xsd:string`, `d0`'s range is `{"fixed"}`, and `d1`'s
///   domain `C1 ⊔ ∃d0.{"fixed"}`: `a0` has a `d1` value outside `M`, is in `C1` and has no `d0`.
///   Also beside a key value U1 can't read.
/// - **A stored value.** `C2 ⊑ C1 ⊔ ∀d1.¬M`, and `a1`'s `d1` value is a date, which may be outside
///   `M`: then `a1` needn't be in `C1`.
#[test]
fn no_row_is_proved_from_a_value_outside_the_map_being_impossible() {
    let outside = "[ rdf:type rdfs:Datatype ; owl:datatypeComplementOf [ rdf:type rdfs:Datatype ;
        owl:unionOf ( owl:real xsd:float xsd:double rdf:PlainLiteral xsd:boolean xsd:hexBinary
        xsd:base64Binary xsd:anyURI xsd:dateTime rdf:XMLLiteral ) ] ]";
    let invented = format!(
        "{SINGLETON} f:d1 rdfs:domain [ rdf:type owl:Class ; owl:unionOf ( f:C1
        [ rdf:type owl:Restriction ; owl:onProperty f:d0 ; owl:hasValue \"fixed\" ] ) ] .
        f:C0 rdfs:subClassOf [ rdf:type owl:Class ; owl:unionOf (
        [ rdf:type owl:Restriction ; owl:onProperty f:d1 ; owl:someValuesFrom {outside} ]
        [ rdf:type owl:Restriction ; owl:onProperty f:d0 ; owl:someValuesFrom xsd:string ] ) ] .
        f:a0 a f:C0 ."
    );
    let key = "f:d9 rdf:type owl:DatatypeProperty . f:C9 rdf:type owl:Class ; owl:hasKey ( f:d9 ) .
        f:a9 a f:C9 ; f:d9 \"2020-01-01\"^^xsd:date .";
    let stored = format!(
        "f:C2 owl:hasKey ( f:d1 ) ; rdfs:subClassOf [ rdf:type owl:Class ; owl:unionOf ( f:C1
        [ rdf:type owl:Restriction ; owl:onProperty f:d1 ; owl:allValuesFrom {outside} ] ) ] .
        f:a1 a f:C2 ; f:d1 \"2020-01-01\"^^xsd:date ."
    );
    let fixed = format!("SELECT ?v0 {{ ?v0 <{F}d0> \"fixed\" }}");
    let mut wrong = Vec::new();
    for (data, query) in [
        (&[invented.as_str()][..], fixed.as_str()),
        (&[invented.as_str(), key], fixed.as_str()),
        (&[stored.as_str()], IN_C1),
    ] {
        let (got, status) = read(&committed(&[DECLARATIONS], data), query);
        if !got.is_empty() || status.is_complete() {
            wrong.push(format!("{query}: {got:?}, {:?}", status.reasons()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn beside_an_invented_value_a_link_through_an_inverse_subproperty_is_returned() {
    let dl = committed(&[DECLARATIONS], &[INVENTED, INVERSE_SUB]);
    proves(&dl, INVERSE_SUB_READ, &[&["a2"]]);
}

#[test]
fn a_membership_proved_through_the_invented_value_itself_is_returned() {
    let dl = committed(&[DECLARATIONS], &[SELF_LINK]);
    proves(&dl, SELF_LINK_READ, &[&["a2"]]);
}

/// `a0 ∈ C1 ⊔ C2` doesn't make `a0` a `C1`: U1 puts it in both, and the exact engines refute it.
#[test]
fn beside_an_invented_value_a_candidate_not_proved_stays_out() {
    let union = "f:a0 a [ rdf:type owl:Class ; owl:unionOf ( f:C1 f:C2 ) ] .";
    let dl = committed(&[DECLARATIONS], &[INVENTED, union]);
    let status = proves(&dl, IN_C1, &[]);
    let refuted = status.bounds.map(|c| c.refuted);
    let paths = &status.paths;
    assert_eq!(refuted, Some(1), "the candidate a0 decided: {paths:?}");
}

/// What U1 adds nothing to (`p2`: `a1 p2 a2` alone) is streamed over L, no candidate checked.
#[test]
fn beside_an_invented_value_a_read_with_no_candidates_is_streamed_over_the_lower_bound() {
    let dl = committed(&[DECLARATIONS], &[SELF_LINK]);
    let read = "SELECT ?x WHERE { ?x <http://example.org/fuzz#p2> ?y }";
    let status = proves(&dl, read, &[&["a1"]]);
    assert!(status.bounds.is_none(), "no candidate: {:?}", status.paths);
}

/// A non-monotone read and a CONSTRUCT keep to L, as before: no candidate checked.
#[test]
fn beside_an_invented_value_a_non_monotone_read_and_a_construct_keep_to_the_lower_bound() {
    let dl = committed(&[DECLARATIONS], &[SELF_LINK]);
    let not_monotone = "SELECT ?x WHERE { ?x a <http://example.org/fuzz#C2> .
        FILTER NOT EXISTS { ?x a <http://example.org/fuzz#C0> } }";
    let construct = "CONSTRUCT { ?x a <http://example.org/fuzz#C0> } WHERE {
        ?x a <http://example.org/fuzz#C0> . ?x a <http://example.org/fuzz#C2> }";
    for query in [not_monotone, construct] {
        let store = dl.store();
        let prepared = store.prepare_query(&SparqlQueryRequest::all(query.to_owned()));
        let status = run_dl(store, &prepared.expect("the read"), &mut Vec::new());
        let status = status.expect("the read runs").expect("a status");
        let reasons = status.reasons();
        assert!(!status.is_complete(), "the word: {query}: {reasons:?}");
        assert!(
            status.bounds.is_none(),
            "no candidate: {query}: {:?}",
            status.paths
        );
        assert!(reasons.iter().any(|r| r.contains(WHY)), "{reasons:?}");
    }
}

/// `dl.answers = exact` refuses a read that isn't complete, as before, with no candidate listed.
#[test]
fn beside_an_invented_value_exact_answers_are_still_refused() {
    let dl = committed(&[DECLARATIONS], &[SELF_LINK]);
    let mut request = SparqlQueryRequest::all(SELF_LINK_READ.to_owned());
    request.dl_answers = Some(nrese_store::DlAnswers::Exact);
    let prepared = dl.store().prepare_query(&request).expect("the read");
    let refused = run_dl(dl.store(), &prepared, &mut Vec::new());
    assert!(
        matches!(&refused, Err(nrese_store::StoreError::Incomplete(r)) if r.unresolved.is_empty()),
        "refused as incomplete, no candidate listed: {refused:?}"
    );
}

/// Another gap beside the invented value keeps the read to L: no candidate checked. The gap is
/// a property chain of 256 properties, longer than U1's rules take: `p8` 256 times under `p9`,
/// both with no data. The view names only its first gap, so the premise is the count: two.
#[test]
fn beside_another_gap_the_read_keeps_to_the_lower_bound() {
    let chain = format!(
        "f:p8 rdf:type owl:ObjectProperty . f:p9 rdf:type owl:ObjectProperty .
        f:p9 owl:propertyChainAxiom ( {}) .",
        "f:p8 ".repeat(256)
    );
    let dl = committed(&[DECLARATIONS, &chain], &[SELF_LINK]);
    let unavailable = dl.store().dl_bounds().unavailable.unwrap_or_default();
    assert!(
        unavailable.contains("doesn't cover 2 axiom(s)"),
        "the premise, U1's other gap: {unavailable}"
    );
    let (got, status) = read(&dl, SELF_LINK_READ);
    assert!(
        !status.is_complete(),
        "the word: {got:?} {:?}",
        status.reasons()
    );
    assert!(
        status.bounds.is_none(),
        "no candidate: {got:?} {:?}",
        status.paths
    );
}

/// The plan says what the run does: candidates to decide where U1 adds some to what the query
/// reads, none where it adds none, and none where the run keeps to L whatever U1 adds: under
/// `dl.answers = sound` and for a CONSTRUCT.
#[test]
fn beside_an_invented_value_the_plan_tells_of_candidates_where_the_run_has_some() {
    let dl = committed(&[DECLARATIONS], &[SELF_LINK]);
    let store = dl.store();
    let read = "SELECT ?x WHERE { ?x <http://example.org/fuzz#p2> ?y }";
    let construct = "CONSTRUCT { ?x a <http://example.org/fuzz#C0> } WHERE {
        ?x a <http://example.org/fuzz#C0> . ?x a <http://example.org/fuzz#C2> }";
    let sound = Some(nrese_store::DlAnswers::Sound);
    let cases = [
        (SELF_LINK_READ, None, true),
        (read, None, false),
        (SELF_LINK_READ, sound, false),
        (construct, None, false),
    ];
    for (query, mode, candidates) in cases {
        let mut request = SparqlQueryRequest::all(query.to_owned());
        request.dl_answers = mode;
        let prepared = store.prepare_query(&request);
        let planned = store.plan_query(&prepared.expect("prepared"), &CancellationToken::new());
        let claim = planned.expect("planned").completeness.expect("a status");
        let reasons: Vec<&str> = claim.reasons.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            reasons.iter().any(|r| r.contains("has candidates")),
            candidates,
            "the plan: {query} {mode:?}: {reasons:?}"
        );
        assert!(!claim.complete && reasons.iter().any(|r| r.contains(WHY)));
    }
}
