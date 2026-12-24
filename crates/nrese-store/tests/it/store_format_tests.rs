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
                store.settle().expect("settled");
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
/// it holds, and where its log has a commit with an old literal, that one made a plain string. The
/// checkpoints are those `nrese-engine`'s tests keep, written by the versions of their formats.
#[test]
fn checkpoints_from_format_9_on_are_raised() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nrese-engine/tests/fixtures");
    for (name, revision, old) in [
        ("checkpoint-format-9.nck", 1),
        ("checkpoint-format-10.nck", 1),
        ("checkpoint-format-12-rebuild.nck", 2),
    ]
    .into_iter()
    .flat_map(|(name, revision)| [(name, revision, false), (name, revision, true)])
    {
        let dir = tempfile::tempdir().expect("dir");
        let placed = dir.path().join(format!("checkpoint-{revision:020}.nck"));
        std::fs::copy(fixtures.join(name), placed).expect("a fixture");
        let copy = tempfile::tempdir().expect("dir");
        copy_dir(dir.path(), copy.path());
        let engine = Engine::open(copy.path(), EngineConfig::default()).expect("the engine opens");
        let mut before = statements(&engine.snapshot());
        assert!(!before.is_empty(), "{name}");
        if old {
            older(dir.path(), &[quad("s", untagged("x"))], false);
            before.push(quad("s", plain("x")).to_string());
            before.sort_unstable();
        }
        let store = open(dir.path());
        assert_eq!(held(&store), before, "{name}");
        assert_eq!(formats(dir.path()).0, NEW.0, "{name}");
        assert_eq!(converted_files(dir.path()), usize::from(old), "{name}");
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
    let store = StoreService::new(StoreConfig::on_disk(dir.path())).expect("the store opens");
    assert_eq!(held(&store), expected, "after its next checkpoint");
    assert_eq!(converted_files(dir.path()), 1);
    assert_eq!(formats(dir.path()).0, NEW.0);
}

/// Five statements with three old literals, a long one in three of them, another long one and `"z"`
/// in one each. In commits of 1 MiB the first text leaves room for two of its three statements, and
/// the second for the third of them and its own.
fn five() -> Vec<Quad> {
    let [x, y] = ["x", "y"].map(|letter| letter.repeat((1 << 20) - 102));
    let values = [&x, &x, &x, &y, "z"];
    let subjects = ["s1", "s2", "s3", "s4", "s5"];
    std::iter::zip(subjects, values)
        .map(|(subject, value)| quad(subject, untagged(value)))
        .collect()
}

/// Spec: a conversion larger than the log a store writes between two checkpoints
/// (`store.checkpoint_after_wal`) is made in several commits, each with its own file of originals,
/// before the store is raised; a commit takes 1 MiB at least, however small the setting. One
/// value's statements may fall into two of them. Every original is kept once, and the message
/// counts all.
#[test]
fn a_large_conversion_is_made_in_pieces() {
    let opened = tempfile::tempdir().expect("dir");
    older(opened.path(), &five(), false);
    let plain = five()
        .iter()
        .map(|quad| {
            quad.to_string()
                .replace(&format!("^^{}", rdf::LANG_STRING), "")
        })
        .collect::<Vec<_>>();
    let (store, told) =
        nrese_engine::fault_points::warnings_from("3 values", || open(opened.path()));
    assert_eq!(told.len(), 1, "one message for all three");
    assert!(held(&store) == plain, "every value is a plain string");
    assert_eq!(store.current_revision(), 4, "three commits after the first");
    assert_eq!(formats(opened.path()).0, NEW.0);
    assert_eq!(converted_files(opened.path()), 3);
    assert!(
        kept(opened.path()) == listed(&five()),
        "every original, once"
    );
}

/// Spec: a text longer than a commit takes is in the log once: the first commit holds it with one
/// statement, and the next as many as if it were short.
#[test]
fn a_text_longer_than_a_commit_is_counted_once() {
    let dir = tempfile::tempdir().expect("dir");
    let long = "x".repeat(1 << 20);
    let quads = ["s1", "s2", "s3", "s4", "s5"].map(|subject| quad(subject, untagged(&long)));
    older(dir.path(), &quads, false);
    let store = open(dir.path());
    let expected =
        quads.map(|old| Quad::new(old.subject, old.predicate, plain(&long), old.graph_name));
    assert!(
        held(&store) == expected.map(|quad| quad.to_string()),
        "plain strings"
    );
    assert_eq!(store.current_revision(), 3, "two commits after the first");
}

