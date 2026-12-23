//! A store an earlier version wrote may hold `"x"^^rdf:langString` or
//! `"x"^^rdf:dirLangString`, which RDF doesn't have: those datatypes need a language tag
//! (RDF 1.2 Concepts §3.3), and no reader takes one. Opened for writing, such a store holds
//! the plain string `"x"` instead, in every statement and inside triple terms, and
//! `quarantine/converted-<revision>-<time>.jsonl` of its directory keeps what each changed
//! statement was: one JSON object a line, `was` and `now` in N-Quads, and `joined` where the store held
//! `now` already.

use std::path::Path;
use std::sync::Arc;

use nrese_engine::{Engine, EngineConfig};
use nrese_rdf::vocab::{rdf, xsd};
use nrese_rdf::{
    BaseDirection, BlankNode, Datatype, GraphName, Literal, NamedNode, NamedNodeRef,
    NamedOrBlankNode, Quad, Term, Triple,
};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::catalog::{Catalog, RepositoryRules, RepositorySettings, write_settings};
use nrese_store::{
    CancellationToken, DEFAULT_SHAPES_GRAPH, DatasetBackupFormat, DatasetRestoreRequest,
    GateSeverity, LogExpectation, MutationCommand, MutationPipeline, ReadScope, ShaclGate,
    ShaclValidationRequest, StoreConfig, StoreService,
};

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("urn:{name}"))
}

/// `"x"` of a language datatype without its tag, as an earlier version stored it.
fn untagged(datatype: NamedNodeRef<'_>) -> Literal {
    Literal::new_typed_literal("x", Datatype::stored(datatype.into_owned()))
}

fn quad(subject: &str, property: &str, object: impl Into<Term>) -> Quad {
    Quad::new(iri(subject), iri(property), object, GraphName::DefaultGraph)
}

/// Asserts `quad` by its terms' ids, unchecked: how a store comes to hold what no way of writing
/// takes any more.
fn assert_by_id(tx: &mut nrese_engine::Transaction<'_>, quad: &Quad) -> bool {
    let encoded = nrese_engine::EncodedQuad {
        subject: tx.intern(quad.subject.as_ref().into()),
        predicate: tx.intern(quad.predicate.as_ref().into()),
        object: tx.intern(quad.object.as_ref()),
        graph: match &quad.graph_name {
            GraphName::NamedNode(graph) => tx.intern(graph.as_ref().into()),
            _ => nrese_engine::TermId::DEFAULT_GRAPH,
        },
    };
    tx.insert_encoded(encoded)
}

/// The directory `dir` as a store that held `quads` left it.
fn written(dir: &Path, quads: &[Quad]) {
    let engine = Engine::open(dir, EngineConfig::default()).expect("a new store");
    let mut tx = engine.transaction();
    for quad in quads {
        assert!(assert_by_id(&mut tx, quad), "{quad}");
    }
    tx.commit().expect("committed");
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a directory");
    for entry in std::fs::read_dir(from).expect("a listing") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("a type").is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copied");
        }
    }
}

fn open(dir: &Path) -> StoreService {
    StoreService::new(StoreConfig::on_disk(dir)).expect("the store opens")
}

