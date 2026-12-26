//! What an open does where another program writes the store between its two halves, and the
//! conversion by itself, where a sync fails on its thread.
#![allow(clippy::disallowed_methods)] // literals an earlier version stored

use std::path::Path;

use nrese_engine::{EncodedQuad, Engine, EngineConfig, StoreFormat, TermId};
use nrese_rdf::vocab::rdf;
use nrese_rdf::{Datatype, Literal, NamedNode, Term};

use crate::service::hooks;
use crate::{StoreConfig, StoreService};

/// Asserts `"value"^^rdf:langString` of each subject, by its id: how an earlier version left it.
fn write(dir: &Path, values: &[(&str, &str)]) {
    let engine = Engine::open(dir, EngineConfig::default()).expect("the engine opens");
    let mut tx = engine.transaction();
    let node = |name: &str| Term::from(NamedNode::new_unchecked(format!("urn:{name}")));
    for (subject, value) in values {
        let datatype = Datatype::stored(rdf::LANG_STRING.into_owned());
        let old = Term::from(Literal::new_typed_literal(*value, datatype));
        let quad = EncodedQuad {
            subject: tx.intern(node(subject).as_ref()),
            predicate: tx.intern(node("p").as_ref()),
            object: tx.intern(old.as_ref()),
            graph: TermId::DEFAULT_GRAPH,
        };
        assert!(tx.insert_encoded(quad));
    }
    tx.commit().expect("committed");
}

/// Opens the store with commits of its conversion as small as they get, in the format it has or
/// raised.
fn open(dir: &Path, format: StoreFormat) -> crate::StoreResult<StoreService> {
    StoreService::new(StoreConfig {
        format,
        checkpoint_after_wal_bytes: 1,
        ..StoreConfig::on_disk(dir)
    })
}

/// The subjects the files of originals in `dir` list, sorted.
fn listed(dir: &Path) -> Vec<String> {
    let mut subjects = Vec::new();
    for file in std::fs::read_dir(dir.join("quarantine")).expect("originals") {
        let text = std::fs::read_to_string(file.expect("a file").path()).expect("a text");
        for line in text.lines() {
            let line: serde_json::Value = serde_json::from_str(line).expect("JSON");
            let was = line["was"].as_str().expect("a statement");
            subjects.push(was.split(' ').next().expect("a subject").to_owned());
        }
    }
    subjects.sort_unstable();
    subjects
}

/// Spec: an open converts a store once. One that holds such a value again when it is opened the
/// second time, as another program can write it meanwhile, isn't opened: that program may have
/// begun a conversion of its own. The next open converts it.
#[test]
fn an_open_converts_a_store_once() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().to_owned();
    write(&path, &[("s", "x")]);
    let opens = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = std::rc::Rc::clone(&opens);
    hooks::BETWEEN_OPENS.set(Some(Box::new(move || {
        count.set(count.get() + 1);
        write(&path, &[("s", "y")]);
    })));
    let again =
        StoreService::new(StoreConfig::on_disk(dir.path())).map(|store| store.current_revision());
    assert_eq!(opens.get(), 1);
    let error = again.expect_err("it holds such a value again").to_string();
    assert!(error.contains("the next start converts it"), "{error}");
    let store = StoreService::new(StoreConfig::on_disk(dir.path())).expect("the store opens");
    assert!(!store.engine().needs_conversion());
    assert_eq!(store.untagged_language_strings(), 0);
    assert_eq!(store.config().format, StoreFormat::Raised);
}

/// Spec: where the originals can't be made durable, nothing is committed: the store stays as it
/// was, at its revision, and a later try converts it. The files then list what that one changed.
#[test]
fn originals_whose_sync_fails_leave_the_store_as_it_was() {
    let dir = tempfile::tempdir().expect("dir");
    write(dir.path(), &[("s", "x")]);
    let store = open(dir.path(), StoreFormat::AsFound).expect("the store opens");
    let quarantine = dir.path().join("quarantine");
    nrese_engine::fault_points::fail_dir_sync_after(Some((&quarantine, 0)));
    let refused = store.make_plain().expect("an answer");
    nrese_engine::fault_points::fail_dir_sync_after(None);
    assert_eq!((refused.left, refused.converted), (1, 0), "{refused:?}");
    assert!(refused.unconverted.is_some(), "{refused:?}");
    assert_eq!(store.untagged_language_strings(), 1);
    assert_eq!(store.current_revision(), 1);
    let done = store.make_plain().expect("converted");
    assert_eq!((done.converted, done.unconverted), (1, None));
    assert_eq!(store.untagged_language_strings(), 0);
    assert_eq!(listed(dir.path()), ["<urn:s>"]);
}

