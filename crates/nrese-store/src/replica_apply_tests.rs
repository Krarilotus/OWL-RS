//! Spec (`StoreService::apply_replication_log`, `StoreConfig::replica`): a primary's log is
//! applied only on a read replica. A store that isn't one refuses a genuine batch before
//! anything changes: its revision, its contents, its reasoning marker and its SHACL receipt
//! stay as they were. A replica applies the same batch as before, each record published as
//! `Replica`, and one stopped between records keeps the records before the stop and no more.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_exec::stop::StopSource;
use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use super::hooks;
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, ReceiptKind, Requester, SparqlQueryRequest,
    SparqlUpdateRequest, StoreConfig, StoreError, StoreService,
};

const PREFIXES: &str = "PREFIX : <urn:case:> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// A commit through the mutation pipeline, with no reasoning.
fn update(store: &Arc<StoreService>, data: &str) {
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    MutationPipeline::new(Arc::clone(store), Arc::new(reasoner))
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!(
                "{PREFIXES} INSERT DATA {{ {data} }}"
            ))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .expect(data);
}

fn holds(store: &StoreService, pattern: &str) -> bool {
    let query = SparqlQueryRequest::all(format!("{PREFIXES} ASK {{ {pattern} }}"));
    let answer = store.execute_query(&query).expect("query");
    let payload: serde_json::Value = serde_json::from_slice(&answer.payload).expect("ASK JSON");
    payload["boolean"].as_bool().expect("an ASK answer")
}

fn receipt(store: &StoreService) -> ReceiptKind {
    store.published_receipt().kind()
}

/// A writable store with data and its RDFS closure, so its reasoning marker is on disk; a
/// second store opened from its image at the same revision, which commits one more statement
/// and serves that record as a primary's log.
struct Case {
    image: tempfile::TempDir,
    writable_dir: tempfile::TempDir,
    _primary_dir: tempfile::TempDir,
    writable: Arc<StoreService>,
    batch: nrese_engine::LogBatch,
    after: u64,
}

fn case() -> Case {
    let (image, writable_dir, primary_dir) = (
        tempfile::tempdir().expect("image directory"),
        tempfile::tempdir().expect("writable directory"),
        tempfile::tempdir().expect("primary directory"),
    );
    let writable =
        Arc::new(StoreService::new(StoreConfig::on_disk(writable_dir.path())).expect("writable"));
    update(&writable, ":a a :Dog . :Dog rdfs:subClassOf :Animal .");
    writable.use_reasoning_rules(Some(Ruleset::Rdfs.into()));
    writable.rematerialise(Ruleset::Rdfs).expect("closure");
    assert!(holds(&writable, ":a a :Animal"), "the closure");
    writable.backup_image(image.path()).expect("image");
    crate::restore_image(image.path(), primary_dir.path()).expect("restore the primary");
    let primary = Arc::new(
        StoreService::new(StoreConfig::on_disk(primary_dir.path())).expect("primary open"),
    );
    let after = writable.current_revision();
    assert_eq!(primary.current_revision(), after, "the image's revision");
    update(&primary, ":s :p :o .");
    let batch = primary.replication_log(after, usize::MAX).expect("log");
    assert_eq!(batch.records, 1, "one record after the image");
    Case {
        image,
        writable_dir,
        _primary_dir: primary_dir,
        writable,
        batch,
        after,
    }
}

/// Parent failure: a writable store given a genuine record of another store's log is refused,
/// and nothing of it is applied or invalidated.
#[test]
fn a_store_that_is_not_a_replica_refuses_a_log_and_keeps_its_state() {
    let case = case();
    let store = &case.writable;
    let marker = case.writable_dir.path().join(super::REASONING_MARKER);
    let marker_bytes = || std::fs::read(&marker).ok();
    let state = || store.reasoning_state().map(|state| state.to_text());
    let (marker_before, state_before, receipt_before) = (marker_bytes(), state(), receipt(store));
    assert!(marker_before.is_some(), "the closure's marker");
    assert!(state_before.is_some(), "the closure is certified");
    let result = store.apply_replication_log(
        &case.batch.frames,
        &case.batch.expectation(case.after),
        &StopSource::none(),
    );
    assert!(
        matches!(result, Err(StoreError::NotAReplica)),
        "applied on a writable store: {result:?}"
    );
    assert_eq!(store.current_revision(), case.after, "revision");
    assert!(!holds(store, ":s :p :o"), "the record's statement");
    assert!(holds(store, ":a a :Dog"), "its own statement");
    assert!(holds(store, ":a a :Animal"), "its own inference");
    assert_eq!(
        marker_bytes(),
        marker_before,
        "the reasoning marker on disk"
    );
    assert_eq!(state(), state_before, "the reasoning record");
    assert_eq!(receipt(store), receipt_before, "the receipt");
}

/// Control: the same batch on a read replica opened from the same image applies, published
/// as `Replica`.
#[test]
fn a_replica_applies_the_same_log() {
    let case = case();
    let replica_dir = tempfile::tempdir().expect("replica directory");
    crate::restore_image(case.image.path(), replica_dir.path()).expect("restore the replica");
    let replica = StoreService::new(StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(replica_dir.path())
    })
    .expect("replica open");
    assert_eq!(replica.current_revision(), case.after);
    let applied = replica
        .apply_replication_log(
            &case.batch.frames,
            &case.batch.expectation(case.after),
            &StopSource::none(),
        )
        .expect("applied on the replica");
    assert_eq!((applied.revision, applied.stopped), (case.after + 1, false));
    assert_eq!(replica.current_revision(), case.after + 1);
    assert!(holds(&replica, ":s :p :o"), "the record's statement");
    assert_eq!(receipt(&replica), ReceiptKind::Replica);
}

/// A replica's apply stopped after the first of two records keeps that record, published as
/// `Replica`, and publishes nothing of the second.
#[test]
fn a_replica_stopped_after_one_record_keeps_it_and_no_more() {
    let dir = tempfile::tempdir().expect("primary directory");
    let primary = Arc::new(StoreService::new(StoreConfig::on_disk(dir.path())).expect("primary"));
    let replica = StoreService::new(StoreConfig {
        replica: true,
        ..StoreConfig::in_memory()
    })
    .expect("replica");
    let after = replica.current_revision();
    assert_eq!(primary.current_revision(), after);
    update(&primary, ":first :p :o .");
    update(&primary, ":second :p :o .");
    let batch = primary.replication_log(after, usize::MAX).expect("log");
    assert_eq!(batch.records, 2);
    let flag = Arc::new(AtomicBool::new(false));
    let stop = StopSource::new(Some(Arc::clone(&flag)), None);
    // The first record has passed its stop check: the stop fires before the second's.
    hooks::REPLICA_RECORD.with_borrow_mut(|slot| {
        let fire = move || flag.store(true, Ordering::Relaxed);
        assert!(slot.replace(Box::new(fire)).is_none());
    });
    let applied = replica
        .apply_replication_log(&batch.frames, &batch.expectation(after), &stop)
        .expect("the first record");
    assert_eq!((applied.revision, applied.stopped), (after + 1, true));
    assert_eq!(replica.current_revision(), after + 1);
    assert!(holds(&replica, ":first :p :o"), "the first record");
    assert!(!holds(&replica, ":second :p :o"), "the second record");
    assert_eq!(receipt(&replica), ReceiptKind::Replica);
}
