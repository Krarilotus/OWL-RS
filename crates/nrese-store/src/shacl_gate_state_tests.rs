//! The SHACL gate's kept state ([`crate::StoreService::shacl_gate_state`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_exec::stop::StopSource;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use super::{SHAPES_DIAGNOSTIC_BYTES, ShaclGateState};
use crate::service::hooks::AFTER_WRITE_PUBLICATION;
use crate::{
    BulkLoadRequest, DEFAULT_SHAPES_GRAPH, GateSeverity, GraphTarget, LoadProgress,
    MutationCommand, MutationPipeline, MutationTicket, Publication, ReceiptKind, Requester,
    ShaclCause, ShaclGate, SparqlUpdateRequest, StoreConfig, StoreService, UndecidedPolicy,
    WriteEffect,
};

const SHAPE: &str = "<urn:shape> a <http://www.w3.org/ns/shacl#NodeShape> ; \
                     <http://www.w3.org/ns/shacl#targetNode> <urn:s> .";
const DATA: &str = "<urn:s> <urn:p> <urn:o> .";

fn shapes_insert() -> SparqlUpdateRequest {
    SparqlUpdateRequest::new(format!(
        "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {SHAPE} }} }}"
    ))
}

fn data_insert() -> SparqlUpdateRequest {
    SparqlUpdateRequest::new(format!("INSERT DATA {{ {DATA} }}"))
}

fn load_file(dir: &std::path::Path, contents: &str, replace: bool) -> BulkLoadRequest {
    let file = dir.join("load.trig");
    std::fs::write(&file, contents).unwrap();
    BulkLoadRequest {
        files: vec![file],
        replace,
        graph: GraphTarget::DefaultGraph,
        invalid: Some(crate::InvalidStatements::Strict),
    }
}

fn shapes_load(dir: &std::path::Path, shapes: &str, data: &str, replace: bool) -> BulkLoadRequest {
    load_file(
        dir,
        &format!("<{DEFAULT_SHAPES_GRAPH}> {{ {shapes} }}\n{data}"),
        replace,
    )
}

fn after_publish(hook: impl FnOnce() + 'static) {
    AFTER_WRITE_PUBLICATION.with_borrow_mut(|slot| {
        assert!(slot.replace(Box::new(hook)).is_none());
    });
}

fn replica_batch(store: &StoreService, primary: &StoreService, stop: &StopSource) {
    let after = store.current_revision();
    let batch = primary.replication_log(after, usize::MAX).unwrap();
    store
        .apply_replication_log(&batch.frames, &batch.expectation(after), stop)
        .unwrap();
}

const ENFORCE: ShaclGate = ShaclGate::Enforce(GateSeverity::Violation);

fn with_gate(mut config: StoreConfig, gate: ShaclGate, policy: UndecidedPolicy) -> StoreConfig {
    config.shacl_gate = gate;
    config.gates_undecided = policy;
    config
}

fn disabled() -> ReasonerService {
    ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled))
}

fn write(
    pipeline: &MutationPipeline,
    request: SparqlUpdateRequest,
) -> Result<crate::MutationCommitReport, crate::MutationError> {
    pipeline.apply(
        MutationCommand::Update(request),
        &Requester::all(),
        &MutationTicket::new(),
    )
}

pub(crate) fn assert_receipt(store: &StoreService, expected: &str) {
    assert_eq!(format!("{:?}", store.published_receipt().kind()), expected);
}

/// An empty gate under mark admits the write and records why it was unchecked. Under
/// refuse it declines the write without publishing. Report admits it under either policy.
#[test]
fn shacl_receipt_no_shapes_follows_mode_and_undecided_policy() {
    for (gate, policy, expected) in [
        (ENFORCE, UndecidedPolicy::Refuse, None),
        (ENFORCE, UndecidedPolicy::Mark, Some("Marked(NoShapes)")),
        (
            ShaclGate::Report,
            UndecidedPolicy::Refuse,
            Some("Marked(NoShapes)"),
        ),
        (
            ShaclGate::Report,
            UndecidedPolicy::Mark,
            Some("Marked(NoShapes)"),
        ),
        (ShaclGate::Off, UndecidedPolicy::Refuse, Some("Off")),
    ] {
        let store =
            Arc::new(StoreService::new(with_gate(StoreConfig::in_memory(), gate, policy)).unwrap());
        let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(disabled()));
        let before = store.current_revision();
        let answer = write(&pipeline, data_insert());
        if let Some(receipt) = expected {
            assert!(answer.is_ok(), "{gate:?}, {policy:?}: {answer:?}");
            assert_eq!(store.current_revision(), before + 1);
            assert_receipt(&store, receipt);
        } else {
            assert!(
                matches!(answer, Err(crate::MutationError::Rejected(_))),
                "{answer:?}"
            );
            assert_eq!(store.current_revision(), before);
        }
    }
}

