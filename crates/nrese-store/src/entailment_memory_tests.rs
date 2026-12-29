use super::*;
use crate::StoreConfig;
use nrese_reasoner::rulesets::Ruleset;

#[test]
fn embedded_refutation_and_equality_diagnostics_obey_the_store_watch() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let opposite = Triple::new(
        nrese_rdf::NamedNode::new_unchecked("urn:test:a"),
        owl::SAME_AS,
        nrese_rdf::NamedNode::new_unchecked("urn:test:b"),
    );
    for limit in [1, 0] {
        let store = StoreService::new(StoreConfig {
            process_memory_bytes: crate::ProcessMemory::Bytes(limit),
            ..StoreConfig::in_memory()
        })
        .unwrap();
        let result = store.refutes(
            &store.engine().snapshot(),
            &Ruleset::Owl2Rl.into(),
            &Opposite::Equality(opposite.clone()),
        );
        let diagnostic = store.equality_report(Ruleset::Owl2Rl);
        if limit == 1 {
            assert!(matches!(
                result,
                Err(StoreError::ProcessMemoryLimit { limit: 1 })
            ));
            assert_eq!(diagnostic, "equality: stopped by the process memory limit");
        } else {
            assert!(matches!(result, Ok(RulesEntailment::Undecided(_))));
            assert!(diagnostic.contains("replicated closure"));
            assert!(!diagnostic.contains("stopped"));
        }
    }
}

/// Spec (`StoreService::entails_dl`: the process's memory watch stops the check as a
/// cancellation would): a watch past its limit at the check's first poll ends the check
/// in the premise's consistency check, before the conclusion's tests, as the store's
/// memory refusal, not as an answer; with no limit, the check goes on and answers.
#[test]
fn a_dl_entailment_the_process_memory_stops_is_refused_for_it() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let conclusion = Triple::new(
        nrese_rdf::NamedNode::new_unchecked("urn:test:a"),
        nrese_rdf::vocab::rdf::TYPE,
        nrese_rdf::NamedNode::new_unchecked("urn:test:B"),
    );
    for limit in [1, 0] {
        // The watch at `limit`, the charges on a runtime of their own with room.
        let store = StoreService::with_runtime(
            StoreConfig {
                process_memory_bytes: crate::ProcessMemory::Bytes(limit),
                ..StoreConfig::in_memory()
            },
            Arc::new(crate::Runtime::new(0, 1 << 30)),
        )
        .unwrap();
        store
            .update_str_ungated("INSERT DATA { <urn:test:a> a <urn:test:A> }")
            .unwrap();
        let past_premise = std::rc::Rc::new(std::cell::Cell::new(false));
        let seen = std::rc::Rc::clone(&past_premise);
        crate::service::hooks::AFTER_DL_PREMISE.set(Some(Box::new(move || seen.set(true))));
        let result = store.entails_dl(std::slice::from_ref(&conclusion));
        crate::service::hooks::AFTER_DL_PREMISE.set(None);
        match limit {
            1 => assert!(
                matches!(result, Err(StoreError::ProcessMemoryLimit { limit: 1 }))
                    && !past_premise.get(),
                "{:?}, past the premise: {}",
                result.map(|r| r.answer),
                past_premise.get()
            ),
            _ => assert!(!result.expect("answered").holds() && past_premise.get()),
        }
    }
}

/// Spec: a conclusion whose valid literal the process has no room to judge ends the check as the
/// store's memory refusal, not as an answer; with room it is answered.
#[test]
fn a_dl_conclusion_without_room_to_judge_is_refused_for_it() {
    use crate::service::test_memory_watch::{long_json, with_little_room};
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated("INSERT DATA { <urn:test:a> a <urn:test:A> }")
        .unwrap();
    let conclusion = [Triple::new(
        nrese_rdf::NamedNode::new_unchecked("urn:test:a"),
        nrese_rdf::vocab::rdfs::COMMENT,
        long_json().1,
    )];
    let refused = with_little_room(|| store.entails_dl(&conclusion));
    assert!(
        matches!(refused, Err(StoreError::ProcessMemoryLimit { .. })),
        "{:?}",
        refused.map(|r| r.answer)
    );
    let answered = store.entails_dl(&conclusion).expect("answered").answer;
    assert!(
        matches!(answered, crate::dl::entailment::Entailed::Yes),
        "an annotation is entailed: {answered:?}"
    );
}

/// Spec: a check that memory stopped is told as memory's refusal though the process has room
/// again when it ends: past its limit for one reading while the conclusion's literals are
/// judged, which the task's own watch takes and the one around the check never sees.
#[test]
fn a_dl_conclusion_stopped_by_a_moment_past_the_limit_is_refused_for_it() {
    use std::cell::Cell;
    thread_local!(static PAST: Cell<bool> = const { Cell::new(false) });
    const LIMIT: u64 = 1 << 30;
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated("INSERT DATA { <urn:test:a> a <urn:test:A> }")
        .unwrap();
    let conclusion = [Triple::new(
        nrese_rdf::NamedNode::new_unchecked("urn:test:a"),
        nrese_rdf::vocab::rdfs::COMMENT,
        crate::service::test_memory_watch::long_json().1,
    )];
    crate::service::hooks::AFTER_DL_PREMISE.set(Some(Box::new(|| {
        // The next poll reads the memory again.
        std::thread::sleep(std::time::Duration::from_millis(30));
        PAST.set(true);
    })));
    let read = || Ok(if PAST.take() { LIMIT + 1 } else { 0 });
    let result =
        crate::service::test_memory_watch::with(LIMIT, read, || store.entails_dl(&conclusion));
    crate::service::hooks::AFTER_DL_PREMISE.set(None);
    assert!(!PAST.get(), "premise: a watch took the reading");
    assert!(
        matches!(result, Err(StoreError::ProcessMemoryLimit { limit: LIMIT })),
        "{:?}",
        result.map(|r| r.answer)
    );
}
