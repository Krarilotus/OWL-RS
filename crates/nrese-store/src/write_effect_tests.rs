//! What a failed write tells its caller: nothing changed, the change is installed and a later
//! step failed, or it is unknown. Each test reads the store first, then the answer.

use std::cell::Cell;
use std::io::ErrorKind;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use nrese_engine::EngineError;
use nrese_engine::fault_points::{BulkInstallFailure, fail_dir_sync_of};
use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use tempfile::TempDir;

use crate::metadata::tests::FAIL_DIR_SYNC;
use crate::service::hooks;
use crate::{
    BulkLoadRequest, GraphTarget, InvalidStatements, LoadProgress, MutationCommand, MutationError,
    MutationPipeline, MutationTicket, Readmission, Requester, SparqlUpdateRequest, StoreConfig,
    StoreError, StoreService, WriteEffect,
};

const TYPE: &str = "<http://www.w3.org/1999/02/22-rdf-syntax-ns#type>";
const FIDO: &str = "<http://example.org/fido> a <http://example.org/Dog>";
const REX: &str = "<http://example.org/rex> a <http://example.org/Dog>";

fn dog(name: &str) -> String {
    format!("<http://example.org/{name}> {TYPE} <http://example.org/Dog> .\n")
}

/// `fido` is a dog, and dogs are animals: a rebuild infers a statement, so it installs a
/// revision of its own.
fn inferring() -> String {
    let subclass = "<http://www.w3.org/2000/01/rdf-schema#subClassOf>";
    format!(
        "{}<http://example.org/Dog> {subclass} <http://example.org/Animal> .\n",
        dog("fido")
    )
}

/// `x` is in two disjoint classes.
fn clash() -> String {
    format!(
        "<http://example.org/A> <http://www.w3.org/2002/07/owl#disjointWith> <http://example.org/B> .\n\
         <http://example.org/x> {TYPE} <http://example.org/A> .\n\
         <http://example.org/x> {TYPE} <http://example.org/B> .\n"
    )
}

fn open(dir: &TempDir) -> Arc<StoreService> {
    Arc::new(StoreService::new(StoreConfig::on_disk(root(dir))).expect("open store"))
}

fn root(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("store")
}

fn request(dir: &Path, data: &str, invalid: InvalidStatements) -> BulkLoadRequest {
    let file = dir.join("data.nt");
    std::fs::write(&file, data).expect("write data");
    BulkLoadRequest {
        files: vec![file],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: Some(invalid),
    }
}

fn load(store: &StoreService, dir: &TempDir, data: &str) {
    let request = request(dir.path(), data, InvalidStatements::Quarantine);
    store.bulk_load(&request).expect("seed load");
}

fn pipeline(store: &Arc<StoreService>, mode: ReasoningMode) -> MutationPipeline {
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
    MutationPipeline::new(Arc::clone(store), Arc::new(reasoner))
}

fn update(
    pipeline: &MutationPipeline,
    ticket: &MutationTicket,
    text: &str,
) -> Result<crate::MutationCommitReport, MutationError> {
    let command = MutationCommand::Update(SparqlUpdateRequest::new(text));
    pipeline.apply(command, &Requester::all(), ticket)
}

fn holds(store: &StoreService, pattern: &str) -> bool {
    let answer = store
        .execute_query_str(&format!("ASK {{ {pattern} }}"))
        .expect("ask");
    String::from_utf8_lossy(&answer.payload).contains("true")
}

fn says_installed(error: &impl std::fmt::Display, revision: u64) {
    let told = error.to_string();
    assert!(
        told.contains(&format!("published at revision {revision}")),
        "the error must say that revision {revision} is installed: {told}"
    );
}

