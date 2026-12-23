//! Data values that must differ, in sets of texts that mention more patterns together than one
//! set holds (12). A class whose members have a `p` value of seven patterns and a `q` value of six
//! others, `p` and `q` disjoint, is satisfiable: "a" and "h". Its schema must read as the same
//! schema of two and two patterns does, whichever way it came into the store.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    DlConfig, DlConsistency, MutationPipeline, ReadScope, StoreConfig, StoreService,
};

use super::insert;
use super::queries::query;

const ORDINARY: &str = ":Person a owl:Class ; rdfs:subClassOf :Agent . :Agent a owl:Class . \
     :n a owl:NamedIndividual , :Person .";
const MEMBER: &str = ":x a owl:NamedIndividual , :C .";

/// `:C`, whose members have a `:p` value among the letters `p` and a `:q` value among `q`.
fn schema(p: &str, q: &str) -> String {
    let some = |property: &str, letters: &str| {
        let one = |letter| {
            format!(
                "[ a rdfs:Datatype ; owl:onDatatype xsd:string ; \
                 owl:withRestrictions ( [ xsd:pattern \"{letter}\" ] ) ]"
            )
        };
        let each: String = letters.chars().map(one).collect();
        format!(
            "[ a owl:Restriction ; owl:onProperty {property} ; \
             owl:someValuesFrom [ a rdfs:Datatype ; owl:unionOf ( {each} ) ] ]"
        )
    };
    format!(
        ":p a owl:DatatypeProperty . :q a owl:DatatypeProperty ; owl:propertyDisjointWith :p . \
         :C a owl:Class ; rdfs:subClassOf {} , {} .",
        some(":p", p),
        some(":q", q)
    )
}

/// The store in `dir` under `mode`, its inferences brought up to date as a server's start does.
fn open(dir: &Path, mode: ReasoningMode, consistency: DlConsistency) -> MutationPipeline {
    let store = StoreService::new(StoreConfig {
        dl: DlConfig {
            consistency,
            ..DlConfig::default()
        },
        ..StoreConfig::on_disk(dir)
    });
    let config = ReasonerConfig::for_mode(mode);
    let program = config.materialised_program().expect("the mode's rules");
    let reasoner = Arc::new(ReasonerService::new(config));
    let dl = MutationPipeline::new(Arc::new(store.expect("store")), reasoner);
    if !dl.store().reasoning_is_current(&program) {
        dl.store().rematerialise(program).expect("rebuilt");
    }
    dl
}

/// What the store answers, its rows held against those the ontology entails: a read of a class
/// the schema doesn't touch, a read of `:C`, the classification and the realisation. Returned:
/// how complete each is told, with the reasons.
fn told(dl: &MutationPipeline) -> [String; 4] {
    let read = |class: &str, rows: &[&str]| {
        let (found, status) = query(dl, &format!("SELECT ?x {{ ?x a {class} }}"));
        assert_eq!(found, rows, "the members of {class}");
        format!("{:?}", status.shared)
    };
    let iri = |name: &str| format!("http://example.com/{name}");
    let classes = dl.store().classify(&ReadScope::All).expect("classified");
    assert_eq!(classes.subsumptions, [(iri("Person"), iri("Agent"))]);
    assert_eq!(classes.unsatisfiable, [""; 0]);
    let individuals = dl.store().realise(&ReadScope::All).expect("realised");
    let types = [
        (iri("n"), vec![iri("Agent"), iri("Person")]),
        (iri("x"), vec![iri("C")]),
    ];
    assert_eq!(individuals.types, types);
    [
        read(":Agent", &["n"]),
        read(":C", &["x"]),
        format!("{:?} {:?}", classes.consistency, classes.claim),
        format!("{:?} {:?}", individuals.consistency, individuals.claim),
    ]
}

#[test]
fn a_schema_past_the_patterns_of_one_set_reads_as_a_smaller_one() {
    use ReasoningMode::{Owl2Dl, Owl2Rl};
    let ways = [
        ("in one write", Owl2Dl, DlConsistency::Inline, false),
        ("the member later", Owl2Dl, DlConsistency::Inline, true),
        ("under owl2-rl", Owl2Rl, DlConsistency::Inline, false),
        ("not checked", Owl2Dl, DlConsistency::Off, false),
    ];
    let mut wrong = Vec::new();
    for (way, written_under, consistency, member_later) in ways {
        let answers = |p: &str, q: &str| {
            let dir = tempfile::tempdir().expect("dir");
            let mut dl = open(dir.path(), written_under, consistency);
            insert(&dl, ORDINARY).expect("the ordinary data");
            if member_later {
                insert(&dl, &schema(p, q)).expect("the schema");
                insert(&dl, MEMBER).expect("the member");
            } else {
                insert(&dl, &format!("{} {MEMBER}", schema(p, q))).expect("schema and member");
            }
            if written_under != Owl2Dl {
                drop(dl);
                dl = open(dir.path(), Owl2Dl, consistency);
            }
            let first = told(&dl);
            drop(dl);
            [first, told(&open(dir.path(), Owl2Dl, consistency))]
        };
        let small = answers("ab", "hi");
        // Each way is judged, also after one that panics.
        match catch_unwind(AssertUnwindSafe(|| answers("abcdefg", "hijklm"))) {
            Ok(large) if large == small => {}
            Ok(large) => wrong.push(format!("{way}: {large:#?}, not {small:#?}")),
            Err(_) => wrong.push(format!("{way}: a panic")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
