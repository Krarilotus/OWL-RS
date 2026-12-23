//! The store's format (`docs/ops/server-setup.md`, upgrading). A store opened for writing is
//! raised to the new one, once: its newest log file and its checkpoints then say so by their first
//! bytes, `NRESEWL7` and `NRESECKD`, where those of an older store are `NRESEWL6` and `NRESECKC`.
//! A raised store holds no language string without a language: they are made plain strings
//! before it is raised.

use std::path::Path;

use nrese_engine::{Engine, EngineConfig, QuadPattern};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, GraphName, Literal, NamedNode, Quad, Term};
use nrese_store::{ReadModel, StoreConfig, StoreService};

use crate::support::{Writes as _, assert_by_id, copy_dir};

const OLD: (&str, &str) = ("NRESEWL6", "NRESECKC");
const NEW: (&str, &str) = ("NRESEWL7", "NRESECKD");

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{name}"))
}

fn quad(subject: &str, object: impl Into<Term>) -> Quad {
    Quad::new(iri(subject), iri("p"), object, GraphName::DefaultGraph)
}

fn plain(value: &str) -> Term {
    Literal::new_simple_literal(value).into()
}

/// `value` of `rdf:langString` without a tag, as an earlier version stored it.
fn untagged(value: &str) -> Term {
    Literal::new_typed_literal(value, Datatype::stored(rdf::LANG_STRING.into_owned())).into()
}

/// An older store in `dir` that holds `quads`: in its log, and with `checkpoint` in a checkpoint
/// too, its log then an empty file.
fn older(dir: &Path, quads: &[Quad], checkpoint: bool) {
    let engine = Engine::open(dir, EngineConfig::default()).expect("a new store");
    let mut tx = engine.transaction();
    for quad in quads {
        assert!(assert_by_id(&mut tx, quad), "{quad}");
    }
    tx.commit().expect("committed");
    if checkpoint {
        engine.checkpoint().expect("a checkpoint");
    }
}

/// The settings of a store that writes a checkpoint after every commit.
fn config(dir: &Path) -> StoreConfig {
    StoreConfig {
        checkpoint_after_wal_bytes: 1,
        ..StoreConfig::on_disk(dir)
    }
}

fn open(dir: &Path) -> StoreService {
    StoreService::new(config(dir)).expect("the store opens")
}

/// The first bytes of the newest file of `dir` with `extension`; none without one.
fn newest(dir: &Path, extension: &str) -> String {
    let files = std::fs::read_dir(dir).into_iter().flatten();
    let newest = files
        .map(|file| file.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .max();
    newest.map_or_else(String::new, |path| {
        let bytes = std::fs::read(path).expect("a file");
        String::from_utf8_lossy(&bytes[..8]).into_owned()
    })
}

/// The formats of `dir`'s newest log file and newest checkpoint.
fn formats(dir: &Path) -> (String, String) {
    (newest(&dir.join("wal"), "wal"), newest(dir, "nck"))
}

fn as_text((log, checkpoint): (&str, &str)) -> (String, String) {
    (log.to_owned(), checkpoint.to_owned())
}

/// The asserted statements of `snapshot` in N-Quads, sorted.
fn statements(snapshot: &nrese_engine::Snapshot) -> Vec<String> {
    let mut quads: Vec<String> = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).expect("a statement").to_string())
        .collect();
    quads.sort_unstable();
    quads
}

fn held(store: &StoreService) -> Vec<String> {
    statements(&store.read_snapshot(None).expect("a snapshot"))
}

/// One more statement, and the checkpoint that follows it.
fn write_on(store: &StoreService, name: &str) {
    store
        .execute_update_str(&format!("INSERT DATA {{ <urn:{name}> <urn:p> \"later\" }}"))
        .expect("written");
    store.settle().expect("settled");
}

fn converted_files(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("quarantine"))
        .into_iter()
        .flatten()
        .filter(|file| {
            let name = file.as_ref().expect("an entry").file_name();
            name.to_string_lossy().starts_with("converted-")
        })
        .count()
}

/// Spec: a new store is in the new format, its log from the first commit on and its first
/// checkpoint.
#[test]
fn a_new_store_is_in_the_new_format() {
    let dir = tempfile::tempdir().expect("dir");
    let store = open(dir.path());
    assert_eq!(formats(dir.path()), as_text((NEW.0, "")));
    write_on(&store, "a");
    assert_eq!(formats(dir.path()), as_text(NEW));
}