/// Makes the step after this thread's next commit fail, and gives the revision that commit
/// installed, read from the store before that step.
fn fail_the_later_step(store: &Arc<StoreService>) -> Rc<Cell<u64>> {
    let (served, installed) = (Arc::clone(store), Rc::new(Cell::new(0)));
    let seen = Rc::clone(&installed);
    hooks::BEFORE_REVALIDATION.set(Some(Box::new(move || {
        seen.set(served.current_revision());
        FAIL_DIR_SYNC.set(true);
    })));
    installed
}

/// What a panic said; `None` where nothing panicked.
#[cfg(debug_assertions)]
pub(crate) fn panic_text(run: impl FnOnce()) -> Option<String> {
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err()?;
    let text = caught.downcast_ref::<&str>().map(|text| (*text).to_owned());
    text.or_else(|| caught.downcast_ref::<String>().cloned())
}

/// An I/O error before a load's install (its old reasoning marker can't be removed durably):
/// the store is as it was, and the error claims no install.
#[test]
fn a_load_that_fails_before_its_install_changed_nothing() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &dog("fido"));
    store.rematerialise(Ruleset::Rdfs).expect("rematerialise");
    let before = store.current_revision();
    let progress = LoadProgress::default();
    let request = request(dir.path(), &dog("rex"), InvalidStatements::Strict);

    FAIL_DIR_SYNC.set(true);
    let result = store.bulk_load_with(&request, &progress);
    FAIL_DIR_SYNC.set(false);

    assert_eq!(store.current_revision(), before);
    assert!(holds(&store, FIDO) && !holds(&store, REX));
    assert_eq!(progress.load_effect(), WriteEffect::NothingPublished);
    let error = result.expect_err("the load fails");
    assert!(
        matches!(error, StoreError::Engine(EngineError::Io(_))),
        "{error:?}"
    );
}

/// The same kind of error after a load's install: the store holds the data, and the error says
/// so with the revision. Its kind alone can't tell the two apart.
#[test]
fn a_load_that_fails_after_its_install_names_the_revision() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    let revision = store.current_revision() + 1;
    let request = request(dir.path(), &dog("rex"), InvalidStatements::Strict);

    let _fault = BulkInstallFailure::arm(&root(&dir));
    let result = store.bulk_load(&request);

    assert_eq!(store.current_revision(), revision);
    assert!(holds(&store, REX));
    says_installed(&result.expect_err("the load fails"), revision);
}

/// A load whose checkpoint is in place but not made durable: the old data is served, and the
/// error is the engine's own word that the outcome is unknown.
#[test]
fn a_load_whose_commit_is_uncertain_is_told_as_unknown() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &dog("fido"));
    let before = store.current_revision();
    let request = request(dir.path(), &dog("rex"), InvalidStatements::Strict);

    fail_dir_sync_of(Some((&root(&dir), ErrorKind::Other)));
    let result = store.bulk_load(&request);
    fail_dir_sync_of(None);

    assert_eq!(store.current_revision(), before);
    assert!(holds(&store, FIDO) && !holds(&store, REX));
    let error = result.expect_err("the load fails");
    assert!(
        matches!(error, StoreError::Engine(EngineError::CommitUnsettled { revision }) if revision == before + 1),
        "{error:?}"
    );
}

/// Spec (docs/design/quarantine.md, sections 1 and 3): the statements a load couldn't read are
/// kept for review with the load. A load whose checkpoint is in place but not made durable is
/// told as unknown; where the next open finds the load in the store, its left-out statement is
/// listed there too.
#[test]
fn a_load_found_after_an_unknown_outcome_keeps_its_left_out_statements() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &dog("fido"));
    let data = format!("{}not a statement\n", dog("rex"));
    let request = request(dir.path(), &data, InvalidStatements::Quarantine);

    fail_dir_sync_of(Some((&root(&dir), ErrorKind::Other)));
    let result = store.bulk_load(&request);
    fail_dir_sync_of(None);
    assert!(
        matches!(
            result,
            Err(StoreError::Engine(EngineError::CommitUnsettled { .. }))
        ),
        "the set-up: told as unknown: {result:?}"
    );
    drop(store);

    let store = open(&dir);
    assert!(
        holds(&store, REX),
        "the set-up: the next open finds the load"
    );
    let listed = store.quarantine().list(&Default::default()).expect("list");
    assert_eq!(
        listed.len(),
        1,
        "the load's left-out statement after the open: {listed:#?}"
    );
}