/// A new clean shapes set is checked and removing its last shape leaves no shapes.
/// While a transaction edits the shapes, the installed receipt still describes the old view.
#[test]
fn shacl_receipt_changes_only_when_shapes_publish() {
    let store = Arc::new(
        StoreService::new(with_gate(
            StoreConfig::in_memory(),
            ENFORCE,
            UndecidedPolicy::Mark,
        ))
        .unwrap(),
    );
    let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(disabled()));
    write(&pipeline, data_insert()).unwrap();
    let before = store.current_revision();
    crate::service::hooks::AFTER_SHACL_PENDING.set(Some(Box::new({
        let store = store.clone();
        move || {
            assert_eq!(store.current_revision(), before);
            assert_receipt(&store, "Marked(NoShapes)");
        }
    })));
    write(&pipeline, shapes_insert()).unwrap();
    assert_eq!(store.current_revision(), before + 1);
    assert_receipt(&store, "Checked");
    write(
        &pipeline,
        SparqlUpdateRequest::new(format!(
            "DELETE DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {SHAPE} }} }}"
        )),
    )
    .unwrap();
    assert_receipt(&store, "Marked(NoShapes)");
}

/// In both enforcing dispositions, a rebuild and a clear each publish unchecked.
#[test]
fn shacl_receipt_rebuild_and_clear_are_marked_under_both_policies() {
    let program = ReasonerConfig::for_mode(ReasoningMode::Rdfs)
        .materialised_program()
        .unwrap();
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        let store =
            StoreService::new(with_gate(StoreConfig::in_memory(), ENFORCE, policy)).unwrap();
        let (rebuild, recording) = Publication::record();
        store
            .rematerialise_recording(&program, nrese_reasoner::eval::NEVER, recording)
            .unwrap();
        assert_publication(
            &rebuild,
            store.current_revision(),
            ReceiptKind::Marked(ShaclCause::Rebuild),
        );
        assert_receipt(&store, "Marked(Rebuild)");
        let (clear, recording) = Publication::record();
        store.clear_inferred_recording(Some(&recording)).unwrap();
        assert_publication(
            &clear,
            store.current_revision(),
            ReceiptKind::Marked(ShaclCause::Rebuild),
        );
        assert_receipt(&store, "Marked(Rebuild)");
    }
}

/// An empty stack without a reasoning certificate has nothing to clear.
#[test]
fn shacl_receipt_clear_of_an_empty_uncertified_stack_publishes_nothing() {
    let store = StoreService::new(with_gate(
        StoreConfig::in_memory(),
        ENFORCE,
        UndecidedPolicy::Refuse,
    ))
    .unwrap();
    let before = store.published_receipt();
    let basis = store.engine().snapshot();
    let (clear, recording) = Publication::record();
    let deleted = store.clear_inferred_recording(Some(&recording)).unwrap();
    assert_eq!(deleted, 0);
    assert_eq!(clear.effect(), WriteEffect::NothingPublished);
    assert_eq!(store.published_receipt(), before);
    assert!(Arc::ptr_eq(
        basis.certificate().unwrap(),
        store.engine().snapshot().certificate().unwrap()
    ));
}

