use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use nrese_exec::{Budget, Reservation, SharedBudget};
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, TermRef};

use super::checkpoint::{Prefix, write_stamped};
use super::fault::{self, CheckpointCut};
use super::tests::{commit, config, contents, quad};
use crate::{
    BulkLoad, BulkMode, Certificate, EncodedQuad, EncodedTriple, Engine, EngineConfig, EngineError,
    Outcome, OutcomeCell, Prepared, QuadPattern, ReadModel, TermId,
};

#[derive(Clone, Copy, Debug)]
enum Route {
    Built,
    Streamed,
    Spilled,
    Rebuild,
}

impl Route {
    fn config(self) -> EngineConfig {
        let mut config = config();
        if matches!(self, Self::Spilled) {
            config.durability.bulk_load_memory = Some(1);
        }
        config
    }

    fn bulk(self, engine: &Engine) -> BulkLoad<'_> {
        let mode = if matches!(self, Self::Built) {
            BulkMode::Append
        } else {
            BulkMode::Replace
        };
        let load = engine.bulk_load(mode);
        load.add(&[quad(10), quad(11)]);
        load
    }

    fn load(self, engine: &Engine) -> Prepared<'_> {
        self.bulk(engine).prepare().unwrap()
    }

    fn prepare(self, engine: &Engine, inferred: EncodedTriple) -> Prepared<'_> {
        let rebuild = if matches!(self, Self::Rebuild) {
            engine.rematerialisation()
        } else {
            self.load(engine).rematerialisation()
        };
        rebuild.prepare(vec![inferred], None, None).unwrap()
    }

    fn statements(self) -> HashSet<Quad> {
        let asserted: &[u64] = match self {
            Self::Built => &[1, 3, 10, 11],
            Self::Streamed | Self::Spilled => &[10, 11],
            Self::Rebuild => &[1, 3],
        };
        asserted
            .iter()
            .copied()
            .map(quad)
            .chain([inferred_quad(9876)])
            .collect()
    }
}

fn inferred_quad(number: i64) -> Quad {
    let q = quad(1);
    Quad::new(
        q.subject,
        q.predicate,
        Literal::from(number),
        GraphName::DefaultGraph,
    )
}

fn inference(engine: &Engine, number: i64) -> EncodedTriple {
    let q = engine.snapshot().lookup_quad(quad(1).as_ref()).unwrap();
    EncodedTriple {
        subject: q.subject,
        predicate: q.predicate,
        object: TermId::inline_integer(number).unwrap(),
    }
}

/// Spec: a prepared rebuild stores the inferred rows minus the asserted rows, in
/// canonical order and without duplicates.
#[test]
fn prepared_rebuild_stores_sorted_disjoint_inferences() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    pool.install(|| {
        let engine = Engine::new(config()).unwrap();
        let mut tx = engine.transaction();
        tx.insert(quad(1).as_ref());
        tx.insert(quad(3).as_ref());
        tx.commit().unwrap();
        let base = engine.snapshot();
        let first = base.lookup_quad(quad(1).as_ref()).unwrap();
        let second = base.lookup_quad(quad(3).as_ref()).unwrap();
        let expected: Vec<_> = (0..4096)
            .map(|n| EncodedQuad {
                object: TermId::inline_integer(n).unwrap(),
                ..first
            })
            .collect();
        let inferred = expected
            .iter()
            .rev()
            .flat_map(|&row| [first.into(), second.into(), row.into(), row.into()])
            .collect();

        let prepared = engine
            .rematerialisation()
            .prepare(inferred, None, None)
            .unwrap();
        let snapshot = prepared.snapshot().stored();
        let mut actual = snapshot.quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all());
        for row in expected {
            assert_eq!(actual.next(), Some(row), "prepared inferred row");
        }
        assert_eq!(actual.next(), None, "extra prepared inferred row");
    });
}