/// Spec (docs/design/quarantine.md, section 3): a load in the store lists what it left out. A
/// load installed whose later step fails says so with its revision; its left-out statement is
/// listed at once and after a restart.
#[test]
fn a_load_that_fails_after_its_install_keeps_its_left_out_statements() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    let revision = store.current_revision() + 1;
    let data = format!("{}not a statement\n", dog("rex"));
    let request = request(dir.path(), &data, InvalidStatements::Quarantine);

    let fault = BulkInstallFailure::arm(&root(&dir));
    let result = store.bulk_load(&request);
    drop(fault);
    assert!(holds(&store, REX), "the set-up: the load is installed");
    says_installed(&result.expect_err("the load fails"), revision);
    let listed =
        |store: &Arc<StoreService>| store.quarantine().list(&Default::default()).expect("list");
    assert_eq!(listed(&store).len(), 1, "at once: {:#?}", listed(&store));
    drop(store);
    let store = open(&dir);
    assert_eq!(
        listed(&store).len(),
        1,
        "after a restart: {:#?}",
        listed(&store)
    );
}

/// An I/O error before an update's commit (the marker of reasoning it doesn't maintain can't be
/// removed durably): the store is as it was, and the error claims no install.
#[test]
fn an_update_that_fails_before_its_install_changed_nothing() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &dog("fido"));
    store.rematerialise(Ruleset::Rdfs).expect("rematerialise");
    let before = store.current_revision();
    let pipeline = pipeline(&store, ReasoningMode::Disabled);
    let ticket = MutationTicket::new();

    FAIL_DIR_SYNC.set(true);
    let result = update(&pipeline, &ticket, &format!("INSERT DATA {{ {REX} }}"));
    FAIL_DIR_SYNC.set(false);

    assert_eq!(store.current_revision(), before);
    assert!(!holds(&store, REX));
    assert_eq!(ticket.write_effect(), WriteEffect::NothingPublished);
    let error = result.expect_err("the update fails");
    assert!(
        matches!(
            error,
            MutationError::Store {
                source: StoreError::Io(_),
                ..
            }
        ),
        "{error:?}"
    );
}

/// A repair of an inconsistent store commits, then the check of the whole store after it
/// fails: the repair is in the store, and its caller is told so, with the repair's revision.
#[test]
fn an_update_stays_a_success_where_the_check_after_it_fails() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &clash());
    store.rematerialise(Ruleset::Owl2Rl).expect("rematerialise");
    assert!(store.is_quarantined());
    let pipeline = pipeline(&store, ReasoningMode::Owl2Rl);
    let clashing = "<http://example.org/x> a <http://example.org/B>";
    let delete = format!("DELETE DATA {{ {clashing} }}");

    let installed = fail_the_later_step(&store);
    let result = update(&pipeline, &MutationTicket::new(), &delete);
    hooks::BEFORE_REVALIDATION.set(None);
    FAIL_DIR_SYNC.set(false);

    assert!(!holds(&store, clashing));
    let report = result.expect("the update is in");
    assert!(
        matches!(
            report,
            crate::MutationCommitReport::Applied { revision } if revision == installed.get()
        ),
        "{report:?}"
    );
}

