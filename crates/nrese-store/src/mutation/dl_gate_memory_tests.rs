//! Under `owl2-dl`, a DL consistency gate cut short by the process memory limit (or an
//! unreadable process memory reading) must refuse the write with that memory error and
//! publish nothing, rather than letting an unjudged write commit; the gate's own engine
//! budgets still commit with `Unknown`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use nrese_exec::memory::{MemoryWatch, Reading, Unread};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::dl::Verdict;
use crate::{DlConfig, MutationError, MutationPipeline, StoreConfig, StoreError, StoreService};

const DEADLINE: Duration = Duration::from_secs(10);
const LIMIT: u64 = 1 << 30;
const BELOW: u64 = 1 << 20;
const ABOVE: u64 = 2 << 30;

const MODE_BELOW: u8 = 0;
const MODE_OVER: u8 = 1;
const MODE_UNREAD: u8 = 2;

/// `A ≡ B ⊔ C`, `B` and `C` disjoint from `D`: `:x a :A , :D` passes OWL 2 RL rules and
/// is refused only by the OWL 2 DL consistency gate.
const DL_UNION_SEED: &str = "PREFIX : <http://example.com/> \
    PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    INSERT DATA { \
        :A owl:equivalentClass [ owl:unionOf ( :B :C ) ] . \
        :B owl:disjointWith :D . \
        :C owl:disjointWith :D . \
    }";
const DL_INCONSISTENT_UPDATE: &str = "PREFIX : <http://example.com/> \
    INSERT DATA { :x a :A , :D . }";
const DL_INCONSISTENT_TRIPLE: &str = "<http://example.com/x> a <http://example.com/D>";

struct ResetMode(&'static AtomicU8);

impl Drop for ResetMode {
    fn drop(&mut self) {
        self.0.store(MODE_BELOW, Ordering::SeqCst);
    }
}

fn dl_pipeline(dl: DlConfig) -> (Arc<StoreService>, Arc<MutationPipeline>) {
    let store = Arc::new(
        StoreService::new(StoreConfig {
            dl,
            ..StoreConfig::in_memory()
        })
        .expect("in-memory store"),
    );
    let pipeline = Arc::new(MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    ));
    (store, pipeline)
}

fn ask(store: &StoreService, pattern: &str) -> bool {
    let answer = store
        .execute_query_str(&format!("ASK {{ {pattern} }}"))
        .expect("ASK query");
    let json: serde_json::Value = serde_json::from_slice(&answer.payload).expect("ASK JSON");
    json["boolean"].as_bool().expect("ASK boolean")
}

fn assert_control_dl_refusal(
    store: &StoreService,
    pipeline: &MutationPipeline,
    read: fn() -> Reading,
) {
    let before = store.current_revision();
    let control = crate::service::test_memory_watch::with(LIMIT, read, || {
        pipeline.execute_update_str(DL_INCONSISTENT_UPDATE)
    });
    let published = ask(store, DL_INCONSISTENT_TRIPLE);
    eprintln!(
        "DL_GATE_MEMORY_CONTROL rejected={} published={published}",
        matches!(control, Err(MutationError::Rejected(_)))
    );
    match control {
        Err(MutationError::Rejected(reject)) => {
            assert!(
                reject.detail.contains("OWL 2 DL"),
                "control refusal must name OWL 2 DL: {}",
                reject.detail
            );
            assert_eq!(
                reject
                    .explanation
                    .as_ref()
                    .map(|explanation| explanation.violated_constraint.as_str()),
                Some("owl2-dl-consistency")
            );
        }
        other => panic!("control DL-inconsistent write must be refused by DL gate, got {other:?}"),
    }
    assert!(!published, "control refused write must not be published");
    assert_eq!(store.current_revision(), before);
}

/// Spec: under `owl2-dl`, an OWL 2 DL-inconsistent write (refused by the DL gate when
/// memory is under the limit) whose DL gate is cut short by the process memory limit must
/// be refused with `StoreError::ProcessMemoryLimit` and publish nothing.
#[test]
fn dl_inconsistent_write_stopped_in_dl_gate_by_process_memory_limit_is_refused() {
    static MODE: AtomicU8 = AtomicU8::new(MODE_BELOW);
    fn read_memory() -> Reading {
        match MODE.load(Ordering::SeqCst) {
            MODE_OVER => Ok(ABOVE),
            _ => Ok(BELOW),
        }
    }

    let _reset = ResetMode(&MODE);
    MODE.store(MODE_BELOW, Ordering::SeqCst);

    let (store, pipeline) = dl_pipeline(DlConfig::default());
    pipeline
        .execute_update_str(DL_UNION_SEED)
        .expect("seed UNION schema");
    let seeded_revision = store.current_revision();

    // Control: without the memory stop, the DL gate refuses the write and publishes nothing.
    assert_control_dl_refusal(&store, &pipeline, read_memory);

    // Hold after delta reasoning (which ran below the limit) and before the DL gate,
    // advance past the watch sampling interval, raise memory above the limit, and release.
    let hold = pipeline.hold_before_dl_gate();
    let writer = Arc::clone(&pipeline);
    let write_thread = std::thread::spawn(move || {
        crate::service::test_memory_watch::with(LIMIT, read_memory, || {
            writer.execute_update_str(DL_INCONSISTENT_UPDATE)
        })
    });
    hold.wait(DEADLINE);
    std::thread::sleep(Duration::from_micros(MemoryWatch::INTERVAL_MICROS + 2_000));
    MODE.store(MODE_OVER, Ordering::SeqCst);
    assert!(
        hold.release(DEADLINE),
        "held write resumed before release at DL gate"
    );
    let result = write_thread.join().expect("write thread joined");
    MODE.store(MODE_BELOW, Ordering::SeqCst);

    let published = ask(&store, DL_INCONSISTENT_TRIPLE);
    eprintln!(
        "DL_GATE_MEMORY_OVER ok={} published={published} result={result:?}",
        result.is_ok()
    );

    match &result {
        Err(MutationError::Store { source, .. }) => assert!(
            matches!(
                source.process_memory_stop(),
                Some(StoreError::ProcessMemoryLimit { limit: LIMIT })
            ),
            "expected ProcessMemoryLimit({LIMIT}), got {source:?}"
        ),
        other => panic!(
            "DL-inconsistent write stopped in DL gate by process memory must be refused with \
             ProcessMemoryLimit, got {other:?} (published={published})"
        ),
    }
    assert!(
        !published,
        "DL-inconsistent write stopped by process memory must not be published"
    );
    assert_eq!(store.current_revision(), seeded_revision);
}