/// Spec: adoption installs the caller's certificate while preserving the prepared
/// statements and reading. The prepared snapshot reads under its own certificate.
#[test]
fn adoption_installs_the_supplied_certificate() {
    for (route, map_checkpoints, reading_only) in [
        (Route::Built, Some(true), false),
        (Route::Built, Some(false), false),
        (Route::Streamed, Some(true), false),
        (Route::Spilled, Some(true), false),
        (Route::Rebuild, Some(true), false),
        (Route::Built, None, false),
        (Route::Rebuild, Some(true), true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let engine = if let Some(mapped) = map_checkpoints {
            let mut config = route.config();
            config.durability.map_checkpoints = mapped;
            Engine::open(dir.path(), config).unwrap()
        } else {
            Engine::new(route.config()).unwrap()
        };
        let mut tx = engine.transaction();
        let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
        let reading = Some(tx.intern(same_as.as_ref().into()));
        tx.insert(quad(1).as_ref());
        tx.commit().unwrap();
        let inferred = inference(&engine, 9876);
        if reading_only {
            engine.rematerialisation().finish(vec![inferred]).unwrap();
        }
        let rebuild = if matches!(route, Route::Rebuild) {
            engine.rematerialisation()
        } else {
            route.load(&engine).rematerialisation()
        };
        let initial: Certificate = Arc::new(17_u64);
        let final_certificate: Certificate = Arc::new(18_u64);
        let prepared = rebuild
            .prepare(vec![inferred], reading, Some(initial.clone()))
            .unwrap();
        let snapshot = prepared.snapshot();
        assert!(Arc::ptr_eq(snapshot.certificate().unwrap(), &initial));
        let wanted_reading = snapshot.version().reading;
        let wanted_statements = snapshot
            .quads_for_pattern(&QuadPattern::all())
            .map(|quad| snapshot.decode_quad(quad).unwrap())
            .collect::<HashSet<_>>();

        prepared
            .adopt(Some(final_certificate.clone()), None)
            .unwrap();
        let live = engine.snapshot();
        assert!(
            Arc::ptr_eq(live.certificate().unwrap(), &final_certificate),
            "{route:?} map_checkpoints={map_checkpoints:?} reading_only={reading_only}: adoption certificate"
        );
        assert_eq!(contents(&engine), wanted_statements);
        assert_eq!(live.version().reading, wanted_reading);
    }
}

/// Spec: adopting an unchanged load drops its new certificate, preserves the
/// published revision and says "unchanged".
#[test]
fn unchanged_load_adoption_keeps_the_published_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    let original: Certificate = Arc::new(17_u64);
    let mut tx = engine.transaction();
    tx.insert(quad(1).as_ref());
    tx.vouch(original.clone());
    let revision = tx.commit().unwrap().revision;

    let load = engine.bulk_load(BulkMode::Append);
    load.add(&[quad(1)]);
    let told = Arc::<OutcomeCell>::default();
    let prepared = load.prepare().unwrap();
    prepared
        .adopt(Some(Arc::new(18_u64)), Some(Arc::clone(&told)))
        .unwrap();

    let live = engine.snapshot();
    assert!(
        Arc::ptr_eq(live.certificate().unwrap(), &original),
        "unchanged adoption must retain the published certificate"
    );
    assert_eq!(live.revision(), revision);
    assert_eq!(told.read(), Outcome::Unchanged { revision });
}

fn temporary_count(root: &Path) -> usize {
    std::fs::read_dir(root)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "tmp")
        })
        .count()
}

/// Spec: a flushed, paused checkpoint prefix holds no buffer charge, and completing
/// it writes the same bytes as a single write of the version.
#[test]
fn prepared_prefix_releases_buffer_charge_while_paused() {
    let dir = tempfile::tempdir().unwrap();
    let oracle = tempfile::tempdir().unwrap();
    let engine = Engine::new(config()).unwrap();
    commit(&engine, 1).unwrap();
    engine
        .rematerialisation()
        .finish(vec![inference(&engine, 9876)])
        .unwrap();
    let snapshot = engine.snapshot();
    let version = snapshot.version();
    let admission = SharedBudget::new(8 << 20);
    let prefix = Prefix::stage(
        dir.path(),
        Some(&admission),
        snapshot.revision(),
        snapshot.shared_dictionary().unwrap(),
        snapshot.dictionary_len(),
        version.asserted.layout(),
        &mut |p| Ok(version.asserted.packed(p)),
    )
    .unwrap();
    assert_eq!(admission.used(), 0, "paused prefix buffer charge");

    let staged = prefix
        .complete(
            dir.path(),
            version.inferred.layout(),
            &mut |p| Ok(version.inferred.packed(p)),
            &mut || (Some(20), 20),
            &Default::default(),
        )
        .unwrap();
    let mut stamp = || (Some(20), 20);
    let whole = write_stamped(
        oracle.path(),
        &snapshot,
        None,
        &mut stamp,
        &Default::default(),
    );
    assert!(std::fs::read(staged).unwrap() == std::fs::read(whole.unwrap()).unwrap());
}

