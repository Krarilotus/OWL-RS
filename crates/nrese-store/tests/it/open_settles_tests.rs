//! A program that embeds the store opens its pipeline with `MutationPipeline::open`, which
//! brings the inferences in line with the rules before the first read, as the server and the
//! catalogue do: after a write or a rebuild that failed and a reopen, the reads have the whole
//! closure, and a store whose data clash is in quarantine.

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use nrese_engine::fault_points::fail_dir_sync_after;
use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::catalog::Catalog;
use nrese_store::{
    BulkLoadRequest, GraphTarget, LoadPanic, MutationPipeline, ProcessMemory, QlConsistency,
    SolutionsResultFormat, SparqlQueryRequest, StoreConfig, StoreError, StoreResult, StoreService,
    UndecidedPolicy,
};

const PREFIXES: &str = "PREFIX : <http://example.org/>
    PREFIX owl: <http://www.w3.org/2002/07/owl#>
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";
const FIRST: &str = ":Dog rdfs:subClassOf :Animal . :fido a :Dog .";
const SECOND: &str = "<http://example.org/Puppy> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://example.org/Dog> .
<http://example.org/rex> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Puppy> .
";
/// A clash with [`FIRST`], and [`SECOND`]'s statements.
const CLASH: &str = ":Cat owl:disjointWith :Dog . :fido a :Cat .
    :Puppy rdfs:subClassOf :Dog . :rex a :Puppy .";

fn reasoner(mode: ReasoningMode) -> Arc<ReasonerService> {
    Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode)))
}

/// The store in `dir` as a program that embeds it opens it.
fn embedded(config: StoreConfig, mode: ReasoningMode) -> StoreResult<MutationPipeline> {
    MutationPipeline::open(Arc::new(StoreService::new(config)?), reasoner(mode))
}

fn opened(dir: &Path, mode: ReasoningMode) -> MutationPipeline {
    embedded(StoreConfig::on_disk(dir), mode).unwrap()
}

fn insert(pipeline: &MutationPipeline, data: &str) {
    pipeline
        .execute_update_str(&format!("{PREFIXES} INSERT DATA {{ {data} }}"))
        .unwrap();
}

/// The animals the store answers with, by the last part of their IRI.
fn animals(store: &StoreService) -> BTreeSet<String> {
    let mut request = SparqlQueryRequest::all(format!("{PREFIXES} SELECT ?x {{ ?x a :Animal }}"));
    request.solutions_format = SolutionsResultFormat::Tsv;
    let rows = String::from_utf8(store.execute_query(&request).unwrap().payload).unwrap();
    let name = |row: &str| {
        Some(
            row.trim()
                .rsplit_once('/')?
                .1
                .trim_end_matches('>')
                .to_owned(),
        )
    };
    rows.lines().skip(1).filter_map(name).collect()
}

fn both() -> BTreeSet<String> {
    BTreeSet::from(["fido".to_owned(), "rex".to_owned()])
}

/// Ends the armed directory fault with the scope.
struct DirSyncFault;

impl DirSyncFault {
    fn at_next_sync_of(dir: &Path) -> Self {
        fail_dir_sync_after(Some((dir, 0)));
        Self
    }
}

impl Drop for DirSyncFault {
    fn drop(&mut self) {
        fail_dir_sync_after(None);
    }
}

/// A store under `owl2-rl` in `dir` whose last bulk load published [`SECOND`] and stopped before
/// its inferences were made.
fn loaded_and_stopped(dir: &Path) {
    let data = tempfile::tempdir().unwrap();
    let file = data.path().join("second.nt");
    std::fs::write(&file, SECOND).unwrap();
    let pipeline = opened(dir, ReasoningMode::Owl2Rl);
    insert(&pipeline, FIRST);
    let store = pipeline.store();
    store.panic_next_bulk_load(LoadPanic::BeforeReturn);
    let request = BulkLoadRequest {
        files: vec![file],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: None,
    };
    assert!(catch_unwind(AssertUnwindSafe(|| store.bulk_load(&request))).is_err());
}

/// A store in `dir` that holds [`FIRST`] and [`CLASH`], the second written without reasoning.
fn clashing(dir: &Path) {
    insert(&opened(dir, ReasoningMode::Owl2Rl), FIRST);
    insert(&opened(dir, ReasoningMode::Disabled), CLASH);
}

/// Spec: after a bulk load that stopped once it had published, and a reopen, the first read
/// has the closure of all the data.
#[test]
fn the_first_read_after_a_stopped_load_has_the_whole_closure() {
    let dir = tempfile::tempdir().unwrap();
    loaded_and_stopped(dir.path());
    let pipeline = opened(dir.path(), ReasoningMode::Owl2Rl);
    assert_eq!(animals(pipeline.store()), both());
}

/// Spec: after a rebuild that failed as it dropped the record of the old inferences, and a
/// reopen, the first read has the whole closure and the store, whose data clash, is in
/// quarantine.
#[test]
fn a_reopen_after_a_failed_rebuild_has_the_closure_and_the_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    clashing(dir.path());
    {
        let store = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
        let _fault = DirSyncFault::at_next_sync_of(dir.path());
        assert!(store.rematerialise(Ruleset::Owl2Rl).is_err());
    }
    let pipeline = opened(dir.path(), ReasoningMode::Owl2Rl);
    assert_eq!(animals(pipeline.store()), both());
    assert!(pipeline.store().is_quarantined());
}