/// Spec: once a piece is committed, a refusal of the next is an error: half the values would
/// be plain strings and half not. It says that the next start goes on. A start that is refused
/// before it commits anything is an error too, and one that isn't goes on.
#[test]
fn a_store_of_which_a_part_is_converted_opens_only_once_the_rest_is() {
    let dir = tempfile::tempdir().expect("dir");
    let long = "x".repeat(1 << 20);
    write(dir.path(), &[("s1", &long), ("s2", "y"), ("s3", "z")]);
    {
        let store = open(dir.path(), StoreFormat::AsFound).expect("the store opens");
        // The first piece's originals are made durable, the second's aren't.
        let quarantine = dir.path().join("quarantine");
        nrese_engine::fault_points::fail_dir_sync_after(Some((&quarantine, 1)));
        let stopped = store.make_plain();
        nrese_engine::fault_points::fail_dir_sync_after(None);
        let error = stopped
            .expect_err("the second piece is refused")
            .to_string();
        assert!(error.contains("next start goes on"), "{error}");
        assert_eq!(store.current_revision(), 2, "the first piece stays");
        assert_eq!(store.untagged_language_strings(), 2);
    }
    // A directory where the originals are written first: their file can't be made.
    let aside = dir.path().join("quarantine/converted.partial");
    std::fs::create_dir(&aside).expect("a directory");
    let refused = open(dir.path(), StoreFormat::Raised).map(|store| store.current_revision());
    let error = refused
        .expect_err("two of three values are old")
        .to_string();
    assert!(error.contains("next start goes on"), "{error}");
    std::fs::remove_dir(&aside).expect("removed");
    let store = open(dir.path(), StoreFormat::Raised).expect("the store opens");
    assert!(!store.engine().needs_conversion());
    assert_eq!(store.untagged_language_strings(), 0);
    assert_eq!(store.current_revision(), 3);
    assert_eq!(listed(dir.path()), ["<urn:s1>", "<urn:s2>", "<urn:s3>"]);
}

/// Spec: the originals of a commit that never was say nothing of a later commit that takes its
/// revision: a store none of which is converted opens as it was where its conversion is refused,
/// with what was written since. Here the later commit is one after a refusal, then the one of
/// the configured ontology, whose statement is new.
#[test]
fn a_later_commit_does_not_make_originals_count() {
    for ontology in [false, true] {
        let [dir, files] = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
        write(dir.path(), &[("s", "x")]);
        let quarantine = dir.path().join("quarantine");
        if ontology {
            // What a crash between the originals and their commit leaves.
            std::fs::create_dir(&quarantine).expect("a directory");
            let file = quarantine.join(format!("converted-{:020}-1.jsonl", 2));
            std::fs::write(file, "{}\n").expect("a file");
        } else {
            let store = open(dir.path(), StoreFormat::AsFound).expect("the store opens");
            nrese_engine::fault_points::fail_dir_sync_after(Some((&quarantine, 0)));
            let refused = store.make_plain().expect("an answer");
            nrese_engine::fault_points::fail_dir_sync_after(None);
            assert!(refused.unconverted.is_some(), "{refused:?}");
            drop(store);
            write(dir.path(), &[("t", "x")]);
        }
        // A directory where the originals are written first: their file can't be made.
        std::fs::create_dir(quarantine.join("converted.partial")).expect("a directory");
        let file = files.path().join("ontology.nt");
        std::fs::write(&file, "<urn:o> <urn:p> <urn:o> .\n").expect("a file");
        let store = StoreService::new(StoreConfig {
            ontology_path: ontology.then_some(file),
            ..StoreConfig::on_disk(dir.path())
        })
        .unwrap_or_else(|error| panic!("ontology {ontology}: {error}"));
        assert_eq!(store.current_revision(), 2, "ontology {ontology}");
        assert_eq!(store.untagged_language_strings(), 1, "ontology {ontology}");
        let held = store.read_snapshot(None).expect("a snapshot").len();
        assert_eq!(held, 2, "ontology {ontology}");
    }
}

/// Spec: an open that converts nothing, a replica's or that of a command that only reads, doesn't
/// touch the originals, and one that couldn't be removed doesn't stop it.
#[test]
fn an_open_that_converts_nothing_leaves_the_originals() {
    let dir = tempfile::tempdir().expect("dir");
    write(dir.path(), &[("s", "x")]);
    // A directory by the name of a file of a commit that never was: no file, so not removed.
    let left = dir
        .path()
        .join("quarantine")
        .join(format!("converted-{:020}-1.jsonl", 9));
    std::fs::create_dir_all(&left).expect("a directory");
    for (format, replica) in [(StoreFormat::AsFound, false), (StoreFormat::Raised, true)] {
        let store = StoreService::new(StoreConfig {
            format,
            replica,
            ..StoreConfig::on_disk(dir.path())
        })
        .unwrap_or_else(|error| panic!("{format:?}, replica {replica}: {error}"));
        assert_eq!(store.untagged_language_strings(), 1);
        assert!(left.is_dir());
    }
}