/// The first update after a load rebuilds the inferences, and that rebuild's outcome is
/// uncertain: the update is not in the store, and it is told as unknown.
#[test]
fn an_update_whose_rebuild_is_uncertain_is_told_as_unknown() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &inferring());
    let before = store.current_revision();
    let pipeline = pipeline(&store, ReasoningMode::Rdfs);

    fail_dir_sync_of(Some((&root(&dir), ErrorKind::Other)));
    let result = update(
        &pipeline,
        &MutationTicket::new(),
        &format!("INSERT DATA {{ {REX} }}"),
    );
    fail_dir_sync_of(None);

    assert_eq!(store.current_revision(), before);
    assert!(!holds(&store, REX));
    let error = result.expect_err("the update fails");
    assert!(
        matches!(
            error,
            MutationError::Store {
                source: StoreError::Engine(EngineError::CommitUnsettled { .. }),
                ..
            }
        ),
        "{error:?}"
    );
}

/// The rebuild before an update installs its inferences and then fails: the update itself
/// changed nothing, so its error claims no install.
#[test]
fn an_update_refused_after_its_rebuild_claims_no_install() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &inferring());
    let before = store.current_revision();
    let pipeline = pipeline(&store, ReasoningMode::Rdfs);
    let ticket = MutationTicket::new();

    FAIL_DIR_SYNC.set(true);
    let result = update(&pipeline, &ticket, &format!("INSERT DATA {{ {REX} }}"));
    FAIL_DIR_SYNC.set(false);

    assert!(store.current_revision() > before, "the rebuild installed");
    assert!(!holds(&store, REX));
    assert_eq!(ticket.write_effect(), WriteEffect::NothingPublished);
    let told = result.expect_err("the update fails").to_string();
    assert!(!told.contains("published"), "{told}");
}

/// A quarantined statement is admitted into an inconsistent store, and the check after that
/// commit fails: the statement is in the store and no longer open, and its caller is told so,
/// with the revision.
#[test]
fn a_readmission_is_resolved_where_the_check_after_it_fails() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, &format!("{}not a statement\n", clash()));
    store.rematerialise(Ruleset::Owl2Rl).expect("rematerialise");
    let quarantine = store.quarantine();
    let open = quarantine.list(&Default::default()).expect("list");
    assert_eq!((open.len(), quarantine.open_count()), (1, 1));
    let pipeline = pipeline(&store, ReasoningMode::Owl2Rl);
    let ticket = MutationTicket::new();
    let readmission = Readmission {
        text: Some(dog("rex")),
        ..Default::default()
    };

    let installed = fail_the_later_step(&store);
    let id = &open[0].statement.id;
    let result = crate::readmit(&pipeline, &Requester::all(), &ticket, id, &readmission);
    hooks::BEFORE_REVALIDATION.set(None);
    FAIL_DIR_SYNC.set(false);

    assert!(holds(&store, REX));
    assert_eq!(quarantine.open_count(), 0, "the statement is resolved");
    let again = crate::readmit(
        &pipeline,
        &Requester::all(),
        &MutationTicket::new(),
        id,
        &readmission,
    );
    assert!(again.is_err(), "it can't be admitted twice: {again:?}");
    let resolution = result.expect("the statement is in");
    assert!(
        matches!(
            resolution.outcome,
            crate::quarantine::Outcome::Readmitted { revision } if revision == installed.get()
        ),
        "{resolution:?}"
    );
    drop((pipeline, store));
    let store = self::open(&dir);
    assert!(
        holds(&store, REX) && store.quarantine().open_count() == 0,
        "reopened"
    );
}

