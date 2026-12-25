use std::sync::Arc;

use nrese_rdf::{NamedNodeRef, vocab::rdf};
use nrese_reasoner::{
    ReasonerConfig, ReasonerService, ReasoningMode, RuleProgram, UserRules, rulesets::Ruleset,
};

use super::{StoreService, hooks::PROGRAM_COMPILED};
use crate::{QlConsistency, ReadScope, StoreConfig, reasoning::JustificationMode};

/// Spec (docs/spec/reasoning-semantics.md, the `owl2-ql` row: the checks run with either
/// `reasoner.ql_consistency` setting): a store under either setting gives the OWL 2 QL program
/// its closure denials, retaining named keys and the user's rules.
#[test]
fn ql_program_carries_its_denials_under_both_settings() {
    let store =
        |setting| StoreService::new(StoreConfig::in_memory().with_ql_consistency(setting)).unwrap();
    let user = UserRules::n3("rules.n3", "{ ?x <urn:p> ?y } => { ?x <urn:q> ?y } .").unwrap();
    let original = RuleProgram::new(Some(Ruleset::Owl2Ql), Some(Arc::new(user)))
        .unwrap()
        .with_named_keys(true);
    let with_denials = original.clone().with_closure_denials(true);
    assert_ne!(original.fingerprint(), with_denials.fingerprint());
    for setting in [QlConsistency::On, QlConsistency::Off] {
        let store = store(setting);
        assert_eq!(store.program(original.clone()), with_denials, "{setting:?}");
        assert_eq!(
            store.program(with_denials.clone()),
            with_denials,
            "{setting:?}"
        );
    }
}

/// Spec: statement proofs and equality diagnostics compile the program of the
/// receiving store, with its closure denials under either setting, even when the caller
/// provides the program without them.
#[test]
fn ql_proof_and_equality_entries_compile_the_program_with_its_denials() {
    let bare = RuleProgram::from(Ruleset::Owl2Ql);
    for setting in [QlConsistency::On, QlConsistency::Off] {
        let config = StoreConfig::in_memory().with_ql_consistency(setting);
        let store = Arc::new(StoreService::new(config).unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
        let writer = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        writer.execute_update_str("INSERT DATA { <urn:A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:B> . <urn:x> a <urn:A> }").unwrap();
        store.rematerialise(&bare).unwrap();
        let supplied = bare.clone().with_closure_denials(false);
        let expected = bare.clone().with_closure_denials(true).fingerprint();
        let fact = [
            NamedNodeRef::new_unchecked("urn:x").into(),
            rdf::TYPE.into(),
            NamedNodeRef::new_unchecked("urn:B").into(),
        ];
        PROGRAM_COMPILED.set(None);
        assert!(
            store
                .explain_statement(&supplied, &ReadScope::All, fact[0], fact[1], fact[2])
                .unwrap()
                .is_some()
        );
        assert_eq!(PROGRAM_COMPILED.take(), Some(expected));
        assert!(
            store
                .justify_statement(&supplied, &ReadScope::All, fact, JustificationMode::One)
                .unwrap()
                .is_some()
        );
        assert_eq!(PROGRAM_COMPILED.take(), Some(expected));
        assert!(
            store
                .equality_report(&supplied)
                .contains("replicated closure")
        );
        assert_eq!(PROGRAM_COMPILED.take(), Some(expected));
    }
}