/// Spec: a memory refusal before checkpoint placement leaves P serving and removes the
/// temporary file. The WAL can take the next commit at R (completion error before rename).
#[test]
fn prepared_completion_budget_refusal_leaves_revision_reusable() {
    let dir = tempfile::tempdir().unwrap();
    let admission = SharedBudget::new(8 << 20);
    let mut config = Route::Built.config();
    config.admission = Some(Arc::clone(&admission));
    let engine = Engine::open(dir.path(), config).unwrap();
    commit(&engine, 1).unwrap();
    let prepared = Route::Built.load(&engine);
    let budget = Budget::unlimited().within(Some(Arc::clone(&admission)));
    let mut competing = Reservation::new(&budget);
    competing.charge(admission.remaining() - (1 << 20)).unwrap();

    let result = prepared.adopt(None, None).map(|_| ());
    assert_eq!(
        (engine.snapshot().revision(), contents(&engine)),
        (1, HashSet::from([quad(1)])),
        "P must still serve after completion is refused"
    );
    assert_eq!(temporary_count(dir.path()), 0);
    assert!(
        matches!(result, Err(EngineError::MemoryLimit(_))),
        "{result:?}"
    );
    drop(competing);
    assert_eq!(commit(&engine, 20).unwrap().revision, 2);
}

/// Spec: completing a built or streamed prefix in place produces exactly the bytes of a
/// single checkpoint write of the same version and stamp, including its inferred stack.
#[test]
fn prepared_bytes_match_a_single_write() {
    for (route, mapped) in [
        (Route::Built, true),
        (Route::Built, false),
        (Route::Streamed, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let oracle = tempfile::tempdir().unwrap();
        let mut config = route.config();
        config.durability.map_checkpoints = mapped;
        let engine = Engine::open(dir.path(), config).unwrap();
        fault::CLOCK.set(Some(10));
        commit(&engine, 1).unwrap();
        let prepared = route.prepare(&engine, inference(&engine, 9876));
        let (oracle, snapshot) = (oracle.path(), prepared.snapshot());
        let mut stamp = || (Some(20), 20);
        let original = write_stamped(oracle, snapshot, None, &mut stamp, &Default::default());
        let original = original.unwrap();
        fault::CLOCK.set(Some(20));
        prepared.adopt(None, None).unwrap();
        fault::CLOCK.set(None);
        let placed = dir.path().join(original.file_name().unwrap());
        assert!(
            std::fs::read(placed).unwrap() == std::fs::read(original).unwrap(),
            "{route:?} mapped={mapped}: staged image bytes differ"
        );
    }
}

/// Spec: if the private prefix cannot be mapped, publication still installs R from
/// heap indexes and reopen recovers R from the completed checkpoint.
#[test]
fn prepared_prefix_map_failure_publishes_heap_stack() {
    for route in [Route::Built, Route::Streamed, Route::Spilled] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), route.config()).unwrap();
        commit(&engine, 1).unwrap();
        fault::CHECKPOINT_CUT.set(Some(Box::new(|at| {
            if at == CheckpointCut::BeforePrefixMap {
                return Err(std::io::Error::other("injected prefix map error").into());
            }
            Ok(())
        })));
        // A heap publication has no final remap either.
        fault::FAIL_MAP.set(true);
        let result = route.bulk(&engine).finish();
        fault::FAIL_MAP.set(false);
        fault::CHECKPOINT_CUT.set(None);
        let mut expected = HashSet::from([quad(10), quad(11)]);
        if matches!(route, Route::Built) {
            expected.insert(quad(1));
        }
        assert_eq!(
            (engine.snapshot().revision(), contents(&engine)),
            (2, expected.clone()),
            "{route:?}: a prefix map failure must publish revision R"
        );
        assert!(result.is_ok(), "{route:?}: {result:?}");
        drop(engine);
        let reopened = Engine::open(dir.path(), route.config()).unwrap();
        assert_eq!(
            (reopened.snapshot().revision(), contents(&reopened)),
            (2, expected)
        );
    }
}