/// A ticket serves one write. Used again, or as a clone, it is refused before anything of the
/// second write is read, and the first one's revision proves nothing for it: a statement given
/// to a readmission so stays open and out of the data, after a reopen too.
#[test]
fn a_used_ticket_is_refused_and_proves_nothing_for_a_second_write() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    load(&store, &dir, "not a statement\n");
    let open = store.quarantine().list(&Default::default()).expect("list");
    let pipeline = pipeline(&store, ReasoningMode::Disabled);
    let ticket = MutationTicket::new();
    let insert = |pattern: &str| format!("INSERT DATA {{ {pattern} }}");
    update(&pipeline, &ticket, &insert(FIDO)).expect("the ticket's own write");
    let readmission = Readmission {
        text: Some(dog("rex")),
        ..Default::default()
    };
    let (all, id) = (Requester::all(), &open[0].statement.id);
    let answers = [
        crate::readmit(&pipeline, &all, &ticket.clone(), id, &readmission).map(drop),
        update(&pipeline, &ticket, &insert(REX)).map(drop),
        update(&pipeline, &ticket, "not an update").map(drop),
    ];
    let untouched = |store: &StoreService| {
        assert_eq!(store.quarantine().open_count(), 1, "the statement is open");
        assert!(holds(store, FIDO) && !holds(store, REX));
    };
    untouched(&store);
    for answer in answers {
        let told = answer.expect_err("the ticket was used");
        let MutationError::Store { source, .. } = &told else {
            panic!("{told:?}");
        };
        assert!(source.is_request_error(), "{told:?}");
        assert!(told.to_string().contains("ticket"), "{told}");
    }
    drop((pipeline, store));
    untouched(&self::open(&dir));
}

/// Namespaces in place that may not last are told as unknown, not as an I/O error.
#[test]
fn a_namespace_that_may_not_last_is_told_as_unknown() {
    let dir = TempDir::new().expect("dir");
    let store = open(&dir);
    FAIL_DIR_SYNC.set(true);
    let told = store.namespaces().set("ex", "http://example.org/");
    FAIL_DIR_SYNC.set(false);
    let told = told.expect_err("the sync fails").to_string();
    assert!(
        told.contains("unknown until the store is opened again"),
        "{told}"
    );
}

/// The worker of a rebuild or of a settings change whose client is gone ends as any other: it
/// reads its record itself, so nobody else has to.
#[cfg(debug_assertions)]
#[test]
fn a_write_whose_client_is_gone_ends_quietly() {
    let nobody = || {
        let (answer, record) = crate::Publication::record();
        drop(answer);
        record
    };
    let rebuild = || {
        let store = StoreService::new(StoreConfig::in_memory()).expect("store");
        store
            .rematerialise_recording(Ruleset::Rdfs, nrese_reasoner::eval::NEVER, nobody())
            .expect("rebuilt");
        store.rematerialise(Ruleset::Rdfs).expect("rebuilt");
        store.clear_inferred().expect("cleared");
    };
    let settings = || {
        let store = StoreService::new(StoreConfig::in_memory()).expect("store");
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
        let catalog = crate::catalog::Catalog::open(store, reasoner).expect("catalog");
        let titled = |current: &crate::catalog::RepositorySettings| {
            Ok(crate::catalog::RepositorySettings {
                title: Some("New".to_owned()),
                ..current.clone()
            })
        };
        catalog
            .patch_recording("nrese", titled, nobody())
            .expect("changed");
    };
    assert_eq!(panic_text(rebuild), None, "a rebuild");
    assert_eq!(panic_text(settings), None, "a settings change");
}

/// A write route that installs and never reads its publication record would tell a later
/// failure as if nothing had changed. Any test that runs such a route fails, with no list of
/// routes: here one that forgets, though its client looks, and the same one reading its record.
#[cfg(debug_assertions)]
#[test]
fn a_route_that_never_reads_its_record_fails_the_test_that_runs_it() {
    let route = |reads: bool| {
        let store = StoreService::new(StoreConfig::in_memory()).expect("store");
        let receipt = store.published_receipt();
        let (answer, record) = crate::Publication::record();
        let mut tx = store.engine().transaction();
        let node = || nrese_rdf::NamedNode::new_unchecked("http://example.org/a");
        let graph = nrese_rdf::GraphName::DefaultGraph;
        tx.insert(nrese_rdf::Quad::new(node(), node(), node(), graph).as_ref());
        tx.note_publication(record.note(receipt));
        tx.commit().expect("commit");
        assert_eq!(answer.effect().revision(), Some(1));
        if reads {
            record.told(Ok(())).expect("nothing failed");
        }
    };
    let forgets = panic_text(|| route(false)).unwrap_or_default();
    assert!(forgets.contains("never read its record"), "{forgets:?}");
    assert_eq!(panic_text(|| route(true)), None);
}