/// The statements the files of originals in `dir` list, sorted.
fn kept(dir: &Path) -> Vec<String> {
    let mut was = Vec::new();
    for file in std::fs::read_dir(dir.join("quarantine")).expect("originals") {
        let text = std::fs::read_to_string(file.expect("a file").path()).expect("a text");
        was.extend(text.lines().map(|line| {
            let line: serde_json::Value = serde_json::from_str(line).expect("JSON");
            line["was"].as_str().expect("a statement").to_owned()
        }));
    }
    was.sort_unstable();
    was
}

/// `quads` as a file of originals lists them.
fn listed(quads: &[Quad]) -> Vec<String> {
    quads.iter().map(|quad| format!("{quad} .")).collect()
}

/// Spec: a raised store serves no record of its log from before it was raised, so that a replica
/// never holds part of a conversion: one that needs such a record is told to start again from an
/// image. One that is level goes on, and gets what is committed after. The same where the
/// archive keeps the log from before.
#[test]
fn a_raised_store_serves_no_log_from_before() {
    for archive in [false, true] {
        serves_no_log_from_before(archive);
    }
}

fn serves_no_log_from_before(archive: bool) {
    let dir = tempfile::tempdir().expect("dir");
    older(dir.path(), &[quad("s", untagged("x"))], false);
    if archive {
        let mut config = EngineConfig::default();
        config.durability.wal_archive = true;
        let engine = Engine::open(dir.path(), config).expect("the engine opens");
        engine.checkpoint().expect("a checkpoint");
        drop(engine);
        assert_eq!(newest(&dir.path().join("wal-archive"), "wal"), OLD.0);
    }
    let store = StoreService::new(StoreConfig {
        wal_archive: archive,
        ..StoreConfig::on_disk(dir.path())
    })
    .expect("the store opens");
    assert_eq!(store.current_revision(), 2);
    for after in [0, 1] {
        let answer = store.replication_log(after, 1 << 20);
        assert!(
            matches!(
                answer,
                Err(nrese_store::StoreError::Engine(
                    nrese_store::EngineError::LogTruncated { .. }
                ))
            ),
            "after {after}: {answer:?}"
        );
    }
    assert_eq!(store.replication_log(2, 1 << 20).expect("level").records, 0);
    write_on(&store, "later");
    let batch = store.replication_log(2, 1 << 20).expect("the next record");
    assert_eq!((batch.records, batch.last), (1, 3));
}

/// Spec: a restore refuses an image this version can't open, one of a format it doesn't know or with a
/// flag in its header it doesn't know, and writes nothing.
#[test]
fn an_image_of_an_unknown_format_is_refused_before_anything_is_written() {
    unknown_image(|bytes| bytes[..8].copy_from_slice(b"NRESECKZ"));
    unknown_image(|bytes| bytes[16] |= 8);
}

fn unknown_image(make: impl FnOnce(&mut Vec<u8>)) {
    use sha2::{Digest as _, Sha256};
    let dirs = [(); 3].map(|()| tempfile::tempdir().expect("dir"));
    let [source, backup, target] = &dirs;
    let store = open(source.path());
    write_on(&store, "a");
    let mut manifest = store.backup_image(backup.path()).expect("an image");
    let image = backup.path().join(&manifest.file);
    let mut bytes = std::fs::read(&image).expect("the image");
    make(&mut bytes);
    std::fs::write(&image, &bytes).expect("written");
    manifest.sha256 = format!("{:x}", Sha256::digest(&bytes));
    let json = serde_json::to_vec(&manifest).expect("JSON");
    std::fs::write(backup.path().join("manifest.json"), json).expect("written");
    let data = target.path().join("data");
    let placed = nrese_store::image_backup::place_image(&image, manifest, &data, None);
    let restored =
        nrese_store::restore_until_within(backup.path(), &data, &[], None, None, None).map(drop);
    for refused in [placed.map(drop), restored] {
        let error = refused.expect_err("an unknown format").to_string();
        assert!(error.contains("unsupported storage format"), "{error}");
    }
    assert!(!data.exists(), "something was written");
}