/// Spec: a completion error before placement keeps P live and removes the temporary
/// file. The WAL can take R, and reopen recovers that commit (the in-process arm).
#[test]
fn prepared_completion_errors_leave_revision_reusable() {
    let mut leftovers = Vec::new();
    for route in [Route::Built, Route::Streamed, Route::Spilled] {
        for cut in [
            CheckpointCut::BeforeAppend,
            CheckpointCut::BeforeFileSync,
            CheckpointCut::BeforeRename,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let engine = Engine::open(dir.path(), route.config()).unwrap();
            commit(&engine, 1).unwrap();
            engine.checkpoint().unwrap();
            commit(&engine, 3).unwrap();
            let prepared = route.load(&engine);
            fault::CHECKPOINT_CUT.set(Some(Box::new(move |at| {
                if at == cut {
                    return Err(std::io::Error::other("injected completion error").into());
                }
                Ok(())
            })));
            let result = prepared.adopt(None, None);
            fault::CHECKPOINT_CUT.set(None);
            assert_eq!(
                (engine.snapshot().revision(), contents(&engine)),
                (2, HashSet::from([quad(1), quad(3)])),
                "{route:?} {cut:?}: P must still serve"
            );
            if temporary_count(dir.path()) != 0 {
                leftovers.push((route, cut));
            }
            assert!(
                matches!(result, Err(EngineError::Io(ref error)) if error.to_string() == "injected completion error")
            );
            drop(result);
            assert!(matches!(commit(&engine, 20), Ok(summary) if summary.revision == 3));
            drop(engine);
            let reopened = Engine::open(dir.path(), route.config()).unwrap();
            assert_eq!(
                (reopened.snapshot().revision(), contents(&reopened)),
                (3, HashSet::from([quad(1), quad(3), quad(20)])),
                "{route:?} {cut:?}: reopen must recover the WAL commit at R"
            );
        }
    }
    assert!(
        leftovers.is_empty(),
        "temporary checkpoint left after {leftovers:?}"
    );
}

/// Spec: a dictionary-backed id must be below the prefix's length. Inline integers do
/// not use the dictionary. A suffix interned after staging is invisible after adoption.
#[test]
fn prepared_prefix_checks_terms_by_kind_and_freezes_its_length() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config()).unwrap();
    commit(&engine, 1).unwrap();
    let load = engine.bulk_load(BulkMode::Append);
    load.add(&[quad(10), quad(11)]);
    let predicate = NamedNode::new_unchecked("http://example.com/rule-constant");
    let inline = EncodedTriple {
        predicate: load.intern(TermRef::NamedNode(predicate.as_ref())),
        ..inference(&engine, 9876)
    };
    let mut inferred = inferred_quad(9876);
    inferred.predicate = predicate;
    let late = NamedNode::new_unchecked("http://example.com/late");
    let rebuild = load.prepare().unwrap().rematerialisation();
    let late_id = rebuild.intern(late.as_ref().into());
    let certificate: Certificate = Arc::new(17_u64);
    let prepared = rebuild
        .prepare(vec![inline], None, Some(certificate.clone()))
        .unwrap();
    let asserted = prepared.snapshot().asserted_identity();
    prepared.adopt(Some(certificate.clone()), None).unwrap();
    assert_eq!(
        contents(&engine),
        HashSet::from([quad(1), quad(10), quad(11), inferred.clone()])
    );
    let live = engine.snapshot();
    assert_eq!(live.asserted_identity(), asserted);
    assert!(Arc::ptr_eq(live.certificate().unwrap(), &certificate));
    assert_eq!(live.lookup(late.as_ref().into()), None);

    let rebuild = Route::Streamed.load(&engine).rematerialisation();
    let later = NamedNode::new_unchecked("http://example.com/later");
    let id = rebuild.intern(TermRef::NamedNode(later.as_ref()));
    let result = rebuild.prepare(
        vec![EncodedTriple {
            object: id,
            ..inline
        }],
        None,
        None,
    );
    assert!(matches!(result, Err(EngineError::UnknownTerm(raw)) if raw == id.raw()));
    drop(result);
    assert!(late_id.kind().is_dictionary());
    assert_eq!(commit(&engine, 3).unwrap().revision, 3);
    drop(live);
    drop(engine);
    let reopened = Engine::open(dir.path(), config()).unwrap();
    assert_eq!(
        contents(&reopened),
        HashSet::from([quad(1), quad(3), quad(10), quad(11), inferred])
    );
}

