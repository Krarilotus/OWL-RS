//! A read replica's content is its primary's (docs/ops/replication.md): a store opened as a
//! replica (`StoreConfig::replica`) refuses every local change of it, holding what it held,
//! and then applies its primary's next records.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use nrese_reasoner::rulesets::Ruleset;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::access::{AccessControl, Change, DefaultGraphRight, Principal, RoleRule};
use nrese_store::catalog::{Catalog, DEFAULT_REPOSITORY, RepositorySettings};
use nrese_store::mutation::write_program_hooks::{self, Stage};
use nrese_store::{
    BulkLoadRequest, GraphTarget, LogExpectation, MutationCommand, MutationPipeline,
    MutationTicket, SparqlUpdateRequest, StoreConfig, StoreService, SystemStore,
};

const PREFIXES: &str = "PREFIX ex: <http://example.com/> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// What every refusal says.
const REFUSED: &str = "a read replica takes no local write";

fn update(pipeline: &MutationPipeline, text: &str) -> Result<(), String> {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{text}"))),
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
        )
        .map(drop)
        .map_err(|error| error.to_string())
}

/// The repository a replica's directory holds beside the default one.
const OTHER: &str = "other";

/// A primary in `primary_dir` under `mode`, holding `data`, and a replica's directory
/// `replica_dir` placed from its image, holding a reasoning marker (where `mode` has rules)
/// and a repository [`OTHER`].
fn primary_and_replica(
    mode: ReasoningMode,
    data: &str,
    primary_dir: &Path,
    image_dir: &Path,
    replica_dir: &Path,
) -> MutationPipeline {
    let reasoner = ReasonerConfig::for_mode(mode);
    let store = StoreService::new(StoreConfig::on_disk(primary_dir)).expect("primary");
    if let Some(program) = reasoner.materialised_program() {
        store.rematerialise(program).expect("rematerialise");
    }
    let primary = MutationPipeline::new(
        Arc::new(store),
        Arc::new(ReasonerService::new(reasoner.clone())),
    );
    update(&primary, &format!("INSERT DATA {{ {data} }}")).expect("the primary's data");
    let manifest = primary.store().backup_image(image_dir).expect("image");
    let image = image_dir.join(&manifest.file);
    nrese_store::image_backup::place_image(&image, manifest, replica_dir).expect("placed");
    let started = StoreService::new(StoreConfig::on_disk(replica_dir)).expect("a start");
    if let Some(program) = reasoner.materialised_program() {
        started.rematerialise(program).expect("the start's marker");
    }
    let catalog = Catalog::open(started, ReasonerService::new(reasoner)).expect("catalog");
    catalog
        .create(OTHER, RepositorySettings::default())
        .expect("the start's repository");
    primary
}

/// What a replica holds: its revision, asserted and inferred statements and dictionary
/// entries, and the bytes of its reasoning marker and of its repository settings.
type Held = (u64, u64, u64, u64, Option<Vec<u8>>, Option<Vec<u8>>);

fn held(store: &StoreService, dir: &Path) -> Held {
    let stats = store.engine_stats();
    let file = |name: &str| std::fs::read(dir.join(name)).ok();
    (
        stats.revision,
        stats.quads,
        stats.inferred,
        stats.dictionary.terms,
        file("reasoning.state"),
        file("repository.json"),
    )
}

/// Whether `result` is the replica's refusal.
fn refused<T: std::fmt::Debug, E: std::fmt::Display>(result: &Result<T, E>) -> bool {
    matches!(result, Err(error) if error.to_string().contains(REFUSED))
}

/// A write-program hook's guard: where it's dropped tells whether a launch took it.
struct Armed(Arc<Mutex<Option<ThreadId>>>);

impl Drop for Armed {
    fn drop(&mut self) {
        *self.0.lock().expect("armed") = Some(std::thread::current().id());
    }
}

/// Arms the launch observation on this thread ([`launched`]): a ground-program worker's
/// launch takes this thread's write-program hooks into the worker.
fn arm() -> Arc<Mutex<Option<ThreadId>>> {
    let dropped = Arc::new(Mutex::new(None));
    let armed = Armed(Arc::clone(&dropped));
    write_program_hooks::set(Stage::BeforeClaim, move || drop(armed));
    dropped
}

/// Whether a ground-program worker was launched from this thread since [`arm`] gave
/// `dropped`: replaced, a hook no launch took is dropped here, on this thread, at once.
fn launched(dropped: &Mutex<Option<ThreadId>>) -> bool {
    write_program_hooks::set(Stage::BeforeClaim, || {});
    *dropped.lock().expect("armed") != Some(std::thread::current().id())
}