/// Spec: under `owl2-dl`, an OWL 2 DL-inconsistent write whose DL gate sees an unreadable
/// process memory reading is refused with `StoreError::MemoryUnreadable` and publishes
/// nothing.
#[test]
fn dl_inconsistent_write_stopped_in_dl_gate_by_unreadable_memory_is_refused() {
    static MODE: AtomicU8 = AtomicU8::new(MODE_BELOW);
    fn read_memory() -> Reading {
        match MODE.load(Ordering::SeqCst) {
            MODE_UNREAD => Err(Unread::Failed),
            _ => Ok(BELOW),
        }
    }

    let _reset = ResetMode(&MODE);
    MODE.store(MODE_BELOW, Ordering::SeqCst);

    let (store, pipeline) = dl_pipeline(DlConfig::default());
    pipeline
        .execute_update_str(DL_UNION_SEED)
        .expect("seed UNION schema");
    let seeded_revision = store.current_revision();

    let hold = pipeline.hold_before_dl_gate();
    let writer = Arc::clone(&pipeline);
    let write_thread = std::thread::spawn(move || {
        crate::service::test_memory_watch::with(LIMIT, read_memory, || {
            writer.execute_update_str(DL_INCONSISTENT_UPDATE)
        })
    });
    hold.wait(DEADLINE);
    std::thread::sleep(Duration::from_micros(MemoryWatch::INTERVAL_MICROS + 2_000));
    MODE.store(MODE_UNREAD, Ordering::SeqCst);
    assert!(
        hold.release(DEADLINE),
        "held write resumed before release at DL gate"
    );
    let result = write_thread.join().expect("write thread joined");
    MODE.store(MODE_BELOW, Ordering::SeqCst);

    let published = ask(&store, DL_INCONSISTENT_TRIPLE);
    eprintln!(
        "DL_GATE_MEMORY_UNREAD ok={} published={published} result={result:?}",
        result.is_ok()
    );

    match &result {
        Err(MutationError::Store { source, .. }) => assert!(
            matches!(
                source.process_memory_stop(),
                Some(StoreError::MemoryUnreadable { limit: LIMIT })
            ),
            "expected MemoryUnreadable({LIMIT}), got {source:?}"
        ),
        other => panic!(
            "DL-inconsistent write stopped in DL gate by unreadable memory must be refused with \
             MemoryUnreadable, got {other:?} (published={published})"
        ),
    }
    assert!(
        !published,
        "DL-inconsistent write stopped by unreadable memory must not be published"
    );
    assert_eq!(store.current_revision(), seeded_revision);
}

/// Control: when the DL gate hits its own engine budget (`max_branch_points = 0`) while
/// process memory stays under the limit, the commit still succeeds with `Verdict::Unknown`.
#[test]
fn dl_gate_stopped_by_own_engine_limit_still_commits_unknown() {
    fn read_below() -> Reading {
        Ok(BELOW)
    }

    const SPLIT_CLASH: &str = "PREFIX : <http://example.com/> \
        PREFIX owl: <http://www.w3.org/2002/07/owl#> \
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
        INSERT DATA { \
            :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . \
            :B owl:disjointWith :C . \
            :x a :A . \
        }";

    let (store, pipeline) = dl_pipeline(DlConfig {
        max_branch_points: Some(0),
        ..DlConfig::default()
    });

    let result = crate::service::test_memory_watch::with(LIMIT, read_below, || {
        pipeline.execute_update_str(SPLIT_CLASH)
    });
    assert!(
        result.is_ok(),
        "DL gate stopped by its own max_branch_points limit must still commit, got {result:?}"
    );
    let status = store.dl().status().expect("DL status recorded");
    assert!(
        matches!(status.consistency.verdict, Verdict::Unknown(_)),
        "expected Unknown verdict after engine budget stop, got {:?}",
        status.consistency.verdict
    );
    assert!(ask(
        &store,
        "<http://example.com/x> a <http://example.com/A>"
    ));
}
