use std::sync::Arc;

use nrese_rdf::{NamedNodeRef, vocab::rdf};
use nrese_reasoner::{
    ReasonerConfig, ReasonerService, ReasoningMode, RuleProgram, UserRules, rulesets::Ruleset,
};

use super::{StoreService, hooks::PROGRAM_COMPILED};
use crate::{QlConsistency, ReadScope, StoreConfig, reasoning::JustificationMode};

/// Spec: program selection, assessment and replica entailment share one setting decision.
#[test]
fn ql_setting_has_one_decider() {
    for (consumer, source, field_uses) in [
        ("configuration", include_str!("../config.rs"), 2),
        ("service", include_str!("../service.rs"), 0),
        ("entailment", include_str!("../entailment.rs"), 0),
    ] {
        assert_eq!(
            source.matches(".ql_consistency").count(),
            field_uses,
            "{consumer} must leave the setting decision to StoreConfig"
        );
        assert!(
            source.contains(".ql_assessment_mode("),
            "{consumer} must use the decider"
        );
    }
}

/// Spec: the receiving store chooses whether the OWL 2 QL program carries its
/// closure denials, retaining named keys and the user's rules.
#[test]
fn ql_program_normalises_in_both_directions() {
    let store =
        |setting| StoreService::new(StoreConfig::in_memory().with_ql_consistency(setting)).unwrap();
    let on = store(QlConsistency::On);
    let off = store(QlConsistency::Off);
    let user = UserRules::n3("rules.n3", "{ ?x <urn:p> ?y } => { ?x <urn:q> ?y } .").unwrap();
    let original = RuleProgram::new(Some(Ruleset::Owl2Ql), Some(Arc::new(user)))
        .unwrap()
        .with_named_keys(true);
    let with_denials = original.clone().with_closure_denials(true);
    assert_ne!(original.fingerprint(), with_denials.fingerprint());
    assert_eq!(on.program(with_denials.clone()), original);
    assert_eq!(off.program(on.program(with_denials.clone())), with_denials);
    assert_eq!(off.program(with_denials.clone()), with_denials);
    assert_eq!(on.program(original.clone()), original);
}

/// Spec: statement proofs and equality diagnostics compile the program of the
/// receiving store, even when the caller provides the other setting's program.
#[test]
fn ql_proof_and_equality_entries_compile_the_receiving_program() {
    let bare = RuleProgram::from(Ruleset::Owl2Ql);
    for (setting, denials) in [(QlConsistency::On, false), (QlConsistency::Off, true)] {
        let config = StoreConfig::in_memory().with_ql_consistency(setting);
        let store = Arc::new(StoreService::new(config).unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
        let writer = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        writer.execute_update_str("INSERT DATA { <urn:A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:B> . <urn:x> a <urn:A> }").unwrap();
        store.rematerialise(&bare).unwrap();
        let supplied = bare.clone().with_closure_denials(!denials);
        let expected = bare.clone().with_closure_denials(denials).fingerprint();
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