/// Spec: a retained mapping prevents adoption or clean discard, fences the WAL, and
/// leaves the temporary file for crash recovery. While the holder lives, reopen either
/// refuses with the temporary still present or recovers P and removes it. After the
/// holder drops, reopen recovers P with no temporary file.
#[test]
fn prepared_retained_map_fences_both_adoption_and_drop() {
    for adopt in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), config()).unwrap();
        commit(&engine, 1).unwrap();
        let prepared = Route::Streamed.load(&engine);
        let held = prepared.snapshot().clone();
        if adopt {
            assert!(matches!(
                prepared.adopt(None, None),
                Err(EngineError::WalPoisoned)
            ));
        } else {
            drop(prepared);
        }
        assert!(matches!(commit(&engine, 3), Err(EngineError::WalPoisoned)));
        assert_eq!(contents(&engine), HashSet::from([quad(1)]));
        assert_eq!(temporary_count(dir.path()), 1);
        assert_eq!(held.len_in(crate::ReadModel::Asserted), 2);
        drop(engine);
        match Engine::open(dir.path(), config()) {
            Ok(opened) => {
                let revision = opened.snapshot().revision();
                eprintln!("retained-map reopen outcome: Ok({revision:?})");
                assert_eq!((revision, contents(&opened)), (1, HashSet::from([quad(1)])));
                assert_eq!(temporary_count(dir.path()), 0);
            }
            Err(error) => {
                eprintln!("retained-map reopen outcome: Err({error:?})");
                assert_eq!(temporary_count(dir.path()), 1);
            }
        }
        #[cfg(unix)]
        assert!(held.contains(&held.lookup_quad(quad(10).as_ref()).unwrap()));
        drop(held);
        let reopened = Engine::open(dir.path(), config()).unwrap();
        assert_eq!(reopened.snapshot().revision(), 1);
        assert_eq!(contents(&reopened), HashSet::from([quad(1)]));
        assert_eq!(temporary_count(dir.path()), 0);
        assert_eq!(commit(&reopened, 3).unwrap().revision, 2);
    }
}

/// Spec: refusal before adoption leaves P current and lets the next commit use R. An
/// unwind before absence is established leaves P current but poisons the log (row 1b).
#[test]
fn prepared_drop_reuses_the_revision_but_unwind_keeps_the_fence() {
    for cut in [CheckpointCut::PartialPrefix, CheckpointCut::Fenced] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), config()).unwrap();
        commit(&engine, 1).unwrap();
        fault::CHECKPOINT_CUT.set(Some(Box::new(move |at| {
            if at == cut {
                if cut == CheckpointCut::Fenced {
                    panic!("the test's unwind before absence is known");
                }
                return Err(std::io::Error::other("the test's incomplete prefix").into());
            }
            Ok(())
        })));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let load = engine.bulk_load(BulkMode::Replace);
            load.add(&[quad(10)]);
            load.prepare()
        }));
        fault::CHECKPOINT_CUT.set(None);
        assert_eq!(contents(&engine), HashSet::from([quad(1)]));
        if cut == CheckpointCut::Fenced {
            assert!(result.is_err());
        } else {
            assert!(matches!(result, Ok(Err(EngineError::Io(_)))));
        }
        drop(result);
        let next = commit(&engine, 3);
        let wanted = if cut == CheckpointCut::Fenced {
            assert!(matches!(next, Err(EngineError::WalPoisoned)));
            HashSet::from([quad(1)])
        } else {
            assert_eq!(next.unwrap().revision, 2);
            HashSet::from([quad(1), quad(3)])
        };
        drop(engine);
        let reopened = Engine::open(dir.path(), config()).unwrap();
        assert_eq!(contents(&reopened), wanted);
        assert_eq!(temporary_count(dir.path()), 0);
    }
}

const CRASHED: i32 = 53;
const CHILD_ROOT: &str = "NRESE_PREPARED_CRASH_ROOT";
const CHILD_ROUTE: &str = "NRESE_PREPARED_CRASH_ROUTE";
const CHILD_CUT: &str = "NRESE_PREPARED_CRASH_CUT";

