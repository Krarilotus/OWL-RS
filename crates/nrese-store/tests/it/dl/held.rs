//! Readiness under `owl2-dl` reads the OWL 2 DL verdict of the current version and never runs a
//! check: a clash only OWL 2 DL finds quarantines the store once a commit's gate or a read has
//! checked that version, and leaves with its repair (docs/spec/reasoning-semantics.md, the
//! `owl2-dl` row and "Consistency").

use nrese_reasoner::{ReasonerConfig, ReasoningMode};
use nrese_store::{DlConfig, DlConsistency, MutationPipeline, StoreConfig};

use super::consistency::EXISTENTIAL;
use super::{PREFIXES, insert, pipeline, pipeline_of, pipeline_with, update};

/// `:x` is an `:A`, which has an `:r` to a `:B` and only `:r`s to `:C`s, disjoint from `:B`: no
/// model, and no OWL 2 RL rule sees it.
fn clash() -> String {
    format!("{EXISTENTIAL} :x a :A .")
}

/// Whether the store is quarantined as `/readyz` reads it, after checking that the report
/// (`/dataset/info`) reads the same, and says `inconsistent` exactly then.
fn quarantined(dl: &MutationPipeline) -> bool {
    let store = dl.store();
    let readyz = store.is_quarantined();
    let report = store.publication_report();
    assert_eq!(readyz, report.quarantined, "readiness and the report");
    let word = report.claim.consistency().as_str();
    assert_eq!(readyz, word == "inconsistent", "the word: {word}");
    assert_eq!(word, store.consistency().as_str(), "the store's word");
    readyz
}

/// A read, which checks the version's consistency where it isn't known; its status's reasons.
fn read(dl: &MutationPipeline) -> String {
    super::queries::query(dl, "SELECT ?x { ?x a :B }")
        .1
        .reasons()
        .join("; ")
}

/// The clash loaded past the pipeline, then the inferences rebuilt (the rules find nothing).
fn loaded(dl: &MutationPipeline) {
    crate::support::load_past_the_pipeline(dl.store(), &format!("{PREFIXES}\n{}", clash()));
    let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl)
        .materialised_program()
        .expect("the OWL 2 RL closure");
    dl.store().rematerialise(program).expect("a rebuild");
}

/// Spec: "Data inconsistent before a commit is quarantined, not locked". A bulk-loaded clash
/// only OWL 2 DL finds leaves the store ready until a read checks the version; from that read
/// it is quarantined, and its reads name the OWL 2 DL clash, never the rules. The repair's
/// commit makes it ready and `consistent` again.
#[test]
fn a_clash_only_owl2_dl_finds_quarantines_the_store_once_checked() {
    let dl = pipeline();
    loaded(&dl);
    assert!(!quarantined(&dl), "before any check");
    let reads = [read(&dl), read(&dl)];
    assert!(quarantined(&dl), "after a read: {reads:?}");
    for reason in reads {
        assert!(
            reason.contains("the data is inconsistent under OWL 2 DL, so it entails every answer")
                && !reason.contains("rules found"),
            "a read names the OWL 2 DL clash alone: {reason}"
        );
    }
    update(&dl, "DELETE DATA { :x a :A . }").expect("the repair");
    assert!(!quarantined(&dl), "after the repair");
    assert_eq!(dl.store().consistency().as_str(), "consistent");
}

/// Spec: as above: a commit on data with the clash is accepted, and the verdict its gate
/// records quarantines the store from its version: also where it changes nothing (it inserts a
/// statement already there), and where no read has checked the version.
#[test]
fn a_commit_accepted_on_inconsistent_data_leaves_the_store_quarantined() {
    for data in [":z a :C .", ":x a :A ."] {
        let dl = pipeline();
        loaded(&dl);
        assert!(!quarantined(&dl), "setup: not checked yet");
        insert(&dl, data).expect("accepted on inconsistent data");
        assert!(quarantined(&dl), "after {data}");
    }
}

/// The verdict lives in memory: a release that keeps it across a restart changes this test. So
/// after a restart the store is ready with no OWL 2 DL verdict until the first read checks the
/// version again.
#[test]
fn after_a_restart_the_clash_quarantines_from_the_first_read() {
    let dir = tempfile::tempdir().expect("a directory");
    let config = || StoreConfig::on_disk(dir.path());
    {
        let dl = pipeline_of(config());
        loaded(&dl);
        read(&dl);
        assert!(quarantined(&dl), "before the restart");
    }
    let dl = pipeline_of(config());
    assert!(!quarantined(&dl), "after the restart");
    let verdict = dl.store().publication_report().claim.dl_verdict().cloned();
    assert_eq!(verdict, None, "after the restart");
    read(&dl);
    assert!(quarantined(&dl), "after the first read");
}

/// Spec: the `owl2-dl` row, "An undecided check accepts the commit and leaves `dl.consistency`
/// `unknown`": an `unknown` OWL 2 DL verdict doesn't quarantine.
#[test]
fn an_unknown_owl2_dl_verdict_does_not_quarantine() {
    let dl = pipeline_with(DlConfig {
        consistency: DlConsistency::Off,
        ..DlConfig::default()
    });
    insert(&dl, &clash()).expect("not checked");
    let verdict = dl.store().dl().status().expect("a DL status").consistency;
    assert_eq!(verdict.verdict.as_str(), "unknown", "setup: {verdict:?}");
    read(&dl);
    assert!(!quarantined(&dl));
}

/// Spec: the `owl2-dl` row: read replicas serve the version they have applied and their
/// consistency is `unknown`. A replica of data with a clash only OWL 2 DL finds, read through
/// the DL path, is never quarantined by it.
#[test]
fn a_replica_is_never_quarantined_by_an_owl2_dl_verdict() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().expect("dir"));
    let [primary_dir, image, replica_dir] = &dirs;
    let primary =
        nrese_store::StoreService::new(StoreConfig::on_disk(primary_dir.path())).expect("primary");
    crate::support::load_past_the_pipeline(&primary, &format!("{PREFIXES}\n{}", clash()));
    let manifest = primary.backup_image(image.path()).expect("image");
    let file = image.path().join(&manifest.file);
    nrese_store::image_backup::place_image(&file, manifest, replica_dir.path(), None)
        .expect("placed");
    drop(primary);
    let dl = pipeline_of(StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(replica_dir.path())
    });
    let reasons = read(&dl);
    let verdict = dl.store().publication_report().claim.dl_verdict().cloned();
    assert!(!quarantined(&dl), "its read: {reasons}; {verdict:?}");
}