/// A repeated import that changes no data publishes nothing, even with the same
/// progress observer. An early failure also has no publication of its own.
#[test]
fn shacl_receipt_reused_load_progress_has_no_previous_publication() {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreService::new(with_gate(
        StoreConfig::in_memory(),
        ENFORCE,
        UndecidedPolicy::Mark,
    ))
    .unwrap();
    let progress = LoadProgress::default();
    let mut request = load_file(dir.path(), DATA, false);
    let first = store.bulk_load_with(&request, &progress).unwrap();
    assert!(first.published);
    assert_eq!(progress.load_effect().revision(), Some(first.revision));
    let duplicate = store.bulk_load_with(&request, &progress).unwrap();
    assert!(!duplicate.published, "{duplicate:?}");
    assert_eq!(progress.load_effect(), WriteEffect::NothingPublished);
    request.files = vec![dir.path().join("absent.nt")];
    assert!(store.bulk_load_with(&request, &progress).is_err());
    assert_eq!(progress.completed_revision(), None);
    assert_eq!(progress.load_effect(), WriteEffect::NothingPublished);
}

/// The preflight repairs the closure before a refused candidate and installs its
/// own rebuild receipt in the current basis.
#[test]
fn shacl_receipt_preflight_survives_a_candidate_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        StoreService::new(with_gate(
            StoreConfig::in_memory(),
            ENFORCE,
            UndecidedPolicy::Mark,
        ))
        .unwrap(),
    );
    let reasoner = Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
        ReasoningMode::Rdfs,
    )));
    let pipeline = MutationPipeline::new(store.clone(), reasoner);
    let request = shapes_load(
        dir.path(),
        "<urn:S> a <http://www.w3.org/ns/shacl#PropertyShape> ;
          <http://www.w3.org/ns/shacl#path> \"bad\" .",
        DATA,
        false,
    );
    store.bulk_load(&request).unwrap();
    assert_receipt(&store, "Marked(Import)");
    assert!(
        write(
            &pipeline,
            SparqlUpdateRequest::new("INSERT DATA { <urn:new> <urn:p> <urn:o> }",)
        )
        .is_err()
    );
    assert_receipt(&store, "Marked(Rebuild)");
}

/// A rolled-back settings change re-settles the old reasoning with a rebuild
/// receipt, before the restored write path recertifies the basis.
#[test]
fn shacl_receipt_rollback_settle_installs_its_own_basis() {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreService::new(with_gate(
        StoreConfig::on_disk(dir.path().join("store")),
        ENFORCE,
        UndecidedPolicy::Mark,
    ))
    .unwrap();
    let catalog = crate::catalog::Catalog::open(store.clone(), disabled()).unwrap();
    store.bulk_load(&load_file(
        dir.path(),
        "<urn:a> a <urn:C> . <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> .",
        false,
    )).unwrap();
    let revision = store.current_revision();
    std::fs::create_dir(dir.path().join("store").join("reasoning.state.tmp")).unwrap();
    let observed = store.clone();
    crate::service::hooks::AFTER_RULES_REGISTERED.set(Some(Box::new(move || {
        assert_eq!(observed.current_revision(), revision + 2);
        assert_receipt(&observed, "Marked(Rebuild)");
    })));
    assert!(
        catalog
            .patch("nrese", |current| Ok(crate::catalog::RepositorySettings {
                reasoning: Some("rdfs".to_owned()),
                ..current.clone()
            }))
            .is_err()
    );
    crate::service::hooks::AFTER_RULES_REGISTERED.with_borrow(|hook| assert!(hook.is_none()));
    assert_eq!(store.current_revision(), revision + 2);
}

/// A settings-only patch republishes the basis at the same revision with the same reading.
#[test]
fn shacl_receipt_title_patch_keeps_the_reading_at_the_same_revision() {
    let store = StoreService::new(with_gate(
        StoreConfig::in_memory(),
        ENFORCE,
        UndecidedPolicy::Mark,
    ))
    .unwrap();
    let catalog = crate::catalog::Catalog::open(store.clone(), disabled()).unwrap();
    store.update_ungated(&data_insert()).unwrap();
    let before = store.current_revision();
    let (publication, recording) = Publication::record();
    catalog
        .patch_recording(
            "nrese",
            |current| {
                Ok(crate::catalog::RepositorySettings {
                    title: Some("New title".into()),
                    ..current.clone()
                })
            },
            recording,
        )
        .unwrap();
    assert_eq!(store.current_revision(), before);
    assert_publication(&publication, before, ReceiptKind::NotAWrite);
    assert_receipt(&store, "NotAWrite");
}

