//! Specs for registered-rules rebuilds at the store layer: quarantine revalidation
//! across rule changes, recovery from a failed rule change during a repairing commit,
//! and vouching when registered rules are cleared.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::catalog::{
    Catalog, CatalogError, DEFAULT_REPOSITORY, RepositoryRules, RepositorySettings,
};
use crate::service::{Certificate, hooks, test_memory_watch};
use crate::{
    BulkLoadRequest, GraphTarget, InvalidStatements, MutationCommand, ProcessMemory,
    SparqlQueryRequest, SparqlUpdateRequest, StoreConfig, StoreService,
};

const SEED_TURTLE: &str = "\
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rr: <urn:rr:> .
rr:p a owl:TransitiveProperty .
rr:a rr:p rr:b .
rr:b rr:p rr:c .
rr:bad a owl:Nothing .
";

const CLEAN_TURTLE: &str = "\
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rr: <urn:rr:> .
rr:p a owl:TransitiveProperty .
rr:a rr:p rr:b .
rr:b rr:p rr:c .
";

const P1_RULES_N3: &str = "\
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rr: <urn:rr:> .
{ ?x rr:p ?y } => { ?x rdf:type rr:P1Only } .
";

const ASK_P0: &str = "ASK { <urn:rr:a> <urn:rr:p> <urn:rr:c> }";
const ASK_P1: &str = "ASK { <urn:rr:a> a <urn:rr:P1Only> }";
const REPAIR_UPDATE: &str =
    "DELETE DATA { <urn:rr:bad> a <http://www.w3.org/2002/07/owl#Nothing> }";
const PLAIN_UPDATE: &str = "INSERT DATA { <urn:rr:plain> <urn:rr:mark> <urn:rr:v1> }";

struct HookReset;

impl Drop for HookReset {
    fn drop(&mut self) {
        hooks::BEFORE_REVALIDATION.set(None);
    }
}

fn load_turtle(store: &StoreService, turtle: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("seed.ttl");
    std::fs::write(&file, turtle).expect("write seed");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(InvalidStatements::Strict),
        })
        .expect("bulk load seed");
}

fn ask_with_completeness(store: &StoreService, query: &str) -> (bool, String) {
    let result = store
        .execute_query(&SparqlQueryRequest::all(query))
        .expect("execute ASK");
    let holds = String::from_utf8_lossy(&result.payload).contains("\"boolean\":true");
    let completeness = result
        .completeness
        .map_or_else(|| "none".to_owned(), |claim| claim.header());
    (holds, completeness)
}

fn completeness_regime(header: &str) -> Option<&str> {
    header
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("regime="))
}

fn p1_custom_settings() -> RepositorySettings {
    RepositorySettings {
        reasoning: Some("rdfs".to_owned()),
        rules: Some(RepositoryRules {
            name: "p1.n3".to_owned(),
            format: "n3".to_owned(),
            text: P1_RULES_N3.to_owned(),
        }),
        ..Default::default()
    }
}

