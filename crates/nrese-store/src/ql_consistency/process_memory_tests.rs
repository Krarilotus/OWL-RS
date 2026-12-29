use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::Duration;

use nrese_exec::memory::{MemoryWatch, Reading, Unread};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, rulesets::Ruleset};

use super::{MemoryStop, StoreService, hooks};
use crate::mutation::{MutationError, RejectKind, UndecidedPolicy};
use crate::ql_consistency::AssessmentStop;
use crate::{MutationPipeline, ProcessMemory, StoreConfig, StoreError};

const LIMIT: u64 = 1 << 30;
const ABOVE: u64 = LIMIT + 1;
const SCHEMA_WRITE: &str =
    "INSERT DATA { <urn:sub> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:class> }";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    BeforeAssessment,
    Assessing,
    Stopped,
    Released,
    Reread,
}

struct Readings {
    phase: Phase,
    assessing: Reading,
    after_release: Reading,
}

thread_local! {
    static READINGS: RefCell<Option<Readings>> = const { RefCell::new(None) };
}

fn read_process() -> Reading {
    READINGS.with_borrow_mut(|readings| {
        let readings = readings.as_mut().expect("an installed process watch");
        match readings.phase {
            Phase::BeforeAssessment => Ok(0),
            Phase::Assessing | Phase::Stopped => match readings.assessing {
                // Within the limit, the polls stay clear while the room can still be short.
                Ok(held) if held <= LIMIT => Ok(held),
                reading => {
                    readings.phase = Phase::Stopped;
                    reading
                }
            },
            Phase::Released | Phase::Reread => {
                readings.phase = Phase::Reread;
                readings.after_release
            }
        }
    })
}

pub(super) fn watch() -> Option<MemoryStop> {
    READINGS
        .with_borrow(Option::is_some)
        .then(|| MemoryStop(Some(MemoryWatch::with_reader(LIMIT, read_process))))
}

pub(crate) fn begin_assessment() {
    let active = READINGS.with_borrow_mut(|readings| {
        let Some(readings) = readings else {
            return false;
        };
        match readings.phase {
            Phase::BeforeAssessment => {
                readings.phase = Phase::Assessing;
                true
            }
            // The debug reference build of a write whose assessment completed.
            Phase::Assessing => false,
            phase => panic!("an assessment build in {phase:?}"),
        }
    });
    if active {
        // The original watch may have sampled before QL. Make the next poll eligible
        // to read during the folded assessment irrespective of elapsed setup time.
        std::thread::sleep(Duration::from_micros(MemoryWatch::INTERVAL_MICROS));
    }
}

fn with_process_exit<T: std::fmt::Debug>(
    store: &Arc<StoreService>,
    reading: Reading,
    run: impl FnOnce() -> T,
) -> T {
    READINGS.set(Some(Readings {
        phase: Phase::BeforeAssessment,
        assessing: Ok(ABOVE),
        after_release: reading,
    }));
    let store = Arc::clone(store);
    hooks::AFTER_QL_MEMORY_RELEASE.set(Some(Box::new(move || {
        assert!(store.engine().transaction_if_idle().is_none());
        READINGS.with_borrow_mut(|readings| {
            let readings = readings.as_mut().unwrap();
            assert_eq!(readings.phase, Phase::Stopped, "the watch fired during QL");
            readings.phase = Phase::Released;
        });
    })));
    let result = run();
    let phase = READINGS.take().unwrap().phase;
    assert_eq!(
        phase,
        Phase::Reread,
        "the operation takes a new reading after release: {result:?}"
    );
    result
}

fn store(policy: UndecidedPolicy) -> Arc<StoreService> {
    Arc::new(
        StoreService::new(StoreConfig {
            gates_undecided: policy,
            process_memory_bytes: ProcessMemory::Bytes(0),
            ..StoreConfig::in_memory().with_ql_consistency(crate::QlConsistency::On)
        })
        .unwrap(),
    )
}

/// Both reasons become true within the same assessment poll. The caller's cancellation
/// wins even though the process watch supplies the Boolean stop to the work.
#[test]
fn caller_cancellation_wins_when_the_process_watch_fires() {
    let watch = MemoryWatch::with_reader(LIMIT, read_process);
    let cancelled = Cell::new(false);
    READINGS.set(Some(Readings {
        phase: Phase::BeforeAssessment,
        assessing: Ok(ABOVE),
        after_release: Ok(0),
    }));
    let memory = || {
        if watch.exceeded() {
            cancelled.set(true);
            true
        } else {
            false
        }
    };
    let result = AssessmentStop::new(&|| cancelled.get(), &memory, None).run(|stop| {
        begin_assessment();
        assert!(stop(), "the process watch interrupted the work");
        Err::<(), _>(StoreError::MaterialisationCancelled)
    });
    assert_eq!(READINGS.take().unwrap().phase, Phase::Stopped);
    assert!(matches!(result, Err(StoreError::MaterialisationCancelled)));
}