fn export(store: &StoreService) -> Vec<u8> {
    store
        .export_dataset(&ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("an export")
        .payload
}

/// The store's asserted statements in N-Quads, sorted.
fn lines(store: &StoreService) -> Vec<String> {
    let text = String::from_utf8(export(store)).expect("UTF-8");
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    lines.sort_unstable();
    lines
}

/// The files of originals in `dir`, each name with its text, sorted.
fn originals(dir: &Path) -> Vec<(String, String)> {
    let Ok(files) = std::fs::read_dir(dir.join("quarantine")) else {
        return Vec::new();
    };
    let mut kept: Vec<(String, String)> = files
        .map(|file| file.expect("an entry"))
        .map(|file| (file.file_name().to_string_lossy().into_owned(), file.path()))
        .filter(|(name, _)| name.starts_with("converted-") && name.ends_with(".jsonl"))
        .map(|(name, path)| (name, std::fs::read_to_string(path).expect("a record")))
        .collect();
    kept.sort_unstable();
    kept
}

/// The record's lines: `was`, `now` and `joined`, sorted.
fn record(dir: &Path) -> Vec<(String, String, bool)> {
    let mut kept: Vec<(String, String, bool)> = originals(dir)
        .into_iter()
        .map(|(_, text)| text)
        .flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
        .map(|line| {
            let line: serde_json::Value = serde_json::from_str(&line).expect("JSON");
            let text = |member: &str| line[member].as_str().expect("a statement").to_owned();
            let joined = line["joined"].as_bool().expect("a boolean");
            (text("was"), text("now"), joined)
        })
        .collect();
    kept.sort_unstable();
    kept
}

/// Spec: a flat literal, a directional one in a named graph, and one two triple terms deep are
/// plain strings after a writable open and after the next; tagged strings, other datatypes and
/// blank nodes stay; and the export, which no reader took before, loads back whole.
#[test]
fn every_statement_holds_the_plain_string_after_a_writable_open() {
    let dir = tempfile::tempdir().expect("dir");
    let inner = Triple::new(iri("a"), iri("b"), untagged(rdf::LANG_STRING));
    let nested = Triple::new(iri("c"), iri("d"), inner);
    let mut named = quad("s2", "p", untagged(rdf::DIR_LANG_STRING));
    named.graph_name = iri("g").into();
    let directional =
        Literal::new_directional_language_tagged_literal_unchecked("x", "ar", BaseDirection::Rtl);
    let mut blank = quad("s7", "p", BlankNode::new_unchecked("o"));
    blank.graph_name = iri("g").into();
    let quads = [
        quad("s1", "p", untagged(rdf::LANG_STRING)),
        named,
        quad("s3", "p", nested),
        quad(
            "s4",
            "p",
            Literal::new_language_tagged_literal_unchecked("x", "en"),
        ),
        quad("s5", "p", directional),
        quad(
            "s6",
            "p",
            Literal::new_typed_literal("x", Datatype::new(xsd::TOKEN.into_owned()).unwrap()),
        ),
        blank,
    ];
    written(dir.path(), &quads);
    let mut expected = [
        "<urn:s1> <urn:p> \"x\" .",
        "<urn:s2> <urn:p> \"x\" <urn:g> .",
        "<urn:s3> <urn:p> <<( <urn:c> <urn:d> <<( <urn:a> <urn:b> \"x\" )>> )>> .",
        "<urn:s4> <urn:p> \"x\"@en .",
        "<urn:s5> <urn:p> \"x\"@ar--rtl .",
        "<urn:s6> <urn:p> \"x\"^^<http://www.w3.org/2001/XMLSchema#token> .",
        "<urn:s7> <urn:p> _:o <urn:g> .",
    ];
    expected.sort_unstable();
    assert_eq!(lines(&open(dir.path())), expected, "after the first open");
    let store = open(dir.path());
    assert_eq!(lines(&store), expected, "after the next");

    let fresh = StoreService::new(StoreConfig::in_memory()).expect("store");
    let report = fresh
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: export(&store),
        })
        .expect("the export loads back");
    assert_eq!(report.quad_count, expected.len() as u64);
}

/// Spec: `"x"`, `"x"^^rdf:langString` and `"x"^^rdf:dirLangString` with one subject, predicate
/// and graph are three statements before and one after. The record names all three: the two
/// that changed, and that the third was held already.
#[test]
fn three_statements_that_become_one_are_all_in_the_record() {
    let dir = tempfile::tempdir().expect("dir");
    written(
        dir.path(),
        &[
            quad("s", "p", Literal::new_simple_literal("x")),
            quad("s", "p", untagged(rdf::LANG_STRING)),
            quad("s", "p", untagged(rdf::DIR_LANG_STRING)),
        ],
    );
    let plain = "<urn:s> <urn:p> \"x\" .";
    assert_eq!(lines(&open(dir.path())), [plain]);
    let was = |name: &str| format!("<urn:s> <urn:p> \"x\"^^<{RDF}{name}> .");
    assert_eq!(
        record(dir.path()),
        [
            (was("dirLangString"), plain.to_owned(), true),
            (was("langString"), plain.to_owned(), true),
        ]
    );
}