/// Spec: an image isn't placed beside the originals another store left in the directory: they
/// would pass for this store's.
#[test]
fn an_image_is_not_placed_beside_another_stores_originals() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().expect("dir"));
    let [source, backup, target] = &dirs;
    let store = open(source.path());
    write_on(&store, "a");
    let manifest = store.backup_image(backup.path()).expect("an image");
    let image = backup.path().join(&manifest.file);
    let left = target.path().join("quarantine");
    std::fs::create_dir(&left).expect("a directory");
    let place =
        || nrese_store::image_backup::place_image(&image, manifest.clone(), target.path(), None);
    let file = left.join(format!("converted-{:020}-1.jsonl", 2));
    std::fs::write(&file, "{}\n").expect("a file");
    let error = place().expect_err("originals are there").to_string();
    assert!(error.contains("quarantine"), "{error}");
    std::fs::remove_file(&file).expect("removed");
    // One that can't be listed isn't taken for one without originals.
    std::fs::remove_dir(&left).expect("removed");
    std::fs::write(&left, "").expect("a file");
    place().expect_err("the directory can't be listed");
    std::fs::remove_file(&left).expect("removed");
    place().expect("placed");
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

/// A store whose log is of `log`'s format, with its statements as in [`older`]: a log of format 4 is
/// that of a store that keeps the integer types' values in its dictionary, one of format 5 has
/// records like it.
fn older_log(dir: &Path, log: &[u8; 8], quads: &[Quad], checkpoint: bool) {
    let first = dir.join("wal").join(format!("{:020}.wal", 1));
    if log != b"NRESEWL6" {
        std::fs::create_dir(dir.join("wal")).expect("a directory");
        std::fs::write(&first, b"NRESEWL4").expect("a log file");
    }
    older(dir, quads, checkpoint);
    if log == b"NRESEWL5" {
        let mut bytes = std::fs::read(&first).expect("the log file");
        bytes[..8].copy_from_slice(log);
        std::fs::write(&first, bytes).expect("written");
    }
}

/// Spec: a store that has only a log is raised from each format of it there was, and one that
/// keeps the integer types' values in its dictionary goes on doing so, raised, its log and
/// checkpoints then saying both. Every statement is as before, but for the old literals.
#[test]
fn logs_of_every_format_and_old_integers_are_raised() {
    let int = |value: &str| Literal::new_typed_literal(value, nrese_rdf::vocab::xsd::INT);
    for (log, raised, checkpoint) in [
        (b"NRESEWL4", "NRESEWLD", false),
        (b"NRESEWL4", "NRESEWLD", true),
        (b"NRESEWL5", "NRESEWL7", false),
        (b"NRESEWL6", "NRESEWL7", false),
        (b"NRESEWL6", "NRESEWL7", true),
    ] {
        for old in [false, true] {
            let case = format!("{}, {checkpoint}, {old}", String::from_utf8_lossy(log));
            let dir = tempfile::tempdir().expect("dir");
            let mut quads = vec![quad("a", plain("a"))];
            if log != b"NRESEWL5" {
                quads.extend([quad("n", int("7")), quad("m", int("007"))]);
            }
            let mut expected = quads.clone();
            if old {
                quads.push(quad("x", untagged("x")));
                expected.push(quad("x", plain("x")));
            }
            older_log(dir.path(), log, &quads, checkpoint);
            assert_eq!(formats(dir.path()).0.as_bytes(), log, "{case}");
            let mut expected: Vec<String> = expected.iter().map(Quad::to_string).collect();
            expected.sort_unstable();
            for _ in 0..2 {
                let store = open(dir.path());
                assert_eq!(held(&store), expected, "{case}");
                assert_eq!(formats(dir.path()).0, raised, "{case}");
                assert_eq!(converted_files(dir.path()), usize::from(old), "{case}");
            }
            let store = open(dir.path());
            if log != b"NRESEWL5" {
                let again =
                    "INSERT DATA { <urn:n> <urn:p> \"7\"^^<http://www.w3.org/2001/XMLSchema#int> }";
                store.execute_update_str(again).expect("written");
                assert_eq!(
                    held(&store),
                    expected,
                    "{case}: the statement is there already"
                );
            }
            write_on(&store, "later");
            let now = (raised.to_owned(), NEW.1.to_owned());
            assert_eq!(formats(dir.path()), now, "{case}");
        }
    }
}