fn assert_registered_closure(
    case: &str,
    phase: &str,
    store: &StoreService,
    expected_regime: Option<&str>,
) {
    let (has_p0, completeness_p0) = ask_with_completeness(store, ASK_P0);
    let (has_p1, completeness_p1) = ask_with_completeness(store, ASK_P1);
    let snapshot = store.engine().snapshot();
    let cert_vouched = Certificate::of(&snapshot)
        .map_or_else(|| "none".to_owned(), |cert| cert.state.ruleset.clone());
    println!(
        "RETIRED_REBUILD route=quarantine_revalidation case={case} phase={phase} \
         has_p0={has_p0} has_p1={has_p1} cert_vouched={cert_vouched} \
         completeness_p0={completeness_p0:?} completeness_p1={completeness_p1:?}"
    );
    assert!(
        !has_p0,
        "{case}/{phase}: must not serve a statement inferred only under retired owl2-rl rules \
         (completeness={completeness_p0:?})"
    );
    assert_ne!(
        completeness_regime(&completeness_p0),
        Some("owl2-rl"),
        "{case}/{phase}: completeness must not claim retired owl2-rl regime \
         (header={completeness_p0:?})"
    );
    assert_ne!(
        completeness_regime(&completeness_p1),
        Some("owl2-rl"),
        "{case}/{phase}: completeness must not claim retired owl2-rl regime \
         (header={completeness_p1:?})"
    );
    match expected_regime {
        Some(regime) => {
            assert!(
                has_p1,
                "{case}/{phase}: must serve statement inferred under new rules \
                 (completeness={completeness_p1:?})"
            );
            assert_eq!(
                completeness_regime(&completeness_p0),
                Some(regime),
                "{case}/{phase}: completeness must report new rules' regime \
                 (header={completeness_p0:?})"
            );
            assert_eq!(
                completeness_regime(&completeness_p1),
                Some(regime),
                "{case}/{phase}: completeness must report new rules' regime \
                 (header={completeness_p1:?})"
            );
        }
        None => {
            assert!(
                !has_p1,
                "{case}/{phase}: disabled reasoning must not serve inferred statements"
            );
            assert!(
                Certificate::of(&snapshot).is_none(),
                "{case}/{phase}: disabled reasoning must not vouch for an inferred stack"
            );
        }
    }
}

fn run_quarantine_revalidation_case(
    case: &str,
    p1_settings: RepositorySettings,
    expected_regime: Option<&str>,
) {
    let store = StoreService::new(StoreConfig::in_memory()).expect("in-memory store");
    load_turtle(&store, SEED_TURTLE);
    store
        .rematerialise(Ruleset::Owl2Rl)
        .expect("initial owl2-rl materialisation");
    assert!(
        store.is_quarantined(),
        "{case}: initial store must be quarantined under owl2-rl"
    );

    let catalog = Arc::new(
        Catalog::open(
            store,
            ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl)),
        )
        .expect("open catalog"),
    );
    let p0_pipeline = Arc::clone(&catalog.default_repository().pipeline.read());
    let store = Arc::clone(p0_pipeline.store());
    assert!(
        store.is_quarantined(),
        "{case}: catalog default store must remain quarantined"
    );

    let hook_reached = Arc::new(AtomicBool::new(false));
    let switch_outcome = Arc::new(Mutex::new(None));

    let _reset = HookReset;
    {
        let reached = Arc::clone(&hook_reached);
        let outcome = Arc::clone(&switch_outcome);
        let catalog = Arc::clone(&catalog);
        hooks::BEFORE_REVALIDATION.set(Some(Box::new(move || {
            reached.store(true, Ordering::SeqCst);
            let result = catalog.change(DEFAULT_REPOSITORY, p1_settings);
            *outcome.lock().expect("outcome lock") = Some(result);
        })));
    }

    let repaired = p0_pipeline.apply_as_owner(MutationCommand::Update(SparqlUpdateRequest::new(
        REPAIR_UPDATE,
    )));
    assert!(
        repaired.is_ok(),
        "{case}: repair write through P0 pipeline must commit: {repaired:?}"
    );
    assert!(
        hook_reached.load(Ordering::SeqCst),
        "{case}: BEFORE_REVALIDATION hook must run"
    );
    let switch_result = switch_outcome
        .lock()
        .expect("outcome lock")
        .take()
        .expect("switch result recorded");
    assert!(
        switch_result.is_ok(),
        "{case}: catalogue reconfiguration must succeed: {switch_result:?}"
    );

    assert_registered_closure(case, "after_revalidation", &store, expected_regime);

    let p1_pipeline = Arc::clone(&catalog.default_repository().pipeline.read());
    let plain = p1_pipeline.apply_as_owner(MutationCommand::Update(SparqlUpdateRequest::new(
        PLAIN_UPDATE,
    )));
    assert!(
        plain.is_ok(),
        "{case}: plain write through P1 pipeline must commit: {plain:?}"
    );
    assert_registered_closure(case, "after_plain_write", &store, expected_regime);
}