/// Spec: an older store is raised at its first open, whether its statements are in its log or in a
/// checkpoint: the same statements at the same revision, the newest log file and the next
/// checkpoint in the new format. One with old literals first gets the commit that makes them
/// plain strings. A second open changes nothing.
#[test]
fn an_older_store_is_raised_once() {
    let mut wrong = Vec::new();
    for checkpoint in [false, true] {
        for (value, revision) in [(plain("x"), 1), (untagged("x"), 2)] {
            let dir = tempfile::tempdir().expect("dir");
            older(dir.path(), &[quad("s", value.clone())], checkpoint);
            let mut seen = Vec::new();
            for _ in 0..2 {
                let store = open(dir.path());
                let files = std::fs::read_dir(dir.path().join("wal")).expect("a log");
                seen.push((
                    formats(dir.path()).0,
                    held(&store),
                    store.current_revision(),
                    converted_files(dir.path()),
                    files.count(),
                ));
            }
            let expected = (
                NEW.0.to_owned(),
                vec!["<urn:s> <urn:p> \"x\"".to_owned()],
                revision,
                usize::from(revision == 2),
            );
            for (open, (log, held, at, converted, _)) in seen.iter().cloned().enumerate() {
                if (log.clone(), held.clone(), at, converted) != expected {
                    wrong.push(format!(
                        "{value}, checkpoint {checkpoint}, open {open}: {log} {held:?} {at} {converted}"
                    ));
                }
            }
            assert_eq!(seen[0], seen[1], "the second open changes nothing");
            write_on(&open(dir.path()), "later");
            if formats(dir.path()) != as_text(NEW) {
                wrong.push(format!("{value}, then: {:?}", formats(dir.path())));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: the engine opened by itself keeps the format it finds: it goes on in a raised store's,
/// and never raises an older one.
#[test]
fn the_engine_alone_keeps_the_format_it_finds() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [raised, old] = &dirs;
    for dir in [raised, old] {
        older(dir.path(), &[quad("s", plain("x"))], false);
    }
    drop(open(raised.path()));
    for (dir, expected) in [(raised, NEW), (old, OLD)] {
        let engine = Engine::open(dir.path(), EngineConfig::default()).expect("the engine opens");
        let mut tx = engine.transaction();
        assert!(tx.insert(quad("t", plain("y")).as_ref()));
        tx.commit().expect("committed");
        engine.checkpoint().expect("a checkpoint");
        drop(engine);
        assert_eq!(formats(dir.path()), as_text(expected));
    }
}

/// Spec: a log file without its first bytes, as a crash can leave one, says nothing of the format:
/// the file before it does.
#[test]
fn an_empty_log_file_does_not_say_the_format() {
    let dir = tempfile::tempdir().expect("dir");
    write_on(&open(dir.path()), "a");
    let empty = dir.path().join("wal").join(format!("{:020}.wal", 9));
    std::fs::write(&empty, b"").expect("a file");
    let engine = Engine::open(dir.path(), EngineConfig::default()).expect("the engine opens");
    let mut tx = engine.transaction();
    assert!(tx.insert(quad("t", plain("y")).as_ref()));
    tx.commit().expect("committed");
    engine.checkpoint().expect("a checkpoint");
    drop(engine);
    assert_eq!(formats(dir.path()), as_text(NEW));
}

/// Spec: a replica always writes the old format, whatever it started from: its primary's log may
/// still bring it an old literal. Opened as a primary, it is raised.
#[test]
fn a_replica_writes_the_old_format() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [primary, replica] = &dirs;
    older(primary.path(), &[quad("s", plain("x"))], false);
    drop(open(primary.path()));
    assert_eq!(formats(primary.path()).0, NEW.0);
    copy_dir(primary.path(), replica.path());
    {
        let store = StoreService::new(StoreConfig {
            replica: true,
            ..config(replica.path())
        })
        .expect("the replica opens");
        assert_eq!(held(&store), ["<urn:s> <urn:p> \"x\""]);
        assert_eq!(formats(replica.path()).0, OLD.0);
    }
    assert_eq!(held(&open(replica.path())), ["<urn:s> <urn:p> \"x\""]);
    assert_eq!(formats(replica.path()).0, NEW.0);
}

/// Spec: a store whose conversion is refused stays in the old format, works on in it, and is
/// raised by the first open that can convert it.
#[test]
fn a_store_that_cannot_be_converted_stays_in_the_old_format() {
    let dir = tempfile::tempdir().expect("dir");
    older(dir.path(), &[quad("s", untagged("x"))], false);
    // A directory where the originals are written first: their file can't be made.
    let aside = dir.path().join("quarantine/converted.partial");
    std::fs::create_dir_all(&aside).expect("a directory");
    write_on(&open(dir.path()), "later");
    assert_eq!(formats(dir.path()), as_text(OLD));
    std::fs::remove_dir(&aside).expect("removed");
    let store = open(dir.path());
    assert_eq!(
        held(&store),
        ["<urn:later> <urn:p> \"later\"", "<urn:s> <urn:p> \"x\""]
    );
    assert_eq!(formats(dir.path()).0, NEW.0);
}

/// Spec: a checkpoint of a format from 9 on is raised as one of format 12 is, with every statement
/// it holds. The checkpoints are those `nrese-engine`'s tests keep, written by the versions of
/// their formats.
#[test]
fn checkpoints_from_format_9_on_are_raised() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nrese-engine/tests/fixtures");
    for (name, revision) in [
        ("checkpoint-format-9.nck", 1),
        ("checkpoint-format-10.nck", 1),
        ("checkpoint-format-12-rebuild.nck", 2),
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let placed = dir.path().join(format!("checkpoint-{revision:020}.nck"));
        std::fs::copy(fixtures.join(name), placed).expect("a fixture");
        let copy = tempfile::tempdir().expect("dir");
        copy_dir(dir.path(), copy.path());
        let engine = Engine::open(copy.path(), EngineConfig::default()).expect("the engine opens");
        let before = statements(&engine.snapshot());
        assert!(!before.is_empty(), "{name}");
        let store = open(dir.path());
        assert_eq!(held(&store), before, "{name}");
        assert_eq!(formats(dir.path()).0, NEW.0, "{name}");
        write_on(&store, "later");
        assert_eq!(formats(dir.path()), as_text(NEW), "{name}");
    }
}

/// Spec: a store whose checkpoint is of a format below 9 opens as it was found: nothing is
/// converted, and it stays in the old format. Its next checkpoint is one of format 12, and the
/// open after that converts and raises it.
///
/// `tests/fixtures/checkpoint-format-8` was written by a build of `9e22d3ac4`, the first commit
/// that writes checkpoints of format 8: a checkpoint, then a commit in a log of format 5, with
/// `xsd:int` values and an old literal in each. `statements.txt` is what that build said it holds.
#[test]
fn conv_below_9() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/checkpoint-format-8/store");
    let dir = tempfile::tempdir().expect("dir");
    copy_dir(&fixture, dir.path());
    assert_eq!(formats(dir.path()), as_text(("NRESEWL5", "NRESECK8")));
    let told = std::fs::read_to_string(fixture.with_file_name("statements.txt")).expect("a text");
    let mut expected: Vec<String> = told.lines().map(str::to_owned).collect();
    expected.sort_unstable();
    {
        let store = open(dir.path());
        assert_eq!(held(&store), expected, "as found");
        assert_eq!(converted_files(dir.path()), 0);
        assert_eq!(formats(dir.path()).0, OLD.0);
        write_on(&store, "later");
        assert_eq!(formats(dir.path()), as_text(OLD));
    }
    expected.push("<urn:later> <urn:p> \"later\"".to_owned());
    let old = format!("\"x\"^^{}", rdf::LANG_STRING);
    let mut expected: Vec<String> = expected
        .iter()
        .map(|statement| statement.replace(&old, "\"x\""))
        .collect();
    expected.sort_unstable();
    let store = open(dir.path());
    assert_eq!(held(&store), expected, "after its next checkpoint");
    assert_eq!(converted_files(dir.path()), 1);
    assert_eq!(formats(dir.path()).0, NEW.0);
}