/// Spec: a replica that started from a raised store never counts as raised, since its primary may be
/// older and send it an old literal. Opened as a primary then, and restored from its image, it is
/// converted.
#[test]
fn a_replica_an_older_primary_wrote_to_is_converted_as_a_primary() {
    let dirs = [(); 5].map(|()| tempfile::tempdir().expect("dir"));
    let [start, primary, replica, backup, restored] = &dirs;
    write_on(&open(start.path()), "a");
    assert_eq!(formats(start.path()), as_text(NEW));
    copy_dir(start.path(), primary.path());
    copy_dir(start.path(), replica.path());
    let engine = Engine::open(primary.path(), EngineConfig::default()).expect("the engine opens");
    let after = engine.snapshot().revision();
    let mut tx = engine.transaction();
    assert!(assert_by_id(&mut tx, &quad("s", untagged("x"))));
    tx.commit().expect("committed");
    let batch = engine.log_since(after, 1 << 20).expect("its log");
    {
        let store = StoreService::new(StoreConfig {
            replica: true,
            ..config(replica.path())
        })
        .expect("the replica opens");
        let expected = nrese_store::LogExpectation {
            after,
            records: batch.records as u64,
            last: batch.last,
            terms: None,
        };
        let stop = nrese_exec::stop::StopSource::new(None, None);
        store
            .apply_replication_log(&batch.frames, &expected, &stop)
            .expect("applied");
        store.settle().expect("settled");
        assert!(
            held(&store)
                .iter()
                .any(|statement| statement.contains("langString"))
        );
        let manifest = store.backup_image(backup.path()).expect("an image");
        let image = backup.path().join(&manifest.file);
        nrese_store::image_backup::place_image(&image, manifest, restored.path(), None)
            .expect("placed");
    }
    assert_eq!(formats(replica.path()).0, OLD.0);
    assert_eq!(formats(restored.path()).1, OLD.1);
    for dir in [replica, restored] {
        let store = open(dir.path());
        assert_eq!(
            held(&store),
            ["<urn:a> <urn:p> \"later\"", "<urn:s> <urn:p> \"x\""]
        );
        assert_eq!(formats(dir.path()).0, NEW.0);
    }
}

/// The first bytes of every log file and checkpoint under `dir`, each with its path.
fn written(dir: &Path, found: &mut Vec<(String, std::path::PathBuf)>) {
    for file in std::fs::read_dir(dir).expect("a listing") {
        let path = file.expect("an entry").path();
        if path.is_dir() {
            written(&path, found);
        } else if path.extension().is_some_and(|e| e == "wal" || e == "nck") {
            let bytes = std::fs::read(&path).expect("a file");
            found.push((String::from_utf8_lossy(&bytes[..8]).into_owned(), path));
        }
    }
}