/// Spec: the conversion is done once: the next open changes nothing, neither the store's
/// revision nor the record.
#[test]
fn a_second_open_commits_nothing() {
    let dir = tempfile::tempdir().expect("dir");
    written(dir.path(), &[quad("s", "p", untagged(rdf::LANG_STRING))]);
    let observed = || {
        let store = open(dir.path());
        (lines(&store), store.current_revision(), record(dir.path()))
    };
    let first = observed();
    assert_eq!(first.0, ["<urn:s> <urn:p> \"x\" ."]);
    assert_eq!(first.2.len(), 1, "{:?}", first.2);
    assert_eq!(observed(), first);
    let names: Vec<String> = originals(dir.path())
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let of_revision = format!("converted-{:020}-", first.1);
    assert!(
        matches!(names.as_slice(), [name] if name.starts_with(&of_revision)),
        "{names:?}"
    );
}

/// Spec (docs/ops/replication.md): a replica's content is its primary's. Opened, it holds what
/// it held, at the same revision, and keeps no record; the primary's conversion reaches it with
/// the primary's log.
#[test]
fn a_replica_takes_the_conversion_from_its_primary() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [primary_dir, replica_dir] = &dirs;
    written(
        primary_dir.path(),
        &[quad("s", "p", untagged(rdf::LANG_STRING))],
    );
    copy_dir(primary_dir.path(), replica_dir.path());
    let replica = StoreService::new(StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(replica_dir.path())
    })
    .expect("the replica opens");
    let after = replica.current_revision();
    assert_eq!(
        lines(&replica),
        [format!("<urn:s> <urn:p> \"x\"^^<{RDF}langString> .")]
    );
    assert_eq!((after, record(replica_dir.path())), (1, Vec::new()));

    let primary = open(primary_dir.path());
    let last = primary.current_revision();
    if last > after {
        let batch = primary.replication_log(after, 1 << 20).expect("its log");
        let expected = LogExpectation {
            after,
            records: batch.records as u64,
            last: batch.last,
            terms: None,
        };
        let stop = nrese_exec::stop::StopSource::new(None, None);
        replica
            .apply_replication_log(&batch.frames, &expected, &stop)
            .expect("applied");
    }
    assert_eq!(lines(&replica), ["<urn:s> <urn:p> \"x\" ."]);
    assert_eq!(replica.current_revision(), last);
}