/// Spec: a store is converted, closed and opened again while a snapshot of it is read whose
/// checkpoint file is mapped, and an empty log file of the old format is replaced by one of
/// the new under the same name. Nothing here is of one system: it is the run for Windows, where
/// a mapped file can't be deleted and an open one can't be replaced.
#[test]
fn conv_windows() {
    for (value, revision) in [(untagged("x"), 2), (plain("x"), 1)] {
        let dir = tempfile::tempdir().expect("dir");
        older(dir.path(), &[quad("s", value.clone())], true);
        // The checkpoint left one empty log file, for revision 2.
        let log = dir.path().join("wal").join(format!("{:020}.wal", 2));
        assert_eq!(std::fs::read(&log).expect("a log file"), OLD.0.as_bytes());
        let mapped = {
            let engine = Engine::open(dir.path(), EngineConfig::default()).expect("the engine");
            engine.snapshot()
        };
        let before = statements(&mapped);
        let store = open(dir.path());
        assert_eq!(held(&store), ["<urn:s> <urn:p> \"x\""]);
        assert_eq!(store.current_revision(), revision);
        assert_eq!(formats(dir.path()).0, NEW.0, "{value}");
        if revision == 1 {
            let replaced = std::fs::read(&log).expect("the log file");
            assert_eq!(replaced, NEW.0.as_bytes(), "the same name, the new format");
        }
        write_on(&store, "later");
        assert_eq!(formats(dir.path()), as_text(NEW), "{value}");
        assert_eq!(
            statements(&mapped),
            before,
            "the snapshot reads what it did"
        );
    }
}