/// A shape edit checked in full over a store with an old finding, seeded with the gate off
/// and the store reopened, is checked under either policy (design 9a §5): the receipt
/// claims the edit's own check, not a clean store.
#[test]
fn shacl_receipt_shape_edit_with_an_existing_finding_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let shape = "<urn:bad> a <http://www.w3.org/ns/shacl#PropertyShape> ;
        <http://www.w3.org/ns/shacl#targetNode> <urn:named> ;
        <http://www.w3.org/ns/shacl#path> <urn:p> ;
        <http://www.w3.org/ns/shacl#minCount> 1 .";
    let request = shapes_load(dir.path(), shape, "", false);
    let mut config = with_gate(
        StoreConfig::on_disk(dir.path().join("store")),
        ShaclGate::Off,
        UndecidedPolicy::Mark,
    );
    StoreService::new(config.clone())
        .unwrap()
        .bulk_load(&request)
        .unwrap();
    config.shacl_gate = ENFORCE;
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        config.gates_undecided = policy;
        let store = Arc::new(StoreService::new(config.clone()).unwrap());
        let pipeline = MutationPipeline::new(store.clone(), Arc::new(disabled()));
        let before = store.current_revision();
        write(&pipeline, SparqlUpdateRequest::new(format!("INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ <urn:{policy:?}> a <http://www.w3.org/ns/shacl#NodeShape> }} }}"))).unwrap();
        assert_eq!(store.current_revision(), before + 1);
        assert_receipt(&store, "Checked");
    }
}

/// The store refuses import before opening the input, even outside HTTP and the CLI.
#[test]
fn shacl_receipt_store_refuses_import_before_reading_rdf() {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreService::new(with_gate(
        StoreConfig::in_memory(),
        ENFORCE,
        UndecidedPolicy::Refuse,
    ))
    .unwrap();
    let request = BulkLoadRequest {
        files: vec![dir.path().join("absent.nt")],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: None,
    };
    let error = store
        .bulk_load_with(&request, &LoadProgress::default())
        .unwrap_err();
    assert!(
        error.to_string().contains("gates.undecided = mark"),
        "{error}"
    );
}

/// A load installs its receipt with its data, and its duplicate leaves the previous
/// publication installed. A restart recovers the data with no gate decision held.
#[test]
fn shacl_receipt_import_and_restart_describe_their_own_publications() {
    let dir = tempfile::tempdir().unwrap();
    let request = load_file(dir.path(), DATA, false);
    let config = with_gate(
        StoreConfig::on_disk(dir.path().join("store")),
        ENFORCE,
        UndecidedPolicy::Mark,
    );
    let store = StoreService::new(config.clone()).unwrap();
    let before = store.current_revision();
    let first = store.bulk_load(&request).unwrap();
    assert!(first.published);
    assert_eq!(first.revision, before + 1);
    assert_receipt(&store, "Marked(Import)");
    let duplicate_progress = LoadProgress::default();
    let duplicate = store.bulk_load_with(&request, &duplicate_progress).unwrap();
    assert!(!duplicate.published);
    assert_eq!(duplicate.revision, first.revision);
    assert_eq!(
        duplicate_progress.load_effect(),
        WriteEffect::NothingPublished
    );
    drop(store);
    let reopened = StoreService::new(config).unwrap();
    assert_eq!(reopened.current_revision(), first.revision);
    assert_receipt(&reopened, "Unknown");
}

/// Replay and the replica's invalidation give every installed basis a replica receipt.
#[test]
fn shacl_receipt_replica_covers_invalidation_and_each_record() {
    let dir = tempfile::tempdir().unwrap();
    let primary = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
    let mut config = with_gate(
        StoreConfig::in_memory(),
        ShaclGate::Off,
        UndecidedPolicy::Mark,
    );
    config.replica = true;
    let replica = StoreService::new(config).unwrap();
    assert_receipt(&replica, "Unknown");
    replica.invalidate_reasoning().unwrap();
    assert_receipt(&replica, "Replica");
    for request in [shapes_insert(), data_insert()] {
        let before = replica.current_revision();
        primary.update_ungated(&request).unwrap();
        replica_batch(&replica, &primary, &StopSource::none());
        assert_eq!(replica.current_revision(), before + 1);
        assert_receipt(&replica, "Replica");
    }
}