/// Spec: a store in quarantine is in quarantine after a commit that failed as it dropped the
/// record of the inferences, and a reopen.
#[test]
fn a_reopen_after_a_failed_commit_keeps_the_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    clashing(dir.path());
    {
        let pipeline = opened(dir.path(), ReasoningMode::Owl2Rl);
        let store = pipeline.store();
        store.rematerialise(Ruleset::Owl2Rl).unwrap();
        assert!(store.is_quarantined(), "setup");
        let _fault = DirSyncFault::at_next_sync_of(dir.path());
        let update = format!("{PREFIXES} INSERT DATA {{ :note :p :v }}");
        assert!(pipeline.execute_update_str(&update).is_err());
    }
    let pipeline = opened(dir.path(), ReasoningMode::Owl2Rl);
    assert!(pipeline.store().is_quarantined());
}

/// Spec: a store in quarantine for an OWL 2 QL assessment that stays undecided is in quarantine
/// after an open with reasoning off that failed as it dropped the record of the inferences.
#[test]
fn a_failed_open_without_reasoning_keeps_an_undecided_ql_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    let config = || StoreConfig::on_disk(dir.path()).with_ql_consistency(QlConsistency::On);
    // No clash of the rules. The equivalent class is outside OWL 2 QL, and the disjoint classes
    // leave the assessment undecided.
    let marked = embedded(config(), ReasoningMode::Owl2Ql).unwrap();
    insert(
        &marked,
        ":Student a owl:Class ; owl:equivalentClass [ owl:intersectionOf ( :Person
             [ a owl:Restriction ; owl:onProperty :takesCourse ; owl:someValuesFrom :Course ] ) ] .
         :Person a owl:Class . :Course a owl:Class . :takesCourse a owl:ObjectProperty .
         :subOrganizationOf a owl:TransitiveProperty .
         :IsolatedA a owl:Class ; owl:disjointWith :IsolatedB . :IsolatedB a owl:Class .
         :alice a :Student . :bob a :Person ; :takesCourse :c . :c a :Course .",
    );
    drop(marked);
    let refusing = StoreConfig {
        gates_undecided: UndecidedPolicy::Refuse,
        ..config()
    };
    let held = embedded(refusing, ReasoningMode::Owl2Ql).unwrap();
    assert!(held.store().is_quarantined(), "setup");
    let _fault = DirSyncFault::at_next_sync_of(dir.path());
    let failed =
        MutationPipeline::open(Arc::clone(held.store()), reasoner(ReasoningMode::Disabled));
    assert!(failed.is_err(), "{failed:?}");
    assert!(held.store().is_quarantined());
}

/// Spec: the catalogue's default repository is opened as the others are.
#[test]
fn the_catalogues_default_repository_has_the_whole_closure() {
    let dir = tempfile::tempdir().unwrap();
    loaded_and_stopped(dir.path());
    let store = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
    let rules = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl));
    let catalog = Catalog::open(store, rules).unwrap();
    let pipeline = Arc::clone(&*catalog.default_repository().pipeline.read());
    assert_eq!(animals(pipeline.store()), both());
}

/// Spec: an open whose rebuild passes the process's memory limit fails with that, publishes
/// nothing, and leaves a store that a later open, with room, brings in line.
#[test]
fn an_open_whose_rebuild_has_no_memory_fails_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    loaded_and_stopped(dir.path());
    let small = StoreConfig {
        process_memory_bytes: ProcessMemory::Bytes(1),
        ..StoreConfig::on_disk(dir.path())
    };
    let store = Arc::new(StoreService::new(small).unwrap());
    let revision = store.current_revision();
    let refused = MutationPipeline::open(Arc::clone(&store), reasoner(ReasoningMode::Owl2Rl));
    assert!(
        matches!(refused, Err(StoreError::ProcessMemoryLimit { limit: 1 })),
        "{refused:?}"
    );
    assert_eq!(store.current_revision(), revision);
    drop((refused, store));
    let pipeline = opened(dir.path(), ReasoningMode::Owl2Rl);
    assert_eq!(animals(pipeline.store()), both());
}

/// Spec: an open whose inferences are in line changes nothing, nor does a replica's, whose
/// inferences are its primary's; with reasoning off, an open clears what inferences are left,
/// so that no read sees them.
#[test]
fn an_open_changes_the_inferences_only_where_they_are_out_of_line() {
    let dir = tempfile::tempdir().unwrap();
    insert(&opened(dir.path(), ReasoningMode::Owl2Rl), FIRST);
    let fido = BTreeSet::from(["fido".to_owned()]);
    let revision = {
        let store = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
        store.current_revision()
    };
    let replica = StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(dir.path())
    };
    for (what, config, mode) in [
        (
            "in line",
            StoreConfig::on_disk(dir.path()),
            ReasoningMode::Owl2Rl,
        ),
        (
            "a replica under other rules",
            replica.clone(),
            ReasoningMode::Rdfs,
        ),
        ("a replica without", replica, ReasoningMode::Disabled),
    ] {
        let pipeline = embedded(config, mode).unwrap();
        assert_eq!(pipeline.store().current_revision(), revision, "{what}");
        assert_eq!(animals(pipeline.store()), fido, "{what}");
        let rebuilt = pipeline.store().last_materialisation();
        assert!(rebuilt.is_none(), "{what}: {rebuilt:?}");
    }
    let pipeline = opened(dir.path(), ReasoningMode::Disabled);
    assert_eq!(animals(pipeline.store()), BTreeSet::new(), "reasoning off");
}