/// Spec: a process exit without destructors at each persistence boundary recovers exactly
/// P before placement, and R with its entire closure after placement (rows 1–5 and 4a).
#[test]
fn prepared_process_crash_recovers_old_or_complete_version() {
    let routes = [
        Route::Built,
        Route::Streamed,
        Route::Spilled,
        Route::Rebuild,
    ];
    let cuts = [
        ("partial", Some(CheckpointCut::PartialPrefix)),
        ("flushed", Some(CheckpointCut::PrefixFlushed)),
        ("append", Some(CheckpointCut::BeforeAppend)),
        ("file-sync", Some(CheckpointCut::BeforeFileSync)),
        ("rename", Some(CheckpointCut::BeforeRename)),
        ("dir-sync", None),
        #[cfg(unix)]
        ("dir-sync-lost", None),
        ("install", None),
        ("note", Some(CheckpointCut::BeforeNote)),
        ("drop-log", None),
    ];
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let route = std::env::var(CHILD_ROUTE)
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let cut = std::env::var(CHILD_CUT).unwrap().parse::<usize>().unwrap();
        let (name, point) = cuts[cut];
        crash(routes[route], Path::new(&root), name, point);
    }

    for (route_index, route) in routes.into_iter().enumerate() {
        for (cut_index, (cut, _)) in cuts.into_iter().enumerate() {
            if matches!(route, Route::Rebuild) && matches!(cut, "partial" | "flushed" | "drop-log")
            {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "durability::preparation_tests::prepared_process_crash_recovers_old_or_complete_version"])
                .env(CHILD_ROOT, dir.path())
                .env(CHILD_ROUTE, route_index.to_string())
                .env(CHILD_CUT, cut_index.to_string())
                .output().unwrap();
            if cut == "dir-sync-lost" {
                // Model power loss of the newly placed name before its directory sync.
                std::fs::remove_file(dir.path().join(format!("checkpoint-{:020}.nck", 4))).unwrap();
            }
            let engine = Engine::open(dir.path(), route.config()).unwrap();
            let (revision, expected) = match cut {
                "dir-sync" | "install" | "note" => (4, route.statements()),
                "drop-log" => (
                    4,
                    HashSet::from([quad(1), quad(3), quad(20), inferred_quad(4321)]),
                ),
                _ => (3, HashSet::from([quad(1), quad(3), inferred_quad(4321)])),
            };
            assert_eq!(
                (engine.snapshot().revision(), contents(&engine)),
                (revision, expected),
                "{route:?}: {cut}"
            );
            assert_eq!(
                status.status.code(),
                Some(CRASHED),
                "{route:?}: {cut}: {}{}",
                String::from_utf8_lossy(&status.stdout),
                String::from_utf8_lossy(&status.stderr)
            );
            assert_eq!(temporary_count(dir.path()), 0, "{route:?}: {cut}");
        }
    }
}

fn crash(route: Route, root: &Path, cut: &str, point: Option<CheckpointCut>) -> ! {
    let engine = Engine::open(root, route.config()).unwrap();
    commit(&engine, 1).unwrap();
    engine
        .rematerialisation()
        .finish(vec![inference(&engine, 4321)])
        .unwrap();
    commit(&engine, 3).unwrap();
    if cut == "drop-log" {
        let prepared = route.load(&engine);
        drop(prepared);
        assert_eq!(commit(&engine, 20).unwrap().revision, 4);
        std::process::exit(CRASHED);
    }
    if matches!(cut, "dir-sync" | "dir-sync-lost") {
        let root = root.to_path_buf();
        fault::ON_DIR_SYNC.set(Some(Box::new(move |_| {
            if super::checkpoint::exists(&root, 4) {
                std::process::exit(CRASHED);
            }
        })));
    }
    if cut == "install" {
        fault::PANIC_AT_VERSION_INSTALL.set(true);
        std::panic::set_hook(Box::new(|info| {
            if info.payload().downcast_ref::<&str>().copied() == Some(fault::VERSION_INSTALL_PANIC)
                || info.payload().downcast_ref::<String>().map(String::as_str)
                    == Some(fault::VERSION_INSTALL_PANIC)
            {
                std::process::exit(CRASHED);
            }
        }));
    }
    fault::CHECKPOINT_CUT.set(Some(Box::new(move |at| {
        if point == Some(at) {
            std::process::exit(CRASHED);
        }
        Ok(())
    })));
    let prepared = route.prepare(&engine, inference(&engine, 9876));
    if cut == "note" {
        fault::AFTER_OUTCOME.set(Some(Box::new(|_| std::process::exit(CRASHED + 1))));
    }
    prepared.adopt(None, Some(Arc::default())).unwrap();
    panic!("the process cut was not reached: {route:?} {cut}");
}