/// Spec: under an enforcing gate, a shape that asks for `rdf:langString` took the old literal
/// and doesn't take the plain string. The conversion tells the violation, the store opens
/// converted all the same, a validation reports the violation, and the gate, which refuses what a commit introduces, lets
/// another statement in and refuses a second such violation.
#[test]
fn a_shape_that_refuses_the_plain_string_does_not_keep_the_store_shut() {
    let dir = tempfile::tempdir().expect("dir");
    let sh = |name: &str| NamedNode::new_unchecked(format!("http://www.w3.org/ns/shacl#{name}"));
    let property = BlankNode::new_unchecked("property");
    let shape = |subject: Term, predicate: NamedNode, object: Term| {
        let subject = NamedOrBlankNode::try_from(subject).expect("a subject");
        let graph = NamedNode::new_unchecked(DEFAULT_SHAPES_GRAPH);
        Quad::new(subject, predicate, object, graph)
    };
    let (node, property) = (Term::from(iri("shape")), Term::from(property));
    written(
        dir.path(),
        &[
            quad("s", "p", untagged(rdf::LANG_STRING)),
            shape(node.clone(), rdf::TYPE.into_owned(), sh("NodeShape").into()),
            shape(node.clone(), sh("targetSubjectsOf"), iri("p").into()),
            shape(node, sh("property"), property.clone()),
            shape(property.clone(), sh("path"), iri("p").into()),
            shape(
                property,
                sh("datatype"),
                rdf::LANG_STRING.into_owned().into(),
            ),
        ],
    );
    let gated = |dir: &Path| StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        ..StoreConfig::on_disk(dir)
    };
    let copy = tempfile::tempdir().expect("dir");
    copy_dir(dir.path(), copy.path());
    let store = StoreService::new(gated(dir.path())).expect("the store opens");
    let held = lines(&store);
    let plain = "<urn:s> <urn:p> \"x\" .".to_owned();
    assert!(held.contains(&plain), "{held:#?}");
    let validation = store
        .validate_shacl(
            &ReadScope::All,
            &ShaclValidationRequest::default(),
            &CancellationToken::new(),
        )
        .expect("a validation");
    let results = validation.report.results_text();
    assert_eq!(results.len(), 1, "{results:#?}");
    assert_eq!(results[0].value.as_deref(), Some("\"x\""));
    let done = StoreService::new(StoreConfig {
        convert_language_strings: false,
        ..gated(copy.path())
    })
    .expect("the copy opens")
    .convert_language_strings()
    .expect("converted");
    let told = done.shacl.as_deref().unwrap_or_default();
    assert!(told.contains("1 SHACL result(s)"), "{done:?}");

    let gated = MutationPipeline::new(
        Arc::new(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Disabled,
        ))),
    );
    gated
        .execute_update_str("INSERT DATA { <urn:other> <urn:q> \"y\" }")
        .expect("another statement");
    assert!(
        gated
            .execute_update_str("INSERT DATA { <urn:other> <urn:p> \"y\" }")
            .is_err(),
        "a second violation"
    );
}

/// A write of the quads as they are, through the pipeline: what an earlier version's update
/// made.
#[derive(Debug)]
struct Stored(Vec<Quad>);

impl nrese_store::DeltaPlanner for Stored {
    fn name(&self) -> &str {
        "stored"
    }

    fn plan(
        &self,
        tx: &mut nrese_engine::Transaction<'_>,
        _: &nrese_store::Requester,
        _: &nrese_store::UpdateContext<'_>,
    ) -> Result<(), nrese_store::StoreError> {
        for quad in &self.0 {
            assert_by_id(tx, quad);
        }
        Ok(())
    }
}

/// Spec: what the rules derived from the old literal is derived again from the plain string:
/// over an RDFS store with `p` a subproperty of `q`, opened as a server's start does (the
/// inferences made again where they aren't current), `s q ?o` is the plain string alone.
#[test]
fn inferences_from_the_old_literal_are_derived_again() {
    let dir = tempfile::tempdir().expect("dir");
    let rdfs = ReasonerConfig::for_mode(ReasoningMode::Rdfs);
    let program = rdfs.materialised_program().expect("RDFS has rules");
    let derived = |store: &StoreService| -> Vec<serde_json::Value> {
        let answer = store
            .execute_query_str("SELECT ?o WHERE { <urn:s> <urn:q> ?o }")
            .expect("an answer");
        let answer: serde_json::Value = serde_json::from_slice(&answer.payload).expect("JSON");
        let rows = answer["results"]["bindings"].as_array().expect("rows");
        rows.iter().map(|row| row["o"].clone()).collect()
    };
    {
        let store = open(dir.path());
        store.rematerialise(&program).expect("RDFS");
        let pipeline = MutationPipeline::new(
            Arc::new(store),
            Arc::new(ReasonerService::new(rdfs.clone())),
        );
        let sub_property = Quad::new(
            iri("p"),
            NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#subPropertyOf"),
            iri("q"),
            GraphName::DefaultGraph,
        );
        let quads = vec![sub_property, quad("s", "p", untagged(rdf::LANG_STRING))];
        pipeline
            .apply_as_owner(MutationCommand::Delta(Arc::new(Stored(quads))))
            .expect("written");
        let old = derived(pipeline.store());
        assert_eq!(old.len(), 1, "{old:?}");
        assert_eq!(old[0]["datatype"], format!("{RDF}langString"));
    }
    let store = open(dir.path());
    if !store.reasoning_is_current(&program) {
        store.rematerialise(&program).expect("derived again");
    }
    assert_eq!(
        derived(&store),
        [serde_json::json!({ "type": "literal", "value": "x" })]
    );
}