#[test]
fn quarantine_revalidation_after_rule_change_serves_new_rules_not_retired_rules() {
    run_quarantine_revalidation_case(
        "quarantine_rl_to_rdfs_custom",
        p1_custom_settings(),
        Some("custom"),
    );
}

#[test]
fn quarantine_revalidation_after_disabling_reasoning_serves_no_retired_inferences() {
    let p1_settings = RepositorySettings {
        reasoning: Some("disabled".to_owned()),
        ..Default::default()
    };
    run_quarantine_revalidation_case("quarantine_rl_to_disabled", p1_settings, None);
}

#[test]
fn failed_rule_change_during_repairing_commit_leaves_quarantine() {
    let store = StoreService::new(StoreConfig {
        process_memory_bytes: ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory()
    })
    .expect("in-memory store");
    load_turtle(&store, SEED_TURTLE);
    store
        .rematerialise(Ruleset::Owl2Rl)
        .expect("initial owl2-rl materialisation");
    assert!(
        store.is_quarantined(),
        "initial store must be quarantined under owl2-rl"
    );

    let catalog = Arc::new(
        Catalog::open(
            store,
            ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl)),
        )
        .expect("open catalog"),
    );
    let p0_pipeline = Arc::clone(&catalog.default_repository().pipeline.read());
    let store = Arc::clone(p0_pipeline.store());
    assert!(
        store.is_quarantined(),
        "default store must stay quarantined"
    );

    let hook_reached = Arc::new(AtomicBool::new(false));
    let recorded = Arc::new(Mutex::new(None));

    let _reset = HookReset;
    {
        let reached = Arc::clone(&hook_reached);
        let recorded = Arc::clone(&recorded);
        let catalog = Arc::clone(&catalog);
        let store = Arc::clone(&store);
        let p1_settings = p1_custom_settings();
        hooks::BEFORE_REVALIDATION.set(Some(Box::new(move || {
            reached.store(true, Ordering::SeqCst);
            let result = test_memory_watch::with_once(
                1 << 30,
                || Ok(2 << 30),
                || catalog.change(DEFAULT_REPOSITORY, p1_settings),
            );
            let quarantined_after_switch = store.is_quarantined();
            let rev_after_switch = store.current_revision();
            *recorded.lock().expect("recorded lock") =
                Some((result, quarantined_after_switch, rev_after_switch));
        })));
    }

    let repaired = p0_pipeline.apply_as_owner(MutationCommand::Update(SparqlUpdateRequest::new(
        REPAIR_UPDATE,
    )));
    assert!(
        repaired.is_ok(),
        "repair write through P0 pipeline must commit: {repaired:?}"
    );
    assert!(
        hook_reached.load(Ordering::SeqCst),
        "BEFORE_REVALIDATION hook must run"
    );

    let (switch_result, quarantined_after_switch, rev_after_switch) = recorded
        .lock()
        .expect("recorded lock")
        .take()
        .expect("switch outcome recorded");
    assert!(
        matches!(switch_result, Err(CatalogError::MemoryStopped { .. })),
        "rules change must fail before installing anything with MemoryStopped, got {switch_result:?}"
    );

    let final_quarantined = store.is_quarantined();
    let final_rev = store.current_revision();
    println!(
        "RETIRED_REBUILD route=failed_switch_quarantine \
         quarantined_after_switch={quarantined_after_switch} final_quarantined={final_quarantined} \
         rev_after_switch={rev_after_switch} final_rev={final_rev}"
    );
    assert!(
        !quarantined_after_switch,
        "a rules change that fails before installing anything must revalidate a quarantined store \
         under the previous rules so it leaves quarantine"
    );
    assert!(
        !final_quarantined,
        "store must leave quarantine after repairing commit and failed rules change"
    );
    assert_eq!(
        final_rev, rev_after_switch,
        "retired write path must not publish another revalidation after the failed rules change"
    );
}

