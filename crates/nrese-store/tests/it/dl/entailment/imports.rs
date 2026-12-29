//! `entails` and `entails_dl` beside an import that isn't loaded (OWL 2 Structural
//! Specification §3.4: an ontology means its import closure): its axioms may make a
//! conclusion follow, so "doesn't follow" isn't known. What follows does so with any axiom
//! more. The routes: `nrese-server/tests/it/stated_reasons_tests.rs`.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::dl::entailment::Entailed;
use nrese_store::{Entailment, MutationPipeline, StoreError, StoreService};

use super::{INCONSISTENT, rules, turtle, unchecked_inconsistent};
use crate::dl::{insert, pipeline};

/// The import that isn't loaded, and the header that loads it.
const MISSING: &str = ":o a owl:Ontology ; owl:imports <http://example.com/absent> .";
const LOADED: &str = "<http://example.com/absent> a owl:Ontology .";
const DATA: &str = ":Student a owl:Class ; rdfs:subClassOf :Person . :Person a owl:Class . \
     :Other a owl:Class . :s a :Student .";
const FOLLOWS: &str = ":s a :Person .";
const OPEN: &str = ":s a :Other .";

/// Whether `why` names the import that isn't loaded.
fn names_the_import(why: &str) -> bool {
    why.contains("http://example.com/absent") && why.contains("no ontology with that IRI is loaded")
}

fn under_owl2_rl() -> MutationPipeline {
    let store = StoreService::new(crate::support::in_memory_store_config()).expect("store");
    let rl = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl));
    MutationPipeline::new(Arc::new(store), Arc::new(rl))
}

/// A store under each mode, holding `data`.
fn stores(data: &str) -> [(&'static str, MutationPipeline); 2] {
    [("owl2-dl", pipeline()), ("owl2-rl", under_owl2_rl())].map(|(mode, store)| {
        insert(&store, data).expect("consistent data");
        (mode, store)
    })
}

/// Spec: the module's: `entails_dl` leaves a conclusion open that the import may give, and
/// says why.
#[test]
fn entails_dl_leaves_open_what_an_import_not_loaded_may_give() {
    let dl = pipeline();
    insert(&dl, &format!("{MISSING} {DATA}")).expect("consistent data");
    let answer = dl.store().entails_dl(&turtle(OPEN)).expect("entailment");
    assert_eq!(answer.premise.as_str(), "consistent", "{answer:?}");
    assert!(
        matches!(&answer.answer, Entailed::Unknown(why) if names_the_import(why))
            && !answer.claim.complete,
        "{answer:?}"
    );
}

/// Spec: the module's: so does `entails`, under `owl2-dl` and under `owl2-rl`.
#[test]
fn entails_leaves_open_what_an_import_not_loaded_may_give() {
    let mut wrong = Vec::new();
    for (mode, store) in stores(&format!("{MISSING} {DATA}")) {
        let answer = store.store().entails(rules(&store), &turtle(OPEN));
        if !matches!(&answer, Err(StoreError::Undecided(why)) if names_the_import(why)) {
            wrong.push(format!("{mode}: {answer:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the module's, the other way: with the import loaded, or none, "doesn't follow" is
/// known, and told `complete`.
#[test]
fn with_nothing_unread_a_conclusion_is_told_not_to_follow() {
    let mut wrong = Vec::new();
    for header in ["", &format!("{MISSING} {LOADED}")] {
        for (mode, store) in stores(&format!("{header} {DATA}")) {
            let answer = store.store().entails(rules(&store), &turtle(OPEN));
            if !matches!(answer, Ok(Entailment::NotEntailed)) {
                wrong.push(format!("{mode}, {header:?}: {answer:?}"));
            }
            if mode == "owl2-dl" {
                let answer = store.store().entails_dl(&turtle(OPEN)).expect("entailment");
                if answer.answer != Entailed::No || !answer.claim.complete {
                    wrong.push(format!("entails_dl, {header:?}: {answer:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the module's: a conclusion that follows does so beside a missing import too, and is
/// told `complete`; and data without a model stay an inconsistent premise.
#[test]
fn an_import_not_loaded_takes_no_conclusion_away() {
    let mut wrong = Vec::new();
    for (mode, store) in stores(&format!("{MISSING} {DATA}")) {
        let answer = store.store().entails(rules(&store), &turtle(FOLLOWS));
        if !matches!(answer, Ok(Entailment::Entailed)) {
            wrong.push(format!("{mode}: {answer:?}"));
        }
        if mode == "owl2-dl" {
            let answer = store.store().entails_dl(&turtle(FOLLOWS));
            let answer = answer.expect("entailment");
            if answer.answer != Entailed::Yes || !answer.claim.complete {
                wrong.push(format!("entails_dl: {answer:?}"));
            }
        }
    }
    let clash = unchecked_inconsistent();
    insert(&clash, MISSING).expect("accepted unchecked");
    let answer = clash.store().entails(rules(&clash), &turtle(":y a :Q ."));
    if !matches!(answer, Ok(Entailment::InconsistentPremise)) {
        wrong.push(format!("{INCONSISTENT}: {answer:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
