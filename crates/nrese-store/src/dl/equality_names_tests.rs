//! Which names an equality makes OWL 2 DL read otherwise than the rules ([`by_ontology_within`]):
//! asked from the smaller side, the store's equalities or the names, and told the same by both.

use super::cancellation_tests::{Draw, MARK_PREFIXES};
use super::*;
use crate::{MutationCommand, MutationTicket, Requester, SparqlUpdateRequest};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use std::cell::Cell;

thread_local! {
    /// How often this thread looked `owl:sameAs` up for one term, and how many of all such
    /// statements it walked.
    static ASKED: Cell<[usize; 2]> = const { Cell::new([0; 2]) };
    /// Whether this thread asks of every name, however few the equalities.
    pub(super) static OF_EVERY_NAME: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn asked_of_a_term() {
    let [of_a_term, walked] = ASKED.get();
    ASKED.set([of_a_term + 1, walked]);
}

pub(super) fn walked_an_equality() {
    let [of_a_term, walked] = ASKED.get();
    ASKED.set([of_a_term, walked + 1]);
}

/// A store under `owl2-dl` with `data` committed, its consistency not checked; `compact`:
/// equality by representatives. `None` where the commit is refused.
fn store(data: &str, compact: bool) -> Option<Arc<StoreService>> {
    let config = crate::StoreConfig {
        equality_by_representatives: compact,
        equality_compact: compact,
        dl: crate::DlConfig {
            consistency: crate::DlConsistency::Off,
            ..crate::DlConfig::default()
        },
        ..crate::StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::new(config).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let insert = SparqlUpdateRequest::new(format!("{MARK_PREFIXES}INSERT DATA {{ {data} }}"));
    let command = MutationCommand::Update(insert);
    let (requester, ticket) = (Requester::all(), MutationTicket::new());
    pipeline.apply(command, &requester, &ticket).ok()?;
    Some(store)
}

/// What the whole ontology at the store's latest revision tells, the terms looked up for it
/// and the equalities walked.
fn told(store: &StoreService) -> (Option<String>, [usize; 2]) {
    let snapshot = store.engine().snapshot();
    let ontology = read_ontology(store, &snapshot, &|| false).unwrap();
    let equal = equal_terms(&snapshot);
    ASKED.set([0; 2]);
    let why = by_ontology_within(&snapshot, ontology.value(), equal, &|| false);
    (why.expect("never stopped"), ASKED.get())
}

/// Spec (D16's row on the cost beside an equality; the smaller side): a store with one equality
/// and many names asks of that equality's terms alone: no name is looked up, and no more
/// equalities are walked than there are. A name among the terms is told, one of the store's
/// own, of OWL's vocabulary, or a datatype; two individuals are told nothing.
#[test]
fn one_equality_beside_many_names_asks_of_its_terms_alone() {
    let classes: String = (0..400).map(|i| format!(":C{i} a owl:Class . ")).collect();
    let linked = ":f a owl:ObjectProperty , owl:InverseFunctionalProperty . ";
    // The reader calls no member of an unused enumeration an individual; the rules equate them.
    let listed = |names: &str| {
        format!(
            "{linked}owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :f ; \
             owl:hasValue :o ] . [] a owl:Class ; owl:oneOf ( {names} ) ."
        )
    };
    let cases = [
        (":a owl:sameAs :b .".to_owned(), None),
        (":C7 owl:sameAs :b .".to_owned(), Some("<urn:test:C7>")),
        (":b owl:sameAs :C7 .".to_owned(), Some("<urn:test:C7>")),
        (
            ":T a rdfs:Datatype ; owl:sameAs :b .".to_owned(),
            Some("<urn:test:T>"),
        ),
        (
            listed("owl:Restriction :e"),
            Some("<http://www.w3.org/2002/07/owl#Restriction>"),
        ),
        (
            listed("<http://www.w3.org/2001/XMLSchema#integer> :e"),
            Some("<http://www.w3.org/2001/XMLSchema#integer>"),
        ),
        (
            listed("rdfs:comment :e"),
            Some("<http://www.w3.org/2000/01/rdf-schema#comment>"),
        ),
        (
            format!(
                "{linked}:C1 rdfs:subClassOf _:r . _:r owl:unionOf ( :C2 :C3 ) ; :f :o . \
                 :z :f :o ."
            ),
            Some("a blank node that describes a class"),
        ),
    ];
    let mut wrong = Vec::new();
    for (equality, due) in cases {
        for compact in [false, true] {
            let store = store(&format!("{classes}{equality}"), compact).expect("committed");
            let (why, [looked_up, walked]) = told(&store);
            let right = match (due, &why) {
                (None, None) => true,
                (Some(due), Some(why)) => why.starts_with(due),
                _ => false,
            };
            if !right || looked_up > 0 || walked > 40 {
                wrong.push(format!(
                    "{equality} (compact {compact}): {looked_up} terms looked up, {walked} \
                     equalities walked; due {due:?}, told {why:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the same, the other side): more equalities than names are asked of by name, and no more
/// of them walked than there are names.
#[test]
fn many_equalities_beside_few_names_are_asked_by_name() {
    let pairs: String = (0..3000)
        .map(|i| format!(":a{i} owl:sameAs :b{i} . "))
        .collect();
    let store = store(&format!("{pairs}:C a owl:Class ."), false).expect("committed");
    let (why, [looked_up, walked]) = told(&store);
    assert_eq!(why, None);
    assert!(
        (1..1000).contains(&looked_up) && walked <= looked_up + 100,
        "{looked_up} terms looked up, {walked} equalities walked"
    );
}

/// Spec (the same): the two sides tell the same words. Random stores of classes, properties,
/// datatypes, blank nodes that describe something, lists, individuals and statements of OWL's
/// own names, with equalities between any of them, under both kinds of equality: what the
/// equalities' terms tell is what asking of every name tells. `NRESE_FUZZ_SEED` (default 0)
/// varies them; each run prints how many stores told a name, a blank node, and nothing.
#[test]
fn asking_of_the_equalities_tells_what_asking_of_every_name_tells() {
    const STORES: usize = 150;
    let fuzz: u64 = (std::env::var("NRESE_FUZZ_SEED").ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut r = Draw(fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x6571_6e61);
    let terms = [
        ":a",
        ":b",
        ":c",
        ":d",
        ":A",
        ":B",
        ":p",
        ":q",
        ":n",
        ":T",
        "_:x",
        "_:y",
        "_:z",
        "owl:Thing",
        "owl:Class",
        "owl:Restriction",
        "rdfs:label",
        "rdfs:Datatype",
        "owl:versionIRI",
        "<http://www.w3.org/2001/XMLSchema#integer>",
        "<http://www.w3.org/2001/XMLSchema#minInclusive>",
    ];
    let schema = [
        ":A a owl:Class .",
        ":B a owl:Class ; rdfs:subClassOf :A .",
        ":p a owl:ObjectProperty .",
        ":q a owl:DatatypeProperty ; rdfs:range :T .",
        ":T a rdfs:Datatype .",
        ":n a owl:AnnotationProperty . :a :n :b .",
        "_:x owl:unionOf ( :A :B ) .",
        ":A rdfs:subClassOf _:y . _:y a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B .",
        "_:z owl:inverseOf :p .",
        ":a a :A . :b :p :c . :d :q 3 .",
        ":h a owl:Ontology ; :n \"h\" .",
        ":f a owl:ObjectProperty , owl:InverseFunctionalProperty . _:y :f :o . :a :f :o .",
        ":g a owl:ObjectProperty , owl:InverseFunctionalProperty . owl:Thing rdfs:subClassOf \
         [ a owl:Restriction ; owl:onProperty :g ; owl:hasValue :o ] .",
        "[] a owl:Class ; owl:oneOf ( owl:Restriction :a ) .",
        "[] a owl:Class ; owl:oneOf ( <http://www.w3.org/2001/XMLSchema#integer> :b ) .",
        "[] a owl:Class ; owl:oneOf ( rdfs:label owl:versionIRI ) .",
    ];
    let (mut wrong, mut judged, mut found) = (Vec::new(), 0, [0usize; 3]);
    for case in 0..STORES {
        let compact = case % 2 == 1;
        let mut data = String::new();
        for statement in schema {
            if r.below(2) == 0 {
                data += statement;
                data += " ";
            }
        }
        for _ in 0..1 + r.below(4) {
            data += &format!("{} owl:sameAs {} . ", r.pick(&terms), r.pick(&terms));
        }
        let Some(store) = store(&data, compact) else {
            continue;
        };
        judged += 1;
        let (few, _) = told(&store);
        OF_EVERY_NAME.set(true);
        let (every, _) = told(&store);
        OF_EVERY_NAME.set(false);
        found[match &every {
            // Its words hold a name's too.
            Some(why) if why.starts_with("a blank node") => 1,
            Some(why) if why.contains("an individual equal to another") => 0,
            _ => 2,
        }] += 1;
        if few != every {
            wrong.push(format!(
                "store {case} (compact {compact}): {few:?}, by every name {every:?}\n  {data}"
            ));
        }
    }
    eprintln!(
        "NRESE_FUZZ_SEED={fuzz}: {judged} of {STORES} stores judged; [a name, a blank node, \
         another reason or none]: {found:?}"
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(
        judged > STORES / 2 && found.iter().all(|&n| n > 0),
        "{judged} judged, {found:?}"
    );
}