/// Spec: the originals are on disk before the commit, so a crash between them leaves the old
/// literals and a file for a commit that never was. The next open converts the store, writes the
/// originals to a file of its own, and leaves the first as it is.
#[test]
fn a_crash_between_the_originals_and_the_commit_keeps_both_files() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [whole, crashed] = &dirs;
    written(
        whole.path(),
        &[
            quad("s", "p", untagged(rdf::LANG_STRING)),
            quad("s", "p", untagged(rdf::DIR_LANG_STRING)),
        ],
    );
    copy_dir(whole.path(), crashed.path());
    drop(open(whole.path()));
    let converted = record(whole.path());
    assert_eq!(converted.len(), 2, "{converted:#?}");
    // Of the two, the one converted second found the plain string there.
    assert_eq!(converted.iter().filter(|(_, _, joined)| *joined).count(), 1);
    // What the crash leaves: the store as it was, with the originals of the conversion.
    copy_dir(
        &whole.path().join("quarantine"),
        &crashed.path().join("quarantine"),
    );
    let first = originals(crashed.path());
    assert_eq!(lines(&open(crashed.path())), ["<urn:s> <urn:p> \"x\" ."]);
    let both = originals(crashed.path());
    assert_eq!(both.len(), 2, "{both:#?}");
    assert!(both.contains(&first[0]), "{both:#?}");
    assert_eq!(both[0].1, both[1].1);
}

/// Spec: where the originals can't be written, or not made durable, nothing is committed: the
/// store opens as it was, at its revision, and the next open converts it.
#[test]
fn originals_that_cannot_be_written_leave_the_store_as_it_was() {
    let old = format!("<urn:s> <urn:p> \"x\"^^<{RDF}langString> .");
    let plain = "<urn:s> <urn:p> \"x\" .";
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [unwritable, unsynced] = &dirs;
    for dir in [unwritable, unsynced] {
        written(dir.path(), &[quad("s", "p", untagged(rdf::LANG_STRING))]);
    }
    // A directory where the originals are written first: their file can't be made.
    let aside = unwritable.path().join("quarantine/converted.partial");
    std::fs::create_dir_all(&aside).expect("a directory");
    {
        let store = open(unwritable.path());
        assert_eq!(lines(&store), [old.as_str()]);
        assert_eq!(store.current_revision(), 1);
        assert_eq!(originals(unwritable.path()), []);
    }
    std::fs::remove_dir(&aside).expect("removed");
    assert_eq!(lines(&open(unwritable.path())), [plain]);
    assert_eq!(record(unwritable.path()).len(), 1);

    let store = StoreService::new(StoreConfig {
        convert_language_strings: false,
        ..StoreConfig::on_disk(unsynced.path())
    })
    .expect("the store opens");
    let quarantine = unsynced.path().join("quarantine");
    nrese_engine::fault_points::fail_dir_sync_after(Some((&quarantine, 0)));
    let refused = store.convert_language_strings().expect("an answer");
    nrese_engine::fault_points::fail_dir_sync_after(None);
    assert_eq!(lines(&store), [old.as_str()]);
    assert_eq!(store.current_revision(), 1);
    assert_eq!((refused.found, refused.converted), (1, 0), "{refused:?}");
    assert!(refused.unconverted.is_some(), "{refused:?}");
    let done = store.convert_language_strings().expect("converted");
    assert_eq!((done.converted, done.unconverted), (1, None));
    assert_eq!(lines(&store), [plain]);
}