/// Spec: whatever way a store is written, every log file and checkpoint made is in the store's
/// format, its images included: none of a raised store is in the old one, and none of another
/// is in the new one.
#[test]
fn every_file_written_is_in_the_stores_format() {
    for (format, expected) in [
        (nrese_store::StoreFormat::Raised, NEW),
        (nrese_store::StoreFormat::AsFound, OLD),
        (nrese_store::StoreFormat::Earlier, OLD),
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let store = StoreService::new(StoreConfig {
            format,
            wal_archive: true,
            ..config(dir.path())
        })
        .expect("the store opens");
        let data = "<urn:q> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <urn:r> .\n\
                    <urn:s> <urn:q> <urn:o> .\n";
        let load = |replace: bool| {
            let file = dir.path().join("data.nt");
            std::fs::write(&file, data).expect("a file");
            store
                .bulk_load(&nrese_store::BulkLoadRequest {
                    files: vec![file],
                    replace,
                    graph: nrese_store::GraphTarget::DefaultGraph,
                    invalid: None,
                })
                .expect("loaded");
        };
        let image = |name: &str| {
            let manifest = store
                .backup_image(&dir.path().join(name))
                .expect("an image");
            assert_eq!(manifest.format, "nrese-checkpoint");
        };
        let steps: [(&str, &dyn Fn()); 9] = [
            ("an update", &|| write_on(&store, "a")),
            ("a load", &|| load(false)),
            ("an update after it", &|| write_on(&store, "b")),
            ("the inferences", &|| {
                drop(
                    store
                        .rematerialise(nrese_reasoner::rulesets::Ruleset::Rdfs)
                        .expect("derived"),
                )
            }),
            ("an image", &|| image("one")),
            ("the inferences cleared", &|| {
                store.clear_inferred().expect("cleared");
            }),
            ("a load that replaces", &|| load(true)),
            ("an update after that", &|| write_on(&store, "c")),
            ("another image", &|| image("two")),
        ];
        for (step, run) in steps {
            run();
            store.settle().expect("settled");
            let mut files = Vec::new();
            written(dir.path(), &mut files);
            for (magic, path) in files {
                let of_store = [expected.0, expected.1].contains(&magic.as_str());
                assert!(
                    of_store,
                    "{format:?}, {step}: {} is {magic}",
                    path.display()
                );
            }
        }
        assert!(
            dir.path()
                .join("wal-archive")
                .read_dir()
                .expect("an archive")
                .next()
                .is_some()
        );
    }
}

/// The statements a restore of `backup` with the log of `logs` up to `until` leaves in `target`,
/// before anything converts them.
fn restored(backup: &Path, target: &Path, logs: &[&Path], until: u64) -> Vec<String> {
    let logs: Vec<_> = logs.iter().map(|path| path.to_path_buf()).collect();
    nrese_store::restore_until(backup, target, &logs, Some(until), None).expect("restored");
    let engine = Engine::open(target, EngineConfig::default()).expect("the engine opens");
    statements(&engine.snapshot())
}

/// Opens a restored store and goes on in it: two commits, a checkpoint, and another open.
fn goes_on(dir: &Path, expected: &[String], case: &str) {
    let store = open(dir);
    assert!(held(&store) == expected, "{case}: the statements");
    assert_eq!(formats(dir).0, NEW.0, "{case}");
    write_on(&store, "y1");
    write_on(&store, "y2");
    drop(store);
    assert_eq!(formats(dir), as_text(NEW), "{case}");
    let store = open(dir);
    assert_eq!(held(&store).len(), expected.len() + 2, "{case}");
}

/// Spec: a store can be restored to before its upgrade, to between two commits of its conversion,
/// to its end and to after it, from an image of before and the log. It holds what it held then, and
/// its next open converts what is left. From an image of after, the older log changes nothing.
#[test]
fn a_restore_ends_before_in_or_after_the_conversion() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().expect("dir"));
    let [source, before, after] = &dirs;
    older(source.path(), &five(), false);
    let archiving = |format| StoreConfig {
        wal_archive: true,
        format,
        ..config(source.path())
    };
    {
        let store = StoreService::new(archiving(nrese_store::StoreFormat::AsFound));
        let store = store.expect("the store opens");
        store.backup_image(before.path()).expect("an image");
    }
    let store = StoreService::new(archiving(nrese_store::StoreFormat::Raised));
    let store = store.expect("the store opens");
    write_on(&store, "x");
    assert_eq!(
        store.current_revision(),
        5,
        "three commits of the conversion, one after"
    );
    store.backup_image(after.path()).expect("an image");
    let last = held(&store);
    drop(store);
    let old = format!("^^{}", rdf::LANG_STRING);
    let (archive, log) = (source.path().join("wal-archive"), source.path().join("wal"));
    for (until, left) in [(1, 5), (2, 3), (3, 1), (4, 0), (5, 0)] {
        let case = format!("up to {until}");
        let target = tempfile::tempdir().expect("dir");
        let found = restored(before.path(), target.path(), &[&archive, &log], until);
        let old_ones = found.iter().filter(|statement| statement.contains(&old));
        assert_eq!(old_ones.count(), left, "{case}");
        let mut expected: Vec<String> = last.clone();
        if until < 5 {
            expected.retain(|statement| !statement.contains("later"));
        }
        goes_on(target.path(), &expected, &case);
    }
    let target = tempfile::tempdir().expect("dir");
    let found = restored(after.path(), target.path(), &[&archive, &log], 5);
    assert!(found == last, "from the image of after");
    assert_eq!(formats(target.path()), as_text(NEW));
    goes_on(target.path(), &last, "from the image of after");
}