/// A store on disk that holds [`inferring`]'s data and its RDFS closure, opened again and its
/// next commit cut off: the record is written, the sync after it fails. Gives what that commit
/// was told.
fn cut_off(dir: &TempDir) -> (Arc<StoreService>, MutationError) {
    {
        let store = open(dir);
        load(&store, dir, &inferring());
        store.rematerialise(Ruleset::Rdfs).expect("rematerialise");
    }
    let store = open(dir);
    let pipeline = pipeline(&store, ReasoningMode::Rdfs);
    // The names an open leaves pending are synced by its first commit, after the record.
    fail_dir_sync_of(Some((&root(dir).join("wal"), ErrorKind::Other)));
    let told = update(
        &pipeline,
        &MutationTicket::new(),
        &format!("INSERT DATA {{ {REX} }}"),
    );
    fail_dir_sync_of(None);
    (store, told.expect_err("the commit is cut off"))
}

/// An update whose log record is written but not known to last: the old data is served, the
/// error says the outcome is unknown, and a reopen finds the update.
#[test]
fn an_update_cut_off_in_the_log_is_told_as_unknown() {
    let dir = TempDir::new().expect("dir");
    let (store, told) = cut_off(&dir);
    assert!(!holds(&store, REX), "not served");
    assert!(
        matches!(
            told,
            MutationError::Store {
                source: StoreError::Engine(EngineError::CommitUnsettled { .. }),
                ..
            }
        ),
        "{told:?}"
    );
    drop(store);
    assert!(holds(&open(&dir), REX), "recovered");
}

/// After an unknown outcome every write is refused until a reopen, before it touches a file:
/// the record of the reasoning on disk stays, which a write without reasoning, a load and an
/// invalidation each remove first.
#[test]
fn after_an_unknown_outcome_no_write_touches_the_reasoning_record() {
    let dir = TempDir::new().expect("dir");
    let (store, _) = cut_off(&dir);
    let marker = root(&dir).join("reasoning.state");
    assert!(marker.exists(), "the setup");
    let unreasoned = pipeline(&store, ReasoningMode::Disabled);
    let insert = format!("INSERT DATA {{ {REX} }}");
    let request = request(dir.path(), &dog("rex"), InvalidStatements::Quarantine);
    let source = |error| match error {
        MutationError::Store { source, .. } => source,
        other => panic!("{other:?}"),
    };
    let answers = [
        (
            "an update",
            update(&unreasoned, &MutationTicket::new(), &insert)
                .map(drop)
                .map_err(source),
        ),
        ("a load", store.bulk_load(&request).map(drop)),
        ("an invalidation", store.invalidate_reasoning()),
        ("a clear", store.clear_inferred().map(drop)),
        ("a rebuild", store.rematerialise(Ruleset::Rdfs).map(drop)),
    ];
    for (what, answer) in answers {
        assert!(marker.exists(), "{what} removed the record");
        assert!(
            matches!(answer, Err(StoreError::Engine(EngineError::WalPoisoned))),
            "{what}: {answer:?}"
        );
    }
}

