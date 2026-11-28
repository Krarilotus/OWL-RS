use super::witness::{DataAssertion, OwlValues};
use super::*;
use crate::{StoreConfig, StoreService};
use nrese_rdf::{Literal, NamedNode, NamedNodeRef};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_xsd::owl::Datatype;

const PREFIXES: &str = "
    @prefix : <http://example.com/> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .";

fn dataset(batches: impl IntoIterator<Item = impl AsRef<str>>) -> Snapshot {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    for batch in batches {
        let mut tx = store.engine().transaction();
        for quad in RdfParser::from_format(RdfFormat::Turtle)
            .for_reader(format!("{PREFIXES} {}", batch.as_ref()).as_bytes())
        {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
    }
    store.engine().snapshot()
}

fn assess(assertions: &str) -> QlAssessment {
    decide(
        &dataset([assertions]),
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &BTreeSet::new(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap()
}

fn verify(
    name: &str,
    assessment: &QlAssessment,
    verdict: Verdict,
    cause: Option<Cause>,
    failures: &mut Vec<String>,
) {
    let certified = assessment.certificate.as_ref().is_some_and(|cert| {
        !cert.keys.is_empty()
            && cert.keys.is_subset(&assessment.keys)
            && !cert.statements.is_empty()
    });
    let matched = assessment.verdict == verdict
        && (verdict == Verdict::Inconsistent) == certified
        && cause.is_none_or(|cause| assessment.omissions.causes.contains(&cause));
    println!("{name}\t{verdict:?}\t{:?}\t{matched}", assessment.verdict);
    if !matched {
        failures.push(format!(
            "{name}: expected {verdict:?} {cause:?}, got {:?} {:?}, certified={certified}",
            assessment.verdict, assessment.omissions
        ));
    }
}

/// The acceptance cases are assessed at their final asserted snapshot, including
/// inputs whose schema and facts arrived in separate writes.
#[test]
fn decides_acceptance_cases_and_controls() {
    use Cause::*;
    use Verdict::*;
    let mut failures = Vec::new();
    for line in include_str!("acceptance.tsv").lines() {
        let mut row = line.split('\t');
        let name = row.next().unwrap();
        let (verdict, cause) = match row.next().unwrap() {
            "C" => (Consistent, None),
            "I" => (Inconsistent, None),
            "N" => (Undecided, Some(OmittedNegative)),
            "P" => (Undecided, Some(OmittedPositive)),
            value => panic!("invalid expected outcome {value}"),
        };
        let snapshot = dataset(row);
        let result = decide(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        verify(name, &result, verdict, cause, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// For each witness fixture, admission and the kernel must agree on whether
/// the asserted snapshot establishes a contradiction or leaves a named omission.
#[test]
fn decides_fixed_witnesses() {
    use Cause::*;
    use Verdict::*;
    let mut failures = Vec::new();
    for line in include_str!("witnesses.tsv").lines() {
        let mut row = line.splitn(4, '\t');
        let name = row.next().unwrap();
        let verdict = match row.next().unwrap() {
            "Consistent" => Consistent,
            "Inconsistent" => Inconsistent,
            "Undecided" => Undecided,
            value => panic!("invalid expected verdict {value}"),
        };
        let cause = match row.next().unwrap() {
            "-" => None,
            "GlobalRestriction" => Some(GlobalRestriction),
            "OmittedPositive" => Some(OmittedPositive),
            "OmittedNegative" => Some(OmittedNegative),
            "Unsupported" => Some(Unsupported),
            "UnknownDatatype" => Some(UnknownDatatype),
            value => panic!("invalid expected cause {value}"),
        };
        verify(
            name,
            &assess(row.next().unwrap()),
            verdict,
            cause,
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

struct ValueWithMissingRead {
    term: Term,
    missing_membership: Option<Datatype>,
    missing_identity: bool,
}

impl Evidence for ValueWithMissingRead {
    fn member(&self, fact: &DataAssertion, expected: Datatype) -> Option<bool> {
        if fact.term == self.term && self.missing_membership == Some(expected) {
            return None;
        }
        OwlValues.member(fact, expected)
    }

    fn identical(&self, left: &DataAssertion, right: &DataAssertion) -> Option<bool> {
        if self.missing_identity && [left.term, right.term].contains(&self.term) {
            return None;
        }
        OwlValues.identical(left, right)
    }
}

const DATA_PROPERTIES: &str = "
    :p a owl:DatatypeProperty .
    :q a owl:DatatypeProperty .
    :a a owl:NamedIndividual .";
const DATA_DISJOINT: &str = ":p owl:propertyDisjointWith :q .";
const SAME_NUMBER: &str = r#":a :p "1.0"^^xsd:decimal ; :q "01"^^xsd:integer ."#;

/// Equality and range membership use separate evidence. A missing reading
/// prevents the dependent check while an independent clash still has a certificate.
#[test]
fn keeps_known_evidence_when_another_value_read_is_unavailable() {
    use Verdict::*;
    let integer =
        r#":a :p "1234567890123456789012345678901234567890"^^xsd:integer ; :q "1"^^xsd:integer ."#;
    let decimal = r#":a :p "0.1234567890123456789012345678901234567891"^^xsd:decimal ; :q "0.5"^^xsd:decimal ."#;
    let different_numbers = r#":a :p "2"^^xsd:integer ; :q "1"^^xsd:integer ."#;
    let int = ":p rdfs:range xsd:integer .";
    let string = ":p rdfs:range xsd:string .";
    let mut failures = Vec::new();
    for (name, extra, facts, lexical, datatype, missing_membership, verdict) in [
        (
            "known integer conflicts with string range while identity is unknown",
            [DATA_DISJOINT, string],
            integer,
            "1234567890123456789012345678901234567890",
            Datatype::Integer,
            None,
            Inconsistent,
        ),
        (
            "integer identity is unknown without the range",
            [DATA_DISJOINT, ""],
            integer,
            "1234567890123456789012345678901234567890",
            Datatype::Integer,
            None,
            Undecided,
        ),
        (
            "decimal outside integer range with identity unknown",
            [DATA_DISJOINT, int],
            decimal,
            "0.1234567890123456789012345678901234567891",
            Datatype::Decimal,
            None,
            Inconsistent,
        ),
        (
            "decimal identity is unknown without the range",
            [DATA_DISJOINT, ""],
            decimal,
            "0.1234567890123456789012345678901234567891",
            Datatype::Decimal,
            None,
            Undecided,
        ),
        (
            "equal values clash despite missing membership",
            [DATA_DISJOINT, int],
            SAME_NUMBER,
            "1.0",
            Datatype::Decimal,
            Some(Datatype::Integer),
            Inconsistent,
        ),
        (
            "missing membership without the disjoint properties",
            ["", int],
            SAME_NUMBER,
            "1.0",
            Datatype::Decimal,
            Some(Datatype::Integer),
            Undecided,
        ),
        (
            "identity reading unavailable for distinct short integers",
            [DATA_DISJOINT, ""],
            different_numbers,
            "2",
            Datatype::Integer,
            None,
            Undecided,
        ),
        (
            "known short integer outside string range despite missing identity",
            [DATA_DISJOINT, string],
            different_numbers,
            "2",
            Datatype::Integer,
            None,
            Inconsistent,
        ),
    ] {
        let snapshot = dataset([[DATA_PROPERTIES, extra[0], extra[1], facts].join("\n")]);
        let literal = Literal::new_typed_literal(lexical, NamedNode::new_unchecked(datatype.iri()));
        let term = snapshot.lookup(literal.as_ref().into()).unwrap().raw();
        let evidence = ValueWithMissingRead {
            term,
            missing_membership,
            missing_identity: missing_membership.is_none(),
        };
        let result = decide_with_evidence(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
            &evidence,
        )
        .unwrap();
        verify(
            name,
            &result,
            verdict,
            (verdict == Undecided).then_some(Cause::Unsupported),
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn removing_one_disjoint_property_assertion_repairs_equal_values() {
    let schema = format!("{DATA_PROPERTIES} {DATA_DISJOINT}");
    assert_eq!(
        assess(&format!("{schema} {SAME_NUMBER}")).verdict,
        Verdict::Inconsistent
    );
    assert_eq!(
        assess(&format!(r#"{schema} :a :p "1.0"^^xsd:decimal ."#)).verdict,
        Verdict::Consistent
    );
}

#[test]
fn a_custom_program_withholds_a_positive_verdict_on_either_input_shape() {
    let tbox = ":A a owl:Class .";
    let abox = ":a a owl:NamedIndividual, :A .";
    for batches in [
        vec![format!("{tbox} {abox}")],
        vec![tbox.to_owned(), abox.to_owned()],
    ] {
        let snapshot = dataset(&batches);
        let result = decide(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: true,
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(result.verdict, Verdict::Undecided);
        assert_eq!(result.omissions.causes, [Cause::CustomRules].into());
    }
}

#[test]
fn a_second_empty_class_or_disjoint_pair_has_its_own_key() {
    let unary = "
        :A a owl:Class ; rdfs:subClassOf owl:Nothing .
        :B a owl:Class ; rdfs:subClassOf owl:Nothing .
        :a a owl:NamedIndividual, :A .";
    let binary = "
        :r a owl:ObjectProperty ; owl:propertyDisjointWith :s .
        :s a owl:ObjectProperty .
        :t a owl:ObjectProperty ; owl:propertyDisjointWith :u .
        :u a owl:ObjectProperty .
        :p a owl:ObjectProperty ; rdfs:subPropertyOf :r, :s .
        :q a owl:ObjectProperty ; rdfs:subPropertyOf :t, :u .
        :a a owl:NamedIndividual ; :p :b . :b a owl:NamedIndividual .";
    for (base, extra, arity) in [(unary, ":a a :B .", 1), (binary, ":a :q :b .", 2)] {
        let before = assess(base);
        let after = assess(&format!("{base} {extra}"));
        assert_eq!(before.verdict, Verdict::Inconsistent);
        assert_eq!(after.verdict, Verdict::Inconsistent);
        assert!(before.keys.is_subset(&after.keys));
        assert_eq!(
            after
                .keys
                .difference(&before.keys)
                .filter(|key| key.individuals.len() == arity)
                .count(),
            1
        );
    }
}

#[test]
fn an_empty_datatype_requirement_preserves_the_other_ranges_key() {
    let base = "
        :d a owl:DatatypeProperty ;
            rdfs:domain [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:decimal ] .
        :A a owl:Class ;
            rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:string ] .
        :a a owl:NamedIndividual, :A .";
    let string = ":d rdfs:range xsd:string .";
    let integer = ":d rdfs:range xsd:integer .";
    assert_eq!(assess(base).verdict, Verdict::Consistent);
    let with_both = assess(&format!("{base} {string} {integer}"));
    let with_string = assess(&format!("{base} {string}"));
    let with_integer = assess(&format!("{base} {integer}"));
    for reduced in [&with_string, &with_integer] {
        assert_eq!(reduced.verdict, Verdict::Inconsistent);
        assert!(!reduced.keys.is_empty());
        assert!(reduced.keys.is_subset(&with_both.keys));
    }
    assert!(with_string.keys.is_disjoint(&with_integer.keys));
}

#[test]
fn a_local_contradiction_certifies_beside_an_unresolved_import() {
    let snapshot = dataset(["
        :o a owl:Ontology ; owl:imports :missing .
        :a a owl:NamedIndividual, owl:Nothing ."]);
    let missing = snapshot
        .lookup(NamedNodeRef::new_unchecked("http://example.com/missing").into())
        .unwrap();
    let result = decide(
        &snapshot,
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &[missing].into(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap();
    assert_eq!(result.verdict, Verdict::Inconsistent);
    assert_eq!(result.unresolved, [missing].into());
    assert!(result.certificate.is_some());
}

#[test]
fn cancelled_or_budget_refused_assessment_returns_a_resource_error() {
    let snapshot = dataset([":A a owl:Class ."]);
    let budget = Budget::unlimited();
    let empty = BTreeSet::new();
    let binding = Binding {
        budget: &budget,
        unresolved: &empty,
        custom_rules: false,
    };
    assert!(matches!(
        decide(&snapshot, binding, &|| true),
        Err(StoreError::MaterialisationCancelled)
    ));
    let budget = Budget::new(0);
    let binding = Binding {
        budget: &budget,
        unresolved: &empty,
        custom_rules: false,
    };
    assert!(
        decide(&snapshot, binding, &|| false)
            .unwrap_err()
            .memory_refusal()
            .is_some()
    );
}