/// The write keeps the old revision on an over-limit or unread process. After release
/// brings it below the limit, Mark publishes assessment-memory and Refuse rejects it.
#[test]
fn a_write_uses_the_process_reading_after_ql_memory_release() {
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        for reading in [Ok(0), Ok(ABOVE), Err(Unread::Failed)] {
            let store = store(policy);
            let writer = MutationPipeline::new(
                Arc::clone(&store),
                Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                    ReasoningMode::Owl2Ql,
                ))),
            );
            store.rematerialise(Ruleset::Owl2Ql).unwrap();
            let before = store.current_revision();
            let outcome =
                with_process_exit(&store, reading, || writer.execute_update_str(SCHEMA_WRITE));
            match (reading, policy, outcome) {
                (Ok(0), UndecidedPolicy::Mark, Ok(_)) => {
                    assert_eq!(store.current_revision(), before + 1);
                    let report = store.publication_report();
                    let ql = report.claim.ql_report().unwrap();
                    assert_eq!(ql.verdict, "undecided");
                    assert_eq!(ql.causes, ["assessment-memory"]);
                    continue;
                }
                (Ok(0), UndecidedPolicy::Refuse, Err(MutationError::Rejected(reject))) => {
                    assert!(matches!(reject.kind, RejectKind::Undecided(_)));
                    assert!(reject.detail.contains("memory"));
                }
                (
                    Ok(ABOVE),
                    _,
                    Err(MutationError::Store {
                        source: StoreError::ProcessMemoryLimit { limit: LIMIT },
                        ..
                    }),
                ) => {}
                (
                    Err(_),
                    _,
                    Err(MutationError::Store {
                        source: StoreError::MemoryUnreadable { limit: LIMIT },
                        ..
                    }),
                ) => {}
                (_, _, outcome) => {
                    panic!("unexpected write outcome for {policy:?}, {reading:?}: {outcome:?}")
                }
            }
            assert_eq!(store.current_revision(), before);
        }
    }
}

/// The rebuild publishes an assessment-memory verdict only when memory can be read
/// after release and fits. A later rebuild can assess that same assertion identity.
#[test]
fn a_rebuild_uses_the_process_reading_after_ql_memory_release() {
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        for reading in [Ok(0), Ok(ABOVE), Err(Unread::Failed)] {
            let store = store(policy);
            MutationPipeline::new(
                Arc::clone(&store),
                Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                    ReasoningMode::Disabled,
                ))),
            )
            .execute_update_str(SCHEMA_WRITE)
            .unwrap();
            let before = store.current_revision();
            let outcome =
                with_process_exit(&store, reading, || store.rematerialise(Ruleset::Owl2Ql));
            match (reading, outcome) {
                (Ok(0), Ok(report)) => {
                    assert_eq!(report.consistency.verdict, "undecided");
                    assert_eq!(report.consistency.causes, ["assessment-memory"]);
                    assert!(store.reasoning_state().is_some());
                    let retried = store.rematerialise(Ruleset::Owl2Ql).unwrap();
                    assert_eq!(retried.consistency.verdict, "consistent");
                    continue;
                }
                (Ok(ABOVE), Err(StoreError::ProcessMemoryLimit { limit: LIMIT })) => {}
                (Err(_), Err(StoreError::MemoryUnreadable { limit: LIMIT })) => {}
                (_, outcome) => {
                    panic!("unexpected rebuild outcome for {policy:?}, {reading:?}: {outcome:?}")
                }
            }
            assert_eq!(store.current_revision(), before);
            assert!(store.reasoning_state().is_none());
        }
    }
}