/// Ungated internal writes follow the store's configured mode, including when the gate is on.
#[test]
fn shacl_receipt_ungated_writes_follow_the_store_mode() {
    for (gate, expected) in [(ShaclGate::Off, "Off"), (ENFORCE, "Marked(Ungated)")] {
        let store = StoreService::new(with_gate(
            StoreConfig::in_memory(),
            gate,
            UndecidedPolicy::Refuse,
        ))
        .unwrap();
        let before = store.current_revision();
        store.update_ungated(&data_insert()).unwrap();
        assert_eq!(store.current_revision(), before + 1);
        assert_receipt(&store, expected);
    }
}

/// A duplicate update is acknowledged at the installed revision and publishes no effect.
#[test]
fn shacl_receipt_duplicate_commit_publishes_nothing() {
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        let store = Arc::new(
            StoreService::new(with_gate(StoreConfig::in_memory(), ENFORCE, policy)).unwrap(),
        );
        store.update_ungated(&data_insert()).unwrap();
        let before = store.current_revision();
        let pipeline = MutationPipeline::new(store.clone(), Arc::new(disabled()));
        let ticket = MutationTicket::new();
        let answer = pipeline.apply(
            MutationCommand::Update(data_insert()),
            &Requester::all(),
            &ticket,
        );
        assert!(
            matches!(answer, Ok(crate::MutationCommitReport::Applied { revision }) if revision == before),
            "{policy:?}: {answer:?}"
        );
        assert_eq!(store.current_revision(), before);
        assert_eq!(ticket.write_effect(), crate::WriteEffect::NothingPublished);
    }
}

/// A refused unreasoned write keeps the installed closure current across a reopen.
#[test]
fn shacl_receipt_refusal_preserves_the_recovered_closure() {
    let dir = tempfile::tempdir().unwrap();
    let config = with_gate(
        StoreConfig::on_disk(dir.path().join("store")),
        ENFORCE,
        UndecidedPolicy::Refuse,
    );
    let program = ReasonerConfig::for_mode(ReasoningMode::Rdfs)
        .materialised_program()
        .unwrap();
    {
        let store = Arc::new(StoreService::new(config.clone()).unwrap());
        store.rematerialise(&program).unwrap();
        let before = store.current_revision();
        let pipeline = MutationPipeline::new(store.clone(), Arc::new(disabled()));
        let answer = write(&pipeline, data_insert());
        assert!(
            matches!(answer, Err(crate::MutationError::Rejected(_))),
            "{answer:?}"
        );
        assert_eq!(store.current_revision(), before);
        assert!(store.reasoning_is_current(&program));
    }
    let reopened = StoreService::new(config).unwrap();
    assert!(reopened.reasoning_is_current(&program));
}

/// A rebuild that installed its closure before its marker failed leaves a receipt
/// in the installed basis and carries the same receipt and revision in the error.
#[test]
fn shacl_receipt_rebuild_keeps_its_effect_after_marker_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreService::new(with_gate(
        StoreConfig::on_disk(dir.path().join("store")),
        ENFORCE,
        UndecidedPolicy::Mark,
    ))
    .unwrap();
    let request = load_file(
        dir.path(),
        "<urn:a> a <urn:C> . <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> .",
        false,
    );
    let load = store.bulk_load(&request).unwrap();
    let program = ReasonerConfig::for_mode(ReasoningMode::Rdfs)
        .materialised_program()
        .unwrap();
    let (publication, recording) = Publication::record();
    crate::metadata::tests::FAIL_DIR_SYNC.set(true);
    let result = store.rematerialise_recording(&program, nrese_reasoner::eval::NEVER, recording);
    crate::metadata::tests::FAIL_DIR_SYNC.set(false);
    let error = result.unwrap_err();
    assert!(
        matches!(error, crate::StoreError::Installed { .. }),
        "{error}"
    );
    assert_eq!(store.current_revision(), load.revision + 1);
    assert_publication(
        &publication,
        load.revision + 1,
        ReceiptKind::Marked(ShaclCause::Rebuild),
    );
    assert_receipt(&store, "Marked(Rebuild)");
}

fn assert_publication(publication: &Publication, revision: u64, kind: ReceiptKind) {
    let effect = publication.effect();
    assert!(
        matches!(effect, WriteEffect::Published { revision: at, receipt } if at == revision && receipt.kind() == kind),
        "{effect:?}"
    );
}