/// Spec: a log file without a record says nothing of a restored store's statements: given that of
/// another copy, which is raised, a restore of an old image leaves an old store, and its next
/// open converts it.
#[test]
fn an_empty_log_of_another_copy_does_not_say_a_restored_store_is_raised() {
    let dirs = [(); 4].map(|()| tempfile::tempdir().expect("dir"));
    let [source, other, backup, target] = &dirs;
    older(source.path(), &[quad("s", untagged("x"))], true);
    let store = StoreService::new(StoreConfig {
        format: nrese_store::StoreFormat::AsFound,
        ..config(source.path())
    });
    let store = store.expect("the store opens");
    store.backup_image(backup.path()).expect("an image");
    older(other.path(), &[quad("s", plain("x"))], true);
    drop(open(other.path()));
    let log = other.path().join("wal").join(format!("{:020}.wal", 2));
    assert_eq!(std::fs::read(&log).expect("a log file"), NEW.0.as_bytes());
    let found = restored(
        backup.path(),
        target.path(),
        &[&other.path().join("wal")],
        1,
    );
    assert_eq!(found, held(&store));
    assert_eq!(formats(target.path()), as_text(OLD));
    goes_on(
        target.path(),
        &["<urn:s> <urn:p> \"x\"".to_owned()],
        "an empty log",
    );
}

/// Spec: neither does a log with records, of another copy that is raised: a restore of an old image
/// with it looks at the statements it has. In the first case the image covers the log's one record,
/// in the second that record adds a statement of terms the image knows.
#[test]
fn a_log_of_another_copy_does_not_say_a_restored_store_is_raised() {
    let dirs = [(); 6].map(|()| tempfile::tempdir().expect("dir"));
    let [source, backup, covered, added, first, second] = &dirs;
    older(source.path(), &[quad("s", untagged("x"))], true);
    {
        let store = StoreService::new(StoreConfig {
            format: nrese_store::StoreFormat::AsFound,
            ..config(source.path())
        });
        let store = store.expect("the store opens");
        store.backup_image(backup.path()).expect("an image");
    }
    let old = quad("s", untagged("x")).to_string();
    let made = quad("s", plain("x")).to_string();
    let store = StoreService::new(StoreConfig::on_disk(covered.path())).expect("the store opens");
    store
        .execute_update_str("INSERT DATA { <urn:other> <urn:p> \"other\" }")
        .expect("written");
    drop(store);
    assert_eq!(formats(covered.path()), as_text((NEW.0, "")));
    let found = restored(
        backup.path(),
        first.path(),
        &[&covered.path().join("wal")],
        1,
    );
    assert_eq!(found, [old.as_str()]);
    goes_on(first.path(), std::slice::from_ref(&made), "a covered log");

    copy_dir(source.path(), added.path());
    let known = Quad::new(iri("p"), iri("p"), iri("s"), GraphName::DefaultGraph);
    older(added.path(), std::slice::from_ref(&known), false);
    let log = added.path().join("wal").join(format!("{:020}.wal", 2));
    let mut bytes = std::fs::read(&log).expect("a log file");
    bytes[..8].copy_from_slice(NEW.0.as_bytes());
    std::fs::write(&log, bytes).expect("written");
    let found = restored(
        backup.path(),
        second.path(),
        &[&added.path().join("wal")],
        2,
    );
    assert_eq!(found, [known.to_string(), old]);
    goes_on(
        second.path(),
        &[known.to_string(), made],
        "a log with a record more",
    );
}

