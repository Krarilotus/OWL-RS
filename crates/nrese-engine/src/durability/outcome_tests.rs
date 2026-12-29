//! Spec ([`crate::OutcomeCell`]): what became of a step is said where it is decided. So of a step
//! that is "not applied" nothing is served, then or after a new open; of one that is "installed" or
//! "stored, not served" all of it is there after a new open; and wherever neither is certain the
//! cell says "unknown", also where the step never returned.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use super::fault::{self, CheckpointCut};
use super::tests::{commit, config, contents, quad};
use crate::{
    BulkMode, EncodedTriple, Engine, EngineConfig, EngineError, NoteError, Outcome, OutcomeCell,
    TermId,
};

type Told = Arc<OutcomeCell>;
type Step = fn(&Engine, Told) -> Result<(), EngineError>;
/// A step's name, what makes it fail, the step and what became of it.
type Row = (&'static str, fn(), Step, Outcome);

fn small(engine: &Engine, told: Told) -> Result<(), EngineError> {
    let mut tx = engine.transaction();
    tx.insert(quad(2).as_ref());
    tx.tell(told);
    tx.commit().map(drop)
}

fn noted(
    engine: &Engine,
    told: Told,
    note: fn() -> Result<(), NoteError>,
) -> Result<(), EngineError> {
    let mut tx = engine.transaction();
    tx.insert(quad(2).as_ref());
    tx.tell(told);
    tx.note_commit(Box::new(move |_| note()));
    tx.commit().map(drop)
}

fn load(engine: &Engine, told: Told) -> Result<(), EngineError> {
    let load = engine.bulk_load(BulkMode::Append);
    load.add(&[quad(2)]);
    load.prepare()?.adopt(None, Some(told)).map(drop)
}

fn rebuild(engine: &Engine, told: Told) -> Result<(), EngineError> {
    let rebuild = engine.rematerialisation();
    let first = rebuild.base().lookup_quad(quad(1).as_ref()).unwrap();
    let inferred = EncodedTriple {
        subject: first.subject,
        predicate: first.predicate,
        object: TermId::inline_integer(7).unwrap(),
    };
    let prepared = rebuild.prepare(vec![inferred], None, None)?;
    prepared.adopt(None, Some(told)).map(drop)
}

/// Its log starts a new segment at every commit.
fn mapped() -> EngineConfig {
    let mut config = config();
    config.durability.map_checkpoints = true;
    config.durability.wal_segment_bytes = 1;
    config
}

/// Stops a load or rebuild at `cut` with an error.
fn cut(at: CheckpointCut) {
    fault::CHECKPOINT_CUT.set(Some(Box::new(move |here| match here == at {
        true => Err(EngineError::Io(std::io::Error::other("cut"))),
        false => Ok(()),
    })));
}

/// Each step of a store on disk with each way it can end. What the cell says is held against the
/// table, and against the store: as it is served, and opened again.
#[test]
fn a_step_on_disk_says_what_became_of_it() {
    use Outcome::{Installed, NotApplied, StoredUnserved, Unchanged, Unknown};
    let unchanged = Unchanged { revision: 1 };
    let installed = Installed { revision: 2 };
    let rows: Vec<Row> = vec![
        ("a commit", || {}, small, installed),
        (
            "a commit without a change",
            || {},
            |e, t| {
                let mut tx = e.transaction();
                tx.insert(quad(1).as_ref());
                tx.tell(t);
                tx.commit().map(drop)
            },
            unchanged,
        ),
        (
            "a commit whose note is refused",
            || {},
            |e, t| {
                noted(e, t, || {
                    Err(NoteError::Refused(std::io::Error::other("refused")))
                })
            },
            NotApplied,
        ),
        (
            "a commit whose note is unknown",
            || {},
            |e, t| {
                noted(e, t, || {
                    Err(NoteError::Unknown(std::io::Error::other("lost")))
                })
            },
            Unknown,
        ),
        (
            "a commit whose note panics",
            || {},
            |e, t| noted(e, t, || panic!("a test's")),
            Unknown,
        ),
        (
            "a commit whose log can't start a new segment",
            || fault::FAIL_ROTATE.set(true),
            small,
            NotApplied,
        ),
        (
            "a commit whose record can't be written",
            || fault::FAIL_RECORD_WRITE.set(true),
            small,
            Unknown,
        ),
        (
            "a commit that panics at its version",
            || fault::PANIC_IN_COMMIT_PUBLISH.set(true),
            small,
            Unknown,
        ),
        ("a load", || {}, load, installed),
        (
            "a load without a change",
            || {},
            |e, t| {
                let load = e.bulk_load(BulkMode::Append);
                load.add(&[quad(1)]);
                load.prepare()?.adopt(None, Some(t)).map(drop)
            },
            unchanged,
        ),
        (
            "a load whose file fails before its name",
            || cut(CheckpointCut::BeforeRename),
            load,
            NotApplied,
        ),
        (
            "a load whose file has its name, its folder not synced",
            || fault::FAIL_DIR_SYNC.set(true),
            load,
            Unknown,
        ),
        (
            "a load whose file can't be opened",
            || fault::FAIL_MAP.set(true),
            load,
            StoredUnserved { revision: 2 },
        ),
        (
            "a load that panics at its version",
            || fault::PANIC_AT_VERSION_INSTALL.set(true),
            load,
            Unknown,
        ),
        (
            "a load that fails between its version and its word",
            || cut(CheckpointCut::BeforeNote),
            load,
            Unknown,
        ),
        ("a rebuild", || {}, rebuild, installed),
        (
            "a rebuild whose file fails before its name",
            || cut(CheckpointCut::BeforeRename),
            rebuild,
            NotApplied,
        ),
        (
            "a rebuild whose folder isn't synced",
            || fault::FAIL_DIR_SYNC.set(true),
            rebuild,
            Unknown,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, arm, step, expected) in rows {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path(), mapped()).unwrap();
        commit(&engine, 1).unwrap();
        let before = (contents(&engine), engine.snapshot().len());
        let told = Told::default();
        assert_eq!(told.read(), NotApplied);
        arm();
        let _ = catch_unwind(AssertUnwindSafe(|| step(&engine, Arc::clone(&told))));
        let said = told.read();
        if said != expected {
            wrong.push(format!("{name}: {said:?}, not {expected:?}"));
        }
        let served = (contents(&engine), engine.snapshot().len());
        for point in [
            &fault::FAIL_ROTATE,
            &fault::FAIL_RECORD_WRITE,
            &fault::PANIC_IN_COMMIT_PUBLISH,
            &fault::FAIL_DIR_SYNC,
            &fault::FAIL_MAP,
            &fault::PANIC_AT_VERSION_INSTALL,
        ] {
            point.set(false);
        }
        fault::CHECKPOINT_CUT.set(None);
        drop(engine);
        let engine = Engine::open(dir.path(), mapped()).unwrap();
        let reopened = (contents(&engine), engine.snapshot().len());
        let holds = match said {
            NotApplied | Unchanged { .. } => served == before && reopened == before,
            Installed { revision } => {
                served != before && reopened == served && engine.snapshot().revision() == revision
            }
            StoredUnserved { revision } => {
                served == before && reopened != before && engine.snapshot().revision() == revision
            }
            Unknown => true,
        };
        if !holds {
            wrong.push(format!(
                "{name}: {said:?}, but {before:?}, {served:?}, {reopened:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What a test does to the store's folder at a load's or rebuild's file.
type Meddle = fn(&Path);

/// Moves the store's folder away, or back.
#[cfg(unix)]
fn away(dir: &Path, back: bool) {
    let elsewhere = dir.with_extension("away");
    let (from, to) = if back {
        (&*elsewhere, dir)
    } else {
        (dir, &*elsewhere)
    };
    std::fs::rename(from, to).unwrap();
}

/// Spec: a load's or rebuild's file commits it by its name. So up to an error before the name, or of
/// a rename that left the file under its temporary one, nothing happened: that is said, whatever the
/// folder shows, and the store takes the next commit. From then on, or where the temporary name is
/// gone, it is unknown, also where the folder shows no file: no commit is taken before a new open,
/// which tells by the file.
#[test]
fn how_far_a_file_came_says_what_became_of_its_step() {
    use Outcome::{NotApplied, Unknown};
    let named = |dir: &Path| dir.join("checkpoint-00000000000000000002.nck");
    let blocked: Meddle = |dir| {
        let name = dir.join("checkpoint-00000000000000000002.nck");
        fault::CHECKPOINT_CUT.set(Some(Box::new(move |here| {
            if here == CheckpointCut::BeforeRename {
                std::fs::create_dir(&name)?;
            }
            Ok(())
        })));
    };
    let lost: Meddle = |dir| {
        let dir = dir.to_owned();
        fault::CHECKPOINT_CUT.set(Some(Box::new(move |here| {
            if here == CheckpointCut::BeforeRename {
                for entry in std::fs::read_dir(&dir)? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|extension| extension == "tmp") {
                        std::fs::remove_file(path)?;
                    }
                }
            }
            Ok(())
        })));
    };
    #[cfg(unix)]
    let unasked: Meddle = |dir| {
        let dir = dir.to_owned();
        fault::CHECKPOINT_CUT.set(Some(Box::new(move |here| {
            if here != CheckpointCut::BeforeRename {
                return Ok(());
            }
            away(&dir, false);
            std::fs::write(&dir, "no folder")?;
            Err(EngineError::Io(std::io::Error::other("cut")))
        })));
    };
    #[cfg(unix)]
    let gone: Meddle = |dir| {
        let dir = dir.to_owned();
        fault::ON_DIR_SYNC.set(Some(Box::new(move |_| {
            if dir.join("checkpoint-00000000000000000002.nck").exists() {
                away(&dir, false);
            }
        })));
    };
    // With what became of it, and whether the file has its name in the end.
    let rows: Vec<(&str, Meddle, Outcome, bool)> = vec![
        (
            "a rename that left the file as it was",
            blocked,
            NotApplied,
            false,
        ),
        ("a rename that failed, the file gone", lost, Unknown, false),
        #[cfg(unix)]
        (
            "an error before the name, the folder no folder",
            unasked,
            NotApplied,
            false,
        ),
        #[cfg(unix)]
        ("the folder gone right after the name", gone, Unknown, true),
    ];
    let mut wrong = Vec::new();
    for (name, meddle, expected, kept) in rows {
        for (what, step) in [("load", load as Step), ("rebuild", rebuild)] {
            let parent = tempfile::tempdir().unwrap();
            let dir = &parent.path().join("store");
            let engine = Engine::open(dir, mapped()).unwrap();
            commit(&engine, 1).unwrap();
            let (mut then, before) = (contents(&engine), engine.snapshot().len());
            let told = Told::default();
            meddle(dir);
            let ended = step(&engine, Arc::clone(&told)).unwrap_err();
            fault::CHECKPOINT_CUT.set(None);
            fault::ON_DIR_SYNC.set(None);
            #[cfg(unix)]
            if dir.with_extension("away").exists() {
                let _ = std::fs::remove_file(dir);
                away(dir, true);
            }
            let _ = std::fs::remove_dir(named(dir));
            let unsettled = matches!(ended, EngineError::CommitUnsettled { revision: 2 });
            let next = commit(&engine, 3).is_ok();
            let known = expected == NotApplied;
            let said = (told.read(), !unsettled, next);
            if said != (expected, known, known) {
                wrong.push(format!("{what}, {name}: {said:?}, {ended}"));
            }
            drop(engine);
            let engine = Engine::open(dir, mapped()).unwrap();
            // The next commit's statement, or the file's: the load's, or the rebuild's inference.
            if known {
                then.insert(quad(3));
            } else if kept && what == "load" {
                then.insert(quad(2));
            } else if kept {
                let object = nrese_rdf::Literal::from(7).into();
                then.insert(nrese_rdf::Quad { object, ..quad(1) });
            }
            let more = u64::from(known || kept);
            let then = (then, before + more, 1 + more);
            let snapshot = engine.snapshot();
            let reopened = (contents(&engine), snapshot.len(), snapshot.revision());
            if reopened != then {
                wrong.push(format!("{what}, {name}: {reopened:?}, not {then:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// In memory no byte is written, and a step is "unknown" all the same from before its version can
/// be seen: a caller whose worker is lost there mustn't be told that nothing happened.
#[test]
fn a_step_in_memory_says_what_became_of_it() {
    let rows: [Row; 6] = [
        ("a commit", || {}, small, Outcome::Installed { revision: 2 }),
        (
            "a commit whose note is refused",
            || {},
            |e, t| {
                noted(e, t, || {
                    Err(NoteError::Refused(std::io::Error::other("refused")))
                })
            },
            Outcome::NotApplied,
        ),
        (
            "a commit that panics at its version",
            || fault::PANIC_IN_COMMIT_PUBLISH.set(true),
            small,
            Outcome::Unknown,
        ),
        ("a load", || {}, load, Outcome::Installed { revision: 2 }),
        (
            "a load that panics at its version",
            || fault::PANIC_AT_VERSION_INSTALL.set(true),
            load,
            Outcome::Unknown,
        ),
        (
            "a rebuild",
            || {},
            rebuild,
            Outcome::Installed { revision: 2 },
        ),
    ];
    let mut wrong = Vec::new();
    for (name, arm, step, expected) in rows {
        let engine = Engine::new(config()).unwrap();
        commit(&engine, 1).unwrap();
        let told = Told::default();
        arm();
        let _ = catch_unwind(AssertUnwindSafe(|| step(&engine, Arc::clone(&told))));
        fault::PANIC_IN_COMMIT_PUBLISH.set(false);
        fault::PANIC_AT_VERSION_INSTALL.set(false);
        if told.read() != expected {
            wrong.push(format!("{name}: {:?}, not {expected:?}", told.read()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A change of reading puts a version in at the same revision, and says so; the same reading again
/// puts none in.
#[test]
fn a_change_of_reading_says_what_became_of_it() {
    let engine = Engine::new(config()).unwrap();
    commit(&engine, 1).unwrap();
    let predicate = engine
        .snapshot()
        .lookup_quad(quad(1).as_ref())
        .unwrap()
        .predicate;
    let rows = [
        (false, Outcome::Installed { revision: 1 }),
        (false, Outcome::Unchanged { revision: 1 }),
        (true, Outcome::Unknown),
    ];
    for (at, (panics, expected)) in rows.into_iter().enumerate() {
        let told = Told::default();
        // The last one takes the reading back, and is lost as its version goes in.
        let reading = (!panics).then_some(predicate);
        fault::PANIC_AT_VERSION_INSTALL.set(panics);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let tx = engine.transaction();
            tx.install_telling(reading, None, Some(Arc::clone(&told)));
        }));
        assert_eq!(told.read(), expected, "row {at}");
    }
}