#[test]
fn clearing_registered_rules_leaves_closure_not_certified_while_library_store_stays_certified() {
    let library = StoreService::new(StoreConfig::in_memory()).expect("library store");
    load_turtle(&library, CLEAN_TURTLE);
    library
        .rematerialise(Ruleset::Owl2Rl)
        .expect("library rematerialise");
    let (lib_has_p0, lib_completeness) = ask_with_completeness(&library, ASK_P0);
    assert!(lib_has_p0, "library store must derive owl2-rl statement");
    assert!(
        Certificate::of(&library.engine().snapshot()).is_some(),
        "a library store that never registered rules must stay certified by its marker"
    );
    assert_eq!(
        completeness_regime(&lib_completeness),
        Some("owl2-rl"),
        "a library store's completeness must keep its marker's regime: {lib_completeness:?}"
    );

    let registered = StoreService::new(StoreConfig::in_memory()).expect("registered store");
    load_turtle(&registered, CLEAN_TURTLE);
    registered.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    registered
        .rematerialise(Ruleset::Owl2Rl)
        .expect("registered rematerialise");
    assert!(
        Certificate::of(&registered.engine().snapshot()).is_some(),
        "store must be certified while its registered rules match the closure"
    );

    registered.use_reasoning_rules(None);
    let (_, cleared_completeness) = ask_with_completeness(&registered, ASK_P0);
    let vouched_after_clear = Certificate::of(&registered.engine().snapshot()).is_some();
    println!(
        "RETIRED_REBUILD route=vouches_for case=registered_then_none \
         vouched_after_clear={vouched_after_clear} completeness={cleared_completeness:?}"
    );
    assert!(
        !vouched_after_clear,
        "clearing registered rules must stop vouching for a stack made by earlier rules \
         (completeness={cleared_completeness:?})"
    );
    assert_eq!(
        cleared_completeness, "not-certified",
        "clearing registered rules must label an existing reasoned stack as not-certified"
    );
}

struct PublicationHookReset;

impl Drop for PublicationHookReset {
    fn drop(&mut self) {
        hooks::BEFORE_PUBLICATION.set(None);
    }
}

#[test]
fn removal_after_a_rebuilds_last_stop_check_is_told_as_not_found() {
    let catalog = Arc::new(
        Catalog::open(
            StoreService::new(StoreConfig::in_memory()).expect("in-memory store"),
            ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl)),
        )
        .expect("open catalog"),
    );
    catalog
        .create("late", RepositorySettings::default())
        .expect("create repository");
    let repository = catalog.get("late").expect("created repository");
    let store = Arc::clone(repository.pipeline.read().store());
    load_turtle(&store, CLEAN_TURTLE);

    // The removal comes after the rebuild's last stop check, while it holds the writer slot:
    // a removal doesn't wait for that slot.
    let removed = Arc::new(Mutex::new(None));
    let _reset = PublicationHookReset;
    {
        let catalog = Arc::clone(&catalog);
        let removed = Arc::clone(&removed);
        hooks::BEFORE_PUBLICATION.set(Some(Box::new(move || {
            let removal = catalog.delete("late").map(drop);
            *removed.lock().expect("removal lock") = Some(removal);
        })));
    }
    let rebuilt = catalog.rebuild_registered("late", None);
    let removal = removed
        .lock()
        .expect("removal lock")
        .take()
        .expect("the removal ran before the rebuild published");
    println!(
        "RETIRED_REBUILD route=late_removal removal_ok={} rebuilt={:?}",
        removal.is_ok(),
        rebuilt.as_ref().map(Option::is_some)
    );
    assert!(
        removal.is_ok(),
        "the removal answers while the rebuild holds the writer slot: {:?}",
        removal.err()
    );
    assert!(
        matches!(rebuilt, Err(CatalogError::NotFound(_))),
        "a rebuild whose repository was removed after its last stop check is told not found, \
         not success: {:?}",
        rebuilt.as_ref().map(Option::is_some)
    );
    assert!(
        catalog.get("late").is_none(),
        "the removed repository is no longer served"
    );
}