/// Spec (`rdf.max_triple_term_depth`): lowering the setting refuses new deeper terms only. A
/// stored triple term deeper than it is converted, to the depth it has.
#[test]
fn a_stored_triple_term_past_a_lowered_setting_is_converted() {
    let dir = tempfile::tempdir().expect("dir");
    let inner = Triple::new(iri("a"), iri("b"), untagged(rdf::LANG_STRING));
    let nested = Triple::new(iri("c"), iri("d"), inner);
    written(dir.path(), &[quad("s", "p", nested)]);
    let store = StoreService::new(StoreConfig {
        max_triple_term_depth: 1,
        ..StoreConfig::on_disk(dir.path())
    })
    .expect("the store opens");
    assert_eq!(
        lines(&store),
        ["<urn:s> <urn:p> <<( <urn:c> <urn:d> <<( <urn:a> <urn:b> \"x\" )>> )>> ."]
    );
}

/// Spec: a configured ontology file gives the plain string for the literal an earlier version
/// took from the same file, before the store's own is converted. The two are one statement, the
/// record says the store held it already, and the next open adds and converts nothing.
#[test]
fn an_ontology_file_that_gives_the_plain_string_joins_the_stored_literal() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().expect("dir"));
    let [dir, files] = &dirs;
    written(dir.path(), &[quad("s", "p", untagged(rdf::LANG_STRING))]);
    let ontology = files.path().join("ontology.nt");
    std::fs::write(&ontology, "<urn:s> <urn:p> \"x\" .\n").expect("a file");
    let observed = || {
        let store = StoreService::new(StoreConfig {
            ontology_path: Some(ontology.clone()),
            ..StoreConfig::on_disk(dir.path())
        })
        .expect("the store opens");
        (lines(&store), store.current_revision(), record(dir.path()))
    };
    let first = observed();
    let plain = "<urn:s> <urn:p> \"x\" .".to_owned();
    assert_eq!(first.0, [plain.clone()]);
    let was = format!("<urn:s> <urn:p> \"x\"^^<{RDF}langString> .");
    assert_eq!(first.2, [(was, plain, true)]);
    assert_eq!(observed(), first);
}

/// Spec: a stored ruleset that concludes such a literal keeps its meaning, so the inferences hold
/// it again after the stated ones are converted. Only stated ones are converted: the next open
/// publishes nothing, keeps the record and derives nothing anew (the inferences' marker isn't
/// written again).
#[test]
fn a_ruleset_that_derives_the_old_literal_converts_nothing_at_the_next_open() {
    let dir = tempfile::tempdir().expect("dir");
    let catalog = || {
        let reasoner = ReasonerService::new(ReasonerConfig::default());
        Catalog::open(open(dir.path()), reasoner).expect("the catalogue opens")
    };
    catalog()
        .create("r", RepositorySettings::default())
        .expect("created");
    let repository = dir.path().join("repositories").join("r");
    written(&repository, &[quad("s", "p", untagged(rdf::LANG_STRING))]);
    let settings = RepositorySettings {
        reasoning: Some("custom".to_owned()),
        rules: Some(RepositoryRules {
            name: "user.pie".to_owned(),
            format: "pie".to_owned(),
            text: format!(
                "Rules\n{{\nId: conclusion\n  s <urn:p> o\n  ---\n  \
                 s <urn:old> \"x\"^^<{RDF}langString>\n}}\n"
            ),
        }),
        ..RepositorySettings::default()
    };
    write_settings(&repository.join("repository.json"), &settings).expect("settings");
    let observed = || {
        let catalog = catalog();
        let (_, pipeline) = catalog.observe("r").expect("the repository opens");
        let store = pipeline.store();
        let answer = store
            .execute_query_str("SELECT ?o WHERE { <urn:s> <urn:old> ?o }")
            .expect("an answer");
        let answer = String::from_utf8(answer.payload).expect("UTF-8");
        let marker = std::fs::metadata(repository.join("reasoning.state")).expect("a marker");
        (
            lines(store),
            answer.contains(&format!("{RDF}langString")),
            store.current_revision(),
            record(&repository),
            marker.modified().expect("a time"),
        )
    };
    let first = observed();
    assert_eq!(first.0, ["<urn:s> <urn:p> \"x\" ."]);
    assert!(first.1, "the rule's conclusion is there");
    assert_eq!(first.3.len(), 1);
    assert_eq!(observed(), first);
}