/// Spec (docs/ops/http-api.md): newly published shapes are either already counted
/// (pipeline) or pending (bulk and replica), at the same revision the reader sees.
#[test]
fn published_shapes_never_show_the_old_count() {
    for (path, expected) in [("pipeline", Some(1)), ("bulk", None), ("replica", None)] {
        let config = StoreConfig {
            replica: path == "replica",
            ..StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(config).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let observed = Arc::new(std::sync::OnceLock::new());
        let state = Arc::clone(&observed);
        let reader = Arc::clone(&store);
        let first = store.current_revision() + 1;
        let hook = move || state.set(reader.shacl_gate_state()).unwrap();
        match path {
            "pipeline" => {
                let reasoner =
                    ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
                let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
                after_publish(hook);
                pipeline
                    .apply(
                        MutationCommand::Update(shapes_insert()),
                        &Requester::all(),
                        &MutationTicket::new(),
                    )
                    .unwrap();
            }
            "bulk" => {
                after_publish(hook);
                store
                    .bulk_load(&shapes_load(dir.path(), SHAPE, "", false))
                    .unwrap();
            }
            "replica" => {
                let primary = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
                primary.update_ungated(&shapes_insert()).unwrap();
                after_publish(hook);
                replica_batch(&store, &primary, &StopSource::none());
            }
            _ => unreachable!(),
        }
        let state: &ShaclGateState = observed.get().expect("observed before returning");
        assert_eq!(state.shapes, expected, "{path}: {state:?}");
        assert_eq!(state.vacuous, expected.map(|_| false), "{path}");
        assert_eq!(state.view_revision, first, "{path}");
        assert_eq!(state.revision, first, "{path}");
        if expected.is_none() {
            assert_eq!(
                state.not_counted.as_deref(),
                Some("being compiled"),
                "{path}"
            );
        }
        assert_eq!(store.shacl_gate_state().shapes, Some(1), "{path}");
    }
}

/// Spec (docs/ops/http-api.md): the count names the latest shapes change, even
/// after a data-only publication or when a refresh sees a later data revision.
#[test]
fn the_shapes_revision_names_the_write_that_changed_the_shapes() {
    for path in [
        "append elsewhere",
        "replace with identical shapes",
        "data-only replica batch",
        "shapes followed by data in a replica batch",
        "data committed before ungated refresh",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = StoreConfig {
            replica: path.contains("replica batch"),
            ..StoreConfig::in_memory()
        };
        let store = Arc::new(StoreService::new(config).unwrap());
        let first = store.current_revision() + 1;
        match path {
            "append elsewhere" | "replace with identical shapes" => {
                store.update_ungated(&shapes_insert()).unwrap();
                let request = if path == "append elsewhere" {
                    load_file(dir.path(), DATA, false)
                } else {
                    shapes_load(dir.path(), SHAPE, DATA, true)
                };
                store.bulk_load(&request).unwrap();
            }
            "data-only replica batch" | "shapes followed by data in a replica batch" => {
                let primary = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
                primary.update_ungated(&shapes_insert()).unwrap();
                let stop = StopSource::none();
                if path == "data-only replica batch" {
                    replica_batch(&store, &primary, &stop);
                }
                primary.update_ungated(&data_insert()).unwrap();
                replica_batch(&store, &primary, &stop);
            }
            "data committed before ungated refresh" => {
                let writer = Arc::clone(&store);
                after_publish(move || {
                    writer.update_ungated(&data_insert()).unwrap();
                });
                store.update_ungated(&shapes_insert()).unwrap();
            }
            _ => unreachable!(),
        }
        let state = store.shacl_gate_state();
        assert_eq!(state.revision, first, "{path}: {state:?}");
        assert_eq!(state.view_revision, first + 1, "{path}");
        assert_eq!(state.shapes, Some(1), "{path}");
    }
}

/// Spec (docs/ops/http-api.md): a commit that changes the shapes graph beside the default
/// graph counts the shapes it leaves at its own revision, whether it adds or deletes shapes
/// or clears their graph; one whose shapes don't compile is refused whole.
#[test]
fn a_commit_to_the_default_graph_and_the_shapes_is_a_change_of_the_shapes() {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(disabled()));
    let beside = |data: &str, shapes: &str| {
        format!("DATA {{ {data} GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {shapes} }} }}")
    };
    let second = "<urn:second> a <http://www.w3.org/ns/shacl#NodeShape> .";
    for (update, left) in [
        (
            format!("INSERT {}", beside(DATA, &format!("{SHAPE} {second}"))),
            2,
        ),
        (format!("DELETE {}", beside(DATA, second)), 1),
        (
            format!("INSERT DATA {{ {DATA} }} ; CLEAR GRAPH <{DEFAULT_SHAPES_GRAPH}>"),
            0,
        ),
    ] {
        let before = store.current_revision();
        write(&pipeline, SparqlUpdateRequest::new(update.clone())).unwrap();
        let state = store.shacl_gate_state();
        assert_eq!(state.shapes, Some(left), "{update}: {state:?}");
        assert_eq!(state.revision, before + 1, "{update}");
    }

    let before = store.current_revision();
    let broken = "<urn:bad> a <http://www.w3.org/ns/shacl#PropertyShape> ; \
                  <http://www.w3.org/ns/shacl#path> \"bad\" .";
    let update = format!("INSERT {}", beside("<urn:t> <urn:p> <urn:o> .", broken));
    let refused = write(&pipeline, SparqlUpdateRequest::new(update));
    assert!(
        matches!(
            &refused,
            Err(crate::MutationError::Store {
                source: crate::StoreError::ShaclShapes(_),
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(store.current_revision(), before);
}

/// Spec (docs/ops/http-api.md): a malformed stored shape's diagnostic has a byte
/// bound, including when the shape IRI contains multibyte characters.
#[test]
fn the_kept_diagnostic_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let shape = format!(
        "<urn:{}> a <http://www.w3.org/ns/shacl#PropertyShape> ; \
         <http://www.w3.org/ns/shacl#path> \"bad\" .",
        "é".repeat(5120)
    );
    store
        .bulk_load(&shapes_load(dir.path(), &shape, "", false))
        .unwrap();
    let state = store.shacl_gate_state();
    assert_eq!(state.shapes, None, "{state:?}");
    assert_eq!(state.dont_compile(), state.not_counted.as_deref());
    let why = state.not_counted.unwrap();
    assert!(why.len() <= SHAPES_DIAGNOSTIC_BYTES, "{} bytes", why.len());
    assert!(why.contains("don't compile"), "{why}");
}

/// Spec (docs/ops/http-api.md): stopping after publication leaves the new cell
/// unfilled and visibly stopped. The next refresh counts the same shapes revision.
#[test]
fn stopped_writers_leave_the_shapes_for_the_next_refresh() {
    for path in ["replica", "bulk"] {
        let dir = tempfile::tempdir().unwrap();
        let store = StoreService::new(StoreConfig {
            replica: path == "replica",
            ..StoreConfig::in_memory()
        })
        .unwrap();
        let first = store.current_revision() + 1;
        let mut primary = None;
        if path == "bulk" {
            let progress = Arc::new(LoadProgress::default());
            let cancel = Arc::clone(&progress);
            after_publish(move || cancel.cancel());
            store
                .bulk_load_with(&shapes_load(dir.path(), SHAPE, "", false), &progress)
                .unwrap();
        } else {
            let source = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
            source.update_ungated(&shapes_insert()).unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            let stop = StopSource::new(Some(Arc::clone(&flag)), None);
            after_publish(move || flag.store(true, Ordering::Relaxed));
            replica_batch(&store, &source, &stop);
            primary = Some(source);
        }
        let state = store.shacl_gate_state();
        assert_eq!(state.shapes, None, "{path}: {state:?}");
        assert_eq!(state.vacuous, None, "{path}");
        assert_eq!(state.revision, first, "{path}");
        assert_eq!(state.dont_compile(), None, "{path}: only stopped");
        assert!(state.not_counted.unwrap().contains("stopped"), "{path}");
        if let Some(primary) = primary {
            primary.update_ungated(&data_insert()).unwrap();
            replica_batch(&store, &primary, &StopSource::none());
        } else {
            store
                .bulk_load(&load_file(dir.path(), DATA, false))
                .unwrap();
        }
        let state = store.shacl_gate_state();
        assert_eq!(state.shapes, Some(1), "{path}: {state:?}");
        assert_eq!(state.revision, first, "{path}");
        assert_eq!(state.not_counted, None, "{path}");
    }
}
