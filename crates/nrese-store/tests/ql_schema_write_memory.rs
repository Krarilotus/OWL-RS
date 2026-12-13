//! The scratch trace is process-wide, so this fixture has its own test binary.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    BulkLoadRequest, ConsistencyStatus, GraphTarget, MutationCommand, MutationPipeline,
    MutationTicket, Requester, SparqlUpdateRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://example.com/> PREFIX owl: <http://www.w3.org/2002/07/owl#> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// Spec: a harmless redeclaration in quarantine introduces no clash, even when the base
/// has thousands of distinct witnesses.
#[test]
fn a_harmless_declaration_does_not_reject_old_clashes() {
    use std::fmt::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tracing::{
        Event, Metadata, Subscriber,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
    };

    struct ScratchPeak(Arc<AtomicU64>);

    impl Visit for ScratchPeak {
        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}

        fn record_u64(&mut self, field: &Field, value: u64) {
            if field.name() == "charged_bytes" {
                self.0.fetch_max(value, Ordering::Relaxed);
            }
        }
    }

    impl Subscriber for ScratchPeak {
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            meta.is_event()
                && meta.target() == "nrese_store::service"
                && meta.fields().field("charged_bytes").is_some()
        }

        fn event(&self, event: &Event<'_>) {
            event.record(&mut Self(Arc::clone(&self.0)));
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}
    }

    // The two pinned publications measured 59,525,398 bytes together.
    // Allow the original 416 KiB scratch bound and 16 KiB for ancillary
    // reservations in the shared cap. Check the scratch bound separately.
    const KEPT: usize = 59_525_398;
    const SCRATCH: usize = 416 << 10;
    const SHARED_MARGIN: usize = 16 << 10;
    let store = Arc::new(
        StoreService::new(StoreConfig {
            total_query_memory_bytes: KEPT + SCRATCH + SHARED_MARGIN,
            ..StoreConfig::in_memory().with_ql_consistency(nrese_store::QlConsistency::On)
        })
        .unwrap(),
    );
    let mode = ReasoningMode::Owl2Ql;
    let reasoner = ReasonerConfig::for_mode(mode);
    let program = reasoner.materialised_program().unwrap();
    let writer =
        MutationPipeline::new(Arc::clone(&store), Arc::new(ReasonerService::new(reasoner)));
    let mut data = format!("{PREFIXES}:p a owl:IrreflexiveProperty .\n");
    let clashes = 5_000;
    for i in 0..clashes {
        writeln!(data, ":x{i} :p :x{i} .").unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("data.trig");
    std::fs::write(&file, data).unwrap();
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: None,
        })
        .unwrap();
    let before = store.rematerialise(program).unwrap();
    assert!(store.is_quarantined());
    // The closure's checks run beside the assessment and find each self-edge too.
    assert_eq!(before.violations, clashes);
    assert_eq!(
        store.consistency(),
        ConsistencyStatus::Inconsistent {
            violations: clashes
        }
    );
    let base = store.read_snapshot(None).unwrap();
    let scratch_peak = Arc::new(AtomicU64::new(0));
    tracing::subscriber::set_global_default(ScratchPeak(Arc::clone(&scratch_peak))).unwrap();
    let command = MutationCommand::Update(SparqlUpdateRequest::new(format!(
        "{PREFIXES} INSERT DATA {{ :note a owl:AnnotationProperty }}"
    )));
    writer
        .apply(command, &Requester::all(), &MutationTicket::new())
        .expect("a declaration introducing no clash must be applied");
    let scratch_peak = scratch_peak.load(Ordering::Relaxed);
    assert!(
        (1..=SCRATCH as u64).contains(&scratch_peak),
        "schema scratch peak: {scratch_peak}"
    );
    let (kept, _, _) = store.query_memory().unwrap();
    drop(base);
    let (current, _, _) = store.query_memory().unwrap();
    assert!(
        kept > current,
        "the old publication holds its own reservation"
    );
}