/// Spec: the engine opened by itself as a replica writes the old format, also over a raised store:
/// nothing checks what its primary's log brings. A raised engine takes no such log.
#[test]
fn the_engine_alone_as_a_replica_writes_the_old_format() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [primary, replica] = &dirs;
    write_on(&open(primary.path()), "a");
    copy_dir(primary.path(), replica.path());
    let engine = Engine::open(primary.path(), EngineConfig::default()).expect("the engine opens");
    let after = engine.snapshot().revision();
    let mut tx = engine.transaction();
    assert!(assert_by_id(&mut tx, &quad("s", untagged("x"))));
    tx.commit().expect("committed");
    let batch = engine.log_since(after, 1 << 20).expect("its log");
    let expected = nrese_store::LogExpectation {
        after,
        records: batch.records as u64,
        last: batch.last,
        terms: None,
    };
    let apply = |as_replica: bool| {
        let config = EngineConfig {
            replica: as_replica,
            ..EngineConfig::default()
        };
        let engine = Engine::open(replica.path(), config).expect("the engine opens");
        let stop = nrese_exec::stop::StopSource::new(None, None);
        let applied = engine.apply_log(&batch.frames, &expected, &stop);
        applied.map(|applied| {
            engine.checkpoint().expect("a checkpoint");
            applied.revision
        })
    };
    assert!(apply(false).is_err(), "a raised engine takes no log");
    assert_eq!(apply(true).expect("applied"), after + 1);
    assert_eq!(formats(replica.path()), as_text(OLD));
    let store = open(replica.path());
    assert_eq!(
        held(&store),
        ["<urn:a> <urn:p> \"later\"", "<urn:s> <urn:p> \"x\""]
    );
    assert_eq!(formats(replica.path()).0, NEW.0);
}

/// Spec: a restore always looks at the statements it ends with, also from an image of a raised
/// store: its log may bring an old literal, as a replica's does, and end in an empty file of a
/// raised copy. And whatever format its caller asks for: an old image with a raised log that it
/// covers stays an old store.
#[test]
fn a_restore_always_looks_at_its_statements() {
    use nrese_engine::{DurabilityConfig, StoreFormat, StoreLock};
    let dirs = [(); 6].map(|()| tempfile::tempdir().expect("dir"));
    let [source, backup, copy, target, raised, old] = &dirs;
    {
        let store = open(source.path());
        write_on(&store, "a");
        store.backup_image(backup.path()).expect("an image");
    }
    assert_eq!(formats(source.path()), as_text(NEW));
    copy_dir(source.path(), copy.path());
    {
        let mut config = EngineConfig::default();
        config.durability.format = StoreFormat::Earlier;
        let engine = Engine::open(copy.path(), config).expect("the engine opens");
        let mut tx = engine.transaction();
        assert!(assert_by_id(&mut tx, &quad("s", untagged("x"))));
        assert_eq!(tx.commit().expect("committed").revision, 2);
    }
    let log = copy.path().join("wal");
    let empty = log.join(format!("{:020}.wal", 3));
    std::fs::write(&empty, NEW.0).expect("a log file");
    let later = "<urn:a> <urn:p> \"later\"".to_owned();
    let found = restored(backup.path(), target.path(), &[&log], 2);
    let literal = quad("s", untagged("x")).to_string();
    assert_eq!(found, [later.clone(), literal]);
    let made = quad("s", plain("x")).to_string();
    goes_on(target.path(), &[later, made.clone()], "a raised image");

    // The log of a new store, its one commit covered by the old image it is put beside.
    let store = StoreService::new(StoreConfig::on_disk(raised.path())).expect("the store opens");
    store
        .execute_update_str("INSERT DATA { <urn:other> <urn:p> \"other\" }")
        .expect("written");
    drop(store);
    older(old.path(), &[quad("s", untagged("x"))], true);
    std::fs::remove_dir_all(old.path().join("wal")).expect("removed");
    copy_dir(&raised.path().join("wal"), &old.path().join("wal"));
    let lock = StoreLock::acquire(old.path()).expect("the lock");
    let asked = DurabilityConfig {
        format: StoreFormat::Raised,
        recover_until: Some(1),
        ..DurabilityConfig::default()
    };
    let recovered = lock.recover_restore(asked, None).expect("recovered");
    assert_eq!(recovered.1, 1);
    drop(recovered);
    assert_eq!(formats(old.path()).0, OLD.0);
    goes_on(old.path(), &[made], "asked for the new format");
}