/// Another thread holds the writer slot: an invalidation asked for on a Rayon pool thread is
/// refused (`EngineError::SlotBusy`), and the record of the reasoning on disk stays; so is a
/// read replica's apply of its primary's log, which invalidates first where such a record is
/// left. Waiting could hang, and an answer isn't a panic. With the slot free the invalidation
/// succeeds there, and the record goes.
#[test]
fn an_invalidation_on_a_pool_thread_is_refused_while_the_slot_is_held() {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build();
    let pool = pool.expect("a pool");
    let busy = |answer: &Result<(), StoreError>| {
        matches!(answer, Err(StoreError::Engine(EngineError::SlotBusy(_))))
    };
    for replica in [false, true] {
        let dir = TempDir::new().expect("dir");
        let primary = open(&dir);
        load(&primary, &dir, &inferring());
        primary.rematerialise(Ruleset::Rdfs).expect("rebuilt");
        drop(primary);
        let config = StoreConfig {
            replica,
            ..StoreConfig::on_disk(root(&dir))
        };
        let store = StoreService::new(config).expect("a store");
        let marker = root(&dir).join("reasoning.state");
        assert!(marker.exists(), "the setup");
        let held = store.engine().transaction_for_marker().expect("the slot");
        let mut answers = vec![pool.install(|| store.invalidate_reasoning())];
        if replica {
            let after = store.current_revision();
            let nothing = nrese_engine::LogExpectation {
                after,
                records: 0,
                last: after,
                terms: None,
            };
            let stop = nrese_exec::stop::StopSource::none();
            let apply = || store.apply_replication_log(&[], &nothing, &stop).map(drop);
            answers.push(pool.install(apply));
        }
        assert!(answers.iter().all(busy), "replica: {replica}: {answers:?}");
        assert!(marker.exists(), "replica: {replica}: the record went");
        drop(held);
        let answer = pool.install(|| store.invalidate_reasoning());
        assert!(
            answer.is_ok(),
            "replica: {replica}, the slot free: {answer:?}"
        );
        assert!(!marker.exists(), "replica: {replica}: the record stays");
    }
}

/// A repository whose log takes no more writes refuses a change of its rules, and goes on
/// serving its data and its inferences.
#[test]
fn a_rules_change_after_an_unknown_outcome_is_refused_and_reads_go_on() {
    let dir = TempDir::new().expect("dir");
    let (store, _) = cut_off(&dir);
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Rdfs));
    let catalog = crate::catalog::Catalog::open(store.as_ref().clone(), reasoner).expect("catalog");
    let changed = catalog.patch("nrese", |current| {
        Ok(crate::catalog::RepositorySettings {
            reasoning: Some("owl2-rl".to_owned()),
            ..current.clone()
        })
    });
    assert!(changed.is_err(), "{changed:?}");
    let (settings, served) = catalog.observe("nrese").expect("the repository");
    assert_eq!(settings.reasoning, None);
    assert_eq!(served.store().unavailable(), None);
    assert!(holds(
        served.store(),
        "<http://example.org/fido> a <http://example.org/Animal>"
    ));
}

/// A change of a query setting needs no commit: a repository whose log takes no more writes
/// saves it and serves by it, and a reopen agrees.
#[test]
fn a_query_setting_saved_after_an_unknown_outcome_is_the_one_served() {
    let dir = TempDir::new().expect("dir");
    let (store, _) = cut_off(&dir);
    let catalog = |store: &StoreService| {
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Rdfs));
        crate::catalog::Catalog::open(store.clone(), reasoner).expect("catalog")
    };
    let served = |catalog: &crate::catalog::Catalog| {
        let (settings, pipeline) = catalog.observe("nrese").expect("the repository");
        (settings.ql_rewriting, pipeline.store().ql_rewriting())
    };
    let on = (Some("on".to_owned()), crate::QlRewritingMode::On);
    {
        let catalog = catalog(&store);
        catalog
            .patch("nrese", |current| {
                Ok(crate::catalog::RepositorySettings {
                    ql_rewriting: Some("on".to_owned()),
                    ..current.clone()
                })
            })
            .expect("the setting is changed");
        assert_eq!(served(&catalog), on);
    }
    drop(store);
    assert_eq!(served(&catalog(&open(&dir))), on, "after a reopen");
}