/// Contract D, proof 4: a schema write whose k-ary list the process room can't admit, every
/// poll clear (the process just under its limit), answers as a memory stop does: after
/// release the write reads the process again, then Mark publishes assessment-memory and
/// Refuse rejects it as undecided, statements and revision unchanged. The server answers that
/// rejection 400 with the type `undecided-reject` (`nrese-server`'s
/// `an_undecided_refusal_and_an_inconsistency_differ_in_their_problem_type`).
fn a_write_whose_list_the_room_refuses(policy: UndecidedPolicy) {
    use crate::ql_consistency::expansion_tests::{Members, disjoint_list};
    let write = format!(
        "PREFIX owl: <http://www.w3.org/2002/07/owl#> INSERT DATA {{ {} }}",
        disjoint_list(Members::Classes, 128, "")
    );
    let store = store(policy);
    let writer = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Ql,
        ))),
    );
    store.rematerialise(Ruleset::Owl2Ql).unwrap();
    let before = store.current_revision();
    let statements = store
        .engine()
        .snapshot()
        .len_in(nrese_engine::ReadModel::Asserted);
    READINGS.set(Some(Readings {
        phase: Phase::BeforeAssessment,
        assessing: Ok(LIMIT - (2 << 20)),
        after_release: Ok(0),
    }));
    hooks::AFTER_QL_MEMORY_RELEASE.set(Some(Box::new(|| {
        READINGS.with_borrow_mut(|readings| {
            let readings = readings.as_mut().unwrap();
            assert_eq!(readings.phase, Phase::Assessing, "every poll stayed clear");
            readings.phase = Phase::Released;
        });
    })));
    let outcome = writer.execute_update_str(&write);
    let phase = READINGS.take().unwrap().phase;
    match (policy, outcome) {
        (UndecidedPolicy::Mark, Ok(_)) => {
            let report = store.publication_report();
            let ql = report.claim.ql_report().unwrap();
            assert_eq!(ql.verdict, "undecided");
            assert_eq!(store.current_revision(), before + 1);
            assert_eq!(ql.causes, ["assessment-memory"]);
        }
        (UndecidedPolicy::Refuse, Err(MutationError::Rejected(reject))) => {
            assert!(matches!(reject.kind, RejectKind::Undecided(_)));
            assert_eq!(store.current_revision(), before);
            let after = store
                .engine()
                .snapshot()
                .len_in(nrese_engine::ReadModel::Asserted);
            assert_eq!(after, statements);
            assert!(reject.detail.contains("memory"), "{}", reject.detail);
        }
        (policy, outcome) => panic!("{policy:?}: {outcome:?}"),
    }
    assert_eq!(
        phase,
        Phase::Reread,
        "the write read the process after release"
    );
}

#[test]
fn a_mark_write_whose_list_the_room_refuses_publishes_assessment_memory() {
    a_write_whose_list_the_room_refuses(UndecidedPolicy::Mark);
}

#[test]
fn a_refuse_write_whose_list_the_room_refuses_is_rejected_undecided() {
    a_write_whose_list_the_room_refuses(UndecidedPolicy::Refuse);
}

/// Spec: a write of a valid literal that QL's check has no room to judge is applied with its
/// assessment stopped for memory, never refused as cancelled: as the write's one statement, an
/// annotation, and beside facts whose statements come before and after it; a rebuild over it
/// likewise. With room each is consistent.
#[test]
fn a_literal_without_room_to_judge_leaves_ql_unassessed() {
    use super::test_memory_watch::{long_json, with_little_room};
    let mode = |mode| Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode)));
    let comment = format!(
        "<urn:m> <http://www.w3.org/2000/01/rdf-schema#comment> {} .",
        long_json().0
    );
    let fact = |s: &str| format!("<urn:{s}> a <urn:C> .");
    for (what, write) in [
        ("alone", comment.clone()),
        ("after a fact", format!("{} {comment}", fact("a"))),
        ("before a fact", format!("{comment} {}", fact("z"))),
    ] {
        let write = format!("INSERT DATA {{ {write} }}");
        for (little, expected) in [(true, "undecided"), (false, "consistent")] {
            let store = store(UndecidedPolicy::Mark);
            let writer = MutationPipeline::new(Arc::clone(&store), mode(ReasoningMode::Owl2Ql));
            store.rematerialise(Ruleset::Owl2Ql).unwrap();
            let before = store.current_revision();
            let commit = || writer.execute_update_str(&write);
            let outcome = if little {
                with_little_room(commit)
            } else {
                commit()
            };
            assert!(outcome.is_ok(), "{what}, {expected}: {outcome:?}");
            assert_eq!(store.current_revision(), before + 1);
            let report = store.publication_report();
            let ql = report.claim.ql_report().unwrap();
            assert_eq!(ql.verdict, expected, "{what}: {:?}", ql.causes);
            assert!(!little || ql.causes == ["assessment-memory"], "{what}");
        }
        let store = store(UndecidedPolicy::Mark);
        MutationPipeline::new(Arc::clone(&store), mode(ReasoningMode::Disabled))
            .execute_update_str(&write)
            .unwrap();
        let rebuild = || store.rematerialise(Ruleset::Owl2Ql).unwrap().consistency;
        let without = with_little_room(rebuild);
        assert_eq!(without.verdict, "undecided", "{what}, rebuilt");
        assert_eq!(without.causes, ["assessment-memory"], "{what}, rebuilt");
        assert_eq!(rebuild().verdict, "consistent", "{what}, rebuilt with room");
    }
}