/// Spec: a store opened as a replica, with its catalogue on RDFS, of a primary with no
/// inferences and of one whose inferences are RDFS's (its directory holding a marker of
/// RDFS's closure and a second repository): it skips its configured ontology file; it
/// refuses (with the replica's sentence) a bulk load adding and replacing, an update with a
/// change and one without, clearing the inferences, a rematerialisation, a change of the
/// default repository's settings (its title, its reasoning), creating a repository and
/// removing one; it answers an equality report saying it's available on the primary, and,
/// over RDFS's closure, refuses an entailment that needs an opposite refuted, saying so. The
/// catalogue's open and the updates launch no ground-program worker, which would take a
/// writer; an access state kept in a replica's store refuses a change with that sentence.
/// After each, the same store holds its revision, statements, dictionary entries, reasoning
/// marker and settings as before, and the catalogue its repositories. Forgetting what its
/// inferences are exact for succeeds; then it applies its primary's next record.
#[test]
fn a_replica_refuses_every_local_change_and_applies_its_primarys_next_record() {
    let mut wrong = Vec::new();
    for (mode, data) in [
        (ReasoningMode::Disabled, "ex:a ex:p ex:b"),
        (
            ReasoningMode::Rdfs,
            "ex:a a ex:C . ex:C rdfs:subClassOf ex:D",
        ),
    ] {
        let dirs = [(); 4].map(|()| tempfile::tempdir().expect("dir"));
        let [primary_dir, image, replica_dir, files] = &dirs;
        let dir = replica_dir.path();
        let primary = primary_and_replica(mode, data, primary_dir.path(), image.path(), dir);
        let file = files.path().join("local.ttl");
        std::fs::write(&file, format!("{PREFIXES} ex:local ex:p ex:o .")).expect("file");
        let config = StoreConfig {
            replica: true,
            ontology_path: Some(file.clone()),
            ..StoreConfig::on_disk(dir)
        };
        let store = StoreService::new(config).expect("replica");
        let primary_quads = primary.store().engine_stats().quads;
        let rdfs = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Rdfs));
        // The primary's pipelines launched theirs above; from here on, only the replica's could.
        let armed = arm();
        let catalog = Catalog::open(store, rdfs).expect("catalog");
        let (settings, pipeline) = catalog.default_repository().observe();
        let store = pipeline.store();
        let before = held(store, dir);
        let mut check = |what: &str, answered: bool, seen: String| {
            let now = held(store, dir);
            if !answered || now != before {
                wrong.push(format!(
                    "{mode:?}, {what}: {seen}; held {before:?}, now {now:?}"
                ));
            }
        };
        check(
            "the ontology file",
            before.1 == primary_quads,
            format!("{} statements, the primary's {primary_quads}", before.1),
        );
        for replace in [false, true] {
            let request = BulkLoadRequest {
                files: vec![file.clone()],
                replace,
                graph: GraphTarget::DefaultGraph,
                invalid: None,
            };
            let result = store.bulk_load(&request);
            check(
                &format!("a bulk load, replace {replace}"),
                refused(&result),
                format!("{result:?}"),
            );
        }
        for text in [
            "INSERT DATA { ex:local ex:p ex:o }",
            "DELETE DATA { ex:absent ex:p ex:o }",
        ] {
            let result = update(&pipeline, text);
            check(text, refused(&result), format!("{result:?}"));
        }
        check(
            "the ground program's preparation",
            !launched(&armed),
            "a worker launched".to_owned(),
        );
        let result = store.clear_inferred();
        check(
            "clearing the inferences",
            refused(&result),
            format!("{result:?}"),
        );
        let result = store.rematerialise(Ruleset::Rdfs);
        check(
            "a rematerialisation",
            refused(&result),
            format!("{result:?}"),
        );
        let report = store.equality_report(Ruleset::Rdfs);
        check(
            "an equality report",
            report.contains("read replica") && report.contains("available on its primary"),
            report,
        );
        if mode == ReasoningMode::Rdfs {
            // Over RDFS's closure, its marker held, the entailment reaches refutation.
            check(
                "the start's marker",
                before.4.is_some(),
                "no marker".to_owned(),
            );
            let different = nrese_rdf::Triple::new(
                nrese_rdf::NamedNode::new_unchecked("http://example.com/a"),
                nrese_rdf::NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#differentFrom"),
                nrese_rdf::NamedNode::new_unchecked("http://example.com/b"),
            );
            let result = store.entails(Ruleset::Rdfs, &[different]);
            check(
                "an entailment refuting an opposite",
                matches!(&result, Err(error) if error.to_string()
                    .contains("refuting the opposite of a conclusion is available on the primary")),
                format!("{result:?}"),
            );
        }
        let result = catalog.create("new", RepositorySettings::default());
        check(
            "creating a repository",
            refused(&result) && catalog.settings("new").is_none(),
            format!("{result:?}"),
        );
        let result = catalog.delete(OTHER);
        check(
            "removing a repository",
            refused(&result) && catalog.settings(OTHER).is_some(),
            format!("{result:?}"),
        );
        let changes = [
            (
                "title",
                Some("local".to_owned()),
                settings.reasoning.clone(),
            ),
            ("reasoning", None, Some("owl2-rl".to_owned())),
            ("no reasoning", None, Some("disabled".to_owned())),
        ];
        for (what, title, reasoning) in changes {
            let changed = RepositorySettings {
                title,
                reasoning,
                ..settings.clone()
            };
            let result = catalog.change(DEFAULT_REPOSITORY, changed);
            check(
                &format!("a change of the {what}"),
                refused(&result),
                format!("{result:?}"),
            );
        }
        check(
            "the settings",
            catalog.settings(DEFAULT_REPOSITORY).as_ref() == Some(&settings),
            format!("{:?}", catalog.settings(DEFAULT_REPOSITORY)),
        );
        let system = StoreConfig {
            replica: true,
            ..StoreConfig::in_memory()
        };
        let system = SystemStore::new(system).expect("a store for the access state");
        let access = AccessControl::open(system, "urn:nrese:").expect("the access state");
        let admin = Principal {
            admin: true,
            ..Principal::default()
        };
        let role = RoleRule {
            name: "reader".to_owned(),
            read: Vec::new(),
            write: Vec::new(),
            deny: Vec::new(),
            default_graph: DefaultGraphRight::Read,
            service: false,
        };
        let result = access.apply(&admin, Change::PutRole(role), "a role");
        check(
            "a change of the access state",
            refused(&result),
            format!("{result:?}"),
        );
        if let Err(error) = store.invalidate_reasoning() {
            wrong.push(format!(
                "{mode:?}, forgetting the inferences' record: {error}"
            ));
        }
        // The primary's next record, with a term the replica doesn't hold, applies to the
        // same store.
        update(&primary, "INSERT DATA { ex:next ex:p ex:new }").expect("the primary's next");
        let after = store.current_revision();
        let applied = primary
            .store()
            .replication_log(after, 1 << 20)
            .and_then(|batch| {
                let expected = LogExpectation {
                    after,
                    records: batch.records as u64,
                    last: batch.last,
                    terms: None,
                };
                let stop = nrese_exec::stop::StopSource::new(None, None);
                store.apply_replication_log(&batch.frames, &expected, &stop)
            });
        let reached = primary.store().current_revision();
        if !matches!(&applied, Ok(applied) if applied.revision == reached) {
            wrong.push(format!("{mode:?}, the primary's next record: {applied:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// `route`'s answer, or the message it panicked with.
fn unpanicked<T>(route: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(route)).map_err(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_else(|| "a panic".to_owned())
    })
}

/// A write-program hook's guard: where it's dropped tells whether a launch took it.
struct Armed(Arc<Mutex<Option<ThreadId>>>);

impl Drop for Armed {
    fn drop(&mut self) {
        *self.0.lock().expect("armed") = Some(std::thread::current().id());
    }
}

/// Arms the launch observation on this thread ([`launched`]): a ground-program worker's
/// launch takes this thread's write-program hooks into the worker.
fn arm() -> Arc<Mutex<Option<ThreadId>>> {
    let dropped = Arc::new(Mutex::new(None));
    let armed = Armed(Arc::clone(&dropped));
    write_program_hooks::set(Stage::BeforeClaim, move || drop(armed));
    dropped
}

/// Whether a ground-program worker was launched from this thread since [`arm`] gave
/// `dropped`: replaced, a hook no launch took is dropped here, on this thread, at once.
fn launched(dropped: &Mutex<Option<ThreadId>>) -> bool {
    write_program_hooks::set(Stage::BeforeClaim, || {});
    *dropped.lock().expect("armed") != Some(std::thread::current().id())
}

/// Notes in `wrong` a `route` that panicked or didn't answer as specified (`answered`, with
/// what was `seen`).
fn noted(wrong: &mut Vec<String>, route: &str, outcome: Result<(bool, String), String>) {
    match outcome {
        Ok((true, _)) => {}
        Ok((false, seen)) => wrong.push(format!("{route}: {seen}")),
        Err(panic) => wrong.push(format!("{route}: panicked: {panic}")),
    }
}

/// Spec: on a store opened as a replica, every route by which the store reaches the engine's
/// write handles (`Engine::transaction`, `transaction_if_idle`,
/// `speculative_shared`) answers without a panic: opening it with an ontology file skips the
/// file; its catalogue opens over RDFS; an update through the mutation pipeline is refused
/// with the replica's sentence, and no ground-program worker (which takes an idle
/// transaction) is launched by the catalogue's open or by that update, the two places a
/// worker is launched from on the caller's thread (a launch takes the thread's write-program
/// hooks; a wake from a publication would launch on the publishing thread, and a replica's
/// pipeline listens to none); an equality report says it's available on the primary; over
/// RDFS's closure, an entailment that needs an opposite refuted is refused, saying so; a
/// change of the access state kept in a replica store (a write of the store's own) is refused
/// with the replica's sentence; and forgetting what its inferences are exact for, which takes
/// the writer slot, succeeds.
#[test]
fn a_replicas_routes_to_the_engines_write_handles_answer_without_a_panic() {
    use nrese_store::access::{AccessControl, Change, DefaultGraphRight, Principal, RoleRule};

    let dirs = [(); 4].map(|()| tempfile::tempdir().expect("dir"));
    let [primary_dir, image, replica_dir, files] = &dirs;
    let dir = replica_dir.path();
    let data = "ex:a a ex:C . ex:C rdfs:subClassOf ex:D";
    let primary = primary_and_replica(
        ReasoningMode::Rdfs,
        data,
        primary_dir.path(),
        image.path(),
        dir,
    );
    let primary_quads = primary.store().engine_stats().quads;
    let file = files.path().join("local.ttl");
    std::fs::write(&file, format!("{PREFIXES} ex:local ex:p ex:o .")).expect("file");
    let mut wrong = Vec::new();

    let config = StoreConfig {
        replica: true,
        ontology_path: Some(file),
        ..StoreConfig::on_disk(dir)
    };
    let store = unpanicked(|| StoreService::new(config))
        .expect("the replica's open panicked")
        .expect("the replica");
    let quads = store.engine_stats().quads;
    noted(
        &mut wrong,
        "the ontology file",
        Ok((
            quads == primary_quads,
            format!("{quads} statements, the primary's {primary_quads}"),
        )),
    );
    // The primary's pipelines launched theirs above; from here on, only the replica's could.
    let armed = arm();
    let rdfs = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Rdfs));
    let catalog = unpanicked(|| Catalog::open(store, rdfs))
        .expect("the catalogue's open panicked")
        .expect("the catalogue");
    let (_, pipeline) = catalog.default_repository().observe();
    let store = pipeline.store();

    let outcome = unpanicked(|| update(&pipeline, "INSERT DATA { ex:local ex:p ex:o }"));
    noted(
        &mut wrong,
        "an update through the mutation pipeline",
        outcome.map(|result| (refused(&result), format!("{result:?}"))),
    );
    noted(
        &mut wrong,
        "the ground program's preparation",
        Ok((
            !launched(&armed),
            "a worker launched by the catalogue's open or the update".to_owned(),
        )),
    );

    let outcome = unpanicked(|| store.equality_report(Ruleset::Rdfs));
    noted(
        &mut wrong,
        "an equality report",
        outcome.map(|report| (report.contains("available on its primary"), report)),
    );

    let different = nrese_rdf::Triple::new(
        nrese_rdf::NamedNode::new_unchecked("http://example.com/a"),
        nrese_rdf::NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#differentFrom"),
        nrese_rdf::NamedNode::new_unchecked("http://example.com/b"),
    );
    let outcome = unpanicked(|| store.entails(Ruleset::Rdfs, &[different]));
    noted(
        &mut wrong,
        "an entailment refuting an opposite",
        outcome.map(|result| {
            let seen = format!("{result:?}");
            let answered = matches!(&result, Err(error) if error.to_string()
                .contains("refuting the opposite of a conclusion is available on the primary"));
            (answered, seen)
        }),
    );

    let system = SystemStore::new(StoreConfig {
        replica: true,
        ..StoreConfig::in_memory()
    })
    .expect("a replica store for the access state");
    let access = AccessControl::open(system, "urn:nrese:").expect("the access state");
    let admin = Principal {
        admin: true,
        ..Principal::default()
    };
    let role = RoleRule {
        name: "reader".to_owned(),
        read: Vec::new(),
        write: Vec::new(),
        deny: Vec::new(),
        default_graph: DefaultGraphRight::Read,
        service: false,
    };
    let outcome = unpanicked(|| access.apply(&admin, Change::PutRole(role), "a role"));
    noted(
        &mut wrong,
        "a change of the access state",
        outcome.map(|result| (refused(&result), format!("{result:?}"))),
    );

    let outcome = unpanicked(|| store.invalidate_reasoning());
    noted(
        &mut wrong,
        "forgetting what the inferences are exact for",
        outcome.map(|result| (result.is_ok(), format!("{result:?}"))),
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}
