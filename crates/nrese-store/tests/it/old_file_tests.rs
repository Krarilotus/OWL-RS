//! Files an earlier version exported may hold `"x"^^rdf:langString` or `"x"^^rdf:dirLangString`,
//! which RDF doesn't have: those datatypes need a language tag (RDF 1.2 Concepts §3.3). A
//! restore, a replacing load, and a load of the formats that version read them in read the plain
//! string `"x"` instead, count it, and lose nothing beside it. Any other load quarantines the
//! statement.

use std::path::Path;
use std::sync::Arc;

use nrese_rdf::vocab::rdf;
use nrese_rdf::{
    Datatype, GraphName, Literal, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad, Term, Triple,
};
use nrese_rdf_io::{RdfFormat, RdfSerializer};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::catalog::Catalog;
use nrese_store::{
    BulkLoadRequest, DatasetBackupFormat, DatasetRestoreRequest, GraphTarget, InvalidStatements,
    MutationPipeline, ReadScope, SolutionsResultFormat, SparqlQueryRequest, StoreConfig,
    StoreService,
};

use crate::support::Writes;

fn iri(name: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{name}"))
}

fn untagged(value: &str, datatype: NamedNodeRef<'_>) -> Term {
    Literal::new_typed_literal(value, Datatype::stored(datatype.into_owned())).into()
}

fn quad(subject: &str, property: &str, object: impl Into<Term>) -> Quad {
    let subject = NamedOrBlankNode::from(iri(subject));
    Quad::new(subject, iri(property), object, GraphName::DefaultGraph)
}

/// `quads` in `format`, as an earlier version exported them.
fn exported(format: RdfFormat, quads: &[Quad]) -> Vec<u8> {
    let mut writer = RdfSerializer::from_format(format).for_writer(Vec::new());
    for quad in quads {
        writer.serialize_quad(quad).expect("written");
    }
    writer.finish().expect("finished")
}

/// Six statements, a literal of each language datatype among its subject's others.
fn older() -> Vec<Quad> {
    vec![
        quad("a", "p1", Literal::new_simple_literal("one")),
        quad("a", "p2", untagged("two", rdf::LANG_STRING)),
        quad("a", "p3", Literal::new_simple_literal("three")),
        quad("a", "p4", iri("b")),
        quad("b", "p1", untagged("four", rdf::DIR_LANG_STRING)),
        quad(
            "b",
            "p2",
            Literal::new_language_tagged_literal("five", "en").expect("a tag"),
        ),
    ]
}

/// The example a report from `file` has of line `line` (from 1) of `payload`, N-Quads in the
/// default graph.
fn example(file: &str, payload: &[u8], line: usize) -> String {
    let lines = String::from_utf8_lossy(payload);
    let before: usize = lines
        .split_inclusive('\n')
        .take(line - 1)
        .map(str::len)
        .sum();
    let text = lines.lines().nth(line - 1).expect("the line");
    let start = text.trim_end_matches(" .");
    format!("{file}, byte {}: {start}", before + text.len())
}

/// What the store holds, in N-Quads, sorted.
fn held(store: &StoreService) -> Vec<String> {
    let export = store
        .export_dataset(&ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("an export");
    let text = String::from_utf8(export.payload).expect("UTF-8");
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    lines.sort_unstable();
    lines
}

/// `quads`' statements with their untagged literals as plain strings, as [`held`] gives them.
fn plain(quads: &[Quad]) -> Vec<String> {
    let text = String::from_utf8(exported(RdfFormat::NQuads, quads)).expect("UTF-8");
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| {
            line.replace(&format!("^^{}", rdf::LANG_STRING), "")
                .replace(&format!("^^{}", rdf::DIR_LANG_STRING), "")
        })
        .collect();
    lines.sort_unstable();
    lines
}

fn store() -> StoreService {
    StoreService::new(StoreConfig::in_memory()).expect("store")
}

fn request(file: &Path, replace: bool, invalid: InvalidStatements) -> BulkLoadRequest {
    BulkLoadRequest {
        files: vec![file.to_path_buf()],
        replace,
        graph: GraphTarget::DefaultGraph,
        invalid: Some(invalid),
    }
}

/// Spec: an export with such literals loads back whole, strict or not, by a replacing load in
/// every format and by any load in RDF/XML, JSON-LD and Binary RDF; the report counts the two
/// repaired statements and none quarantined. By a plain load of the other formats the two are
/// quarantined, in Turtle and TriG with their subjects' others, and strict refuses the file.
#[test]
fn an_older_export_loads_back_whole() {
    let dir = tempfile::tempdir().expect("dir");
    let quads = older();
    let whole = plain(&quads);
    assert_eq!(whole.len(), 6);
    let mut wrong = Vec::new();
    for format in RdfFormat::ALL {
        if format == RdfFormat::N3 {
            continue; // No export of a store is N3.
        }
        let file = dir.path().join(format!("old.{}", format.file_extension()));
        std::fs::write(&file, exported(format, &quads)).expect("a file");
        let took_it = matches!(
            format,
            RdfFormat::RdfXml | RdfFormat::JsonLd | RdfFormat::BinaryRdf
        );
        let lines = matches!(format, RdfFormat::NTriples | RdfFormat::NQuads);
        for replace in [true, false] {
            for invalid in [InvalidStatements::Quarantine, InvalidStatements::Strict] {
                let store = store();
                let loaded = store.bulk_load(&request(&file, replace, invalid));
                let got = loaded.map(|report| {
                    (
                        report.parsed,
                        report.repaired.count,
                        report.quarantined,
                        report.quad_count,
                        held(&store),
                    )
                });
                let right = match (&got, replace || took_it) {
                    (Ok(got), true) => *got == (6, 2, 0, 6, whole.clone()),
                    // Turtle and TriG write a subject's statements as one.
                    (Ok((parsed, repaired, quarantined, count, held)), false) => {
                        (*repaired, *quarantined) == (0, 6 - *count)
                            && (parsed == count && held.len() as u64 == *count)
                            && (*count == 4 || !lines)
                            && invalid == InvalidStatements::Quarantine
                    }
                    (Err(_), repairs) => !repairs && invalid == InvalidStatements::Strict,
                };
                if !right {
                    wrong.push(format!("{format}, replace {replace}, {invalid:?}: {got:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: a restore reads such literals too, at any depth of triple terms and in named graphs,
/// and its report gives them as the backup has them, less the graph and what is around the
/// literal.
#[test]
fn an_older_backup_restores_whole() {
    let mut quads = older();
    let inner = Triple::new(iri("s"), iri("p"), untagged("deep", rdf::LANG_STRING));
    quads.push(quad("c", "p", Triple::new(iri("t"), iri("p"), inner)));
    quads[4].graph_name = iri("g").into();
    let store = store();
    let payload = exported(RdfFormat::NQuads, &quads);
    let report = store
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: payload.clone(),
        })
        .expect("restored");
    assert_eq!(held(&store), plain(&quads));
    assert_eq!((report.read, report.merged, report.quad_count), (7, 0, 7));
    assert_eq!(report.repaired.count, 3);
    let end = payload.len() - 1;
    let deep = untagged("deep", rdf::LANG_STRING);
    let examples = [
        example("the backup", &payload, 2),
        example("the backup", &payload, 5).replace(&format!(" {}", iri("g")), ""),
        format!("the backup, byte {end}: {} {} … {deep}", iri("c"), iri("p")),
    ];
    assert_eq!(report.repaired.examples, examples);
}

/// Spec: `"x"`, `"x"^^rdf:langString` and `"x"^^rdf:dirLangString` with one subject, predicate
/// and graph are three statements in the file and one in the store, two merged. The numbers add
/// up beside a line that can't be read: the file's lines are those quarantined and those parsed,
/// and the parsed ones those merged and those the store holds. Each example has its byte.
#[test]
fn the_reports_numbers_add_up_to_the_files_statements() {
    let quads = [
        quad("s", "p", Literal::new_simple_literal("x")),
        quad("s", "p", untagged("x", rdf::LANG_STRING)),
        quad("s", "p", untagged("x", rdf::DIR_LANG_STRING)),
        quad("t", "p", untagged("y", rdf::LANG_STRING)),
    ];
    let expected = [
        "s> <http://example.com/p> \"x\" .",
        "t> <http://example.com/p> \"y\" .",
    ]
    .map(|rest| format!("<http://example.com/{rest}"));
    let mut payload = exported(RdfFormat::NQuads, &quads);
    let examples = |file: &str| [2, 3, 4].map(|line| example(file, &payload, line));
    let restored_examples = examples("the backup");

    let restored = store();
    let report = restored
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: payload.clone(),
        })
        .expect("restored");
    assert_eq!(held(&restored), expected);
    assert_eq!((report.read, report.merged, report.quad_count), (4, 2, 2));
    assert_eq!(report.repaired.count, 3);
    assert_eq!(report.repaired.examples, restored_examples);

    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("old.nq");
    let named = examples(&file.display().to_string());
    payload.extend_from_slice(b"<urn:no object> .\n");
    std::fs::write(&file, payload).expect("a file");
    let loaded = store();
    let report = loaded
        .bulk_load(&request(&file, true, InvalidStatements::Quarantine))
        .expect("loaded");
    assert_eq!(held(&loaded), expected);
    assert_eq!((report.parsed, report.quarantined), (4, 1));
    assert_eq!((report.merged, report.quad_count), (2, 2));
    assert_eq!(report.repaired.examples, named);
}

/// Spec: of several files, the examples are the first in the files' order, each with its file;
/// the count is of them all.
#[test]
fn two_files_examples_come_in_the_files_order() {
    let dir = tempfile::tempdir().expect("dir");
    let quads = ["1", "2", "3"].map(|value| quad("s", "p", untagged(value, rdf::LANG_STRING)));
    let payload = exported(RdfFormat::NQuads, &quads);
    let files = ["later.nq", "earlier.nq"].map(|name| dir.path().join(name));
    for file in &files {
        std::fs::write(file, &payload).expect("a file");
    }
    let report = store()
        .bulk_load(&BulkLoadRequest {
            files: files.to_vec(),
            ..request(&files[0], true, InvalidStatements::Strict)
        })
        .expect("loaded");
    let [first, second] = files.map(|file| file.display().to_string());
    let expected = [
        (&first, 1),
        (&first, 2),
        (&first, 3),
        (&second, 1),
        (&second, 2),
    ]
    .map(|(file, line)| example(file, &payload, line));
    assert_eq!(report.repaired.examples, expected);
    assert_eq!((report.repaired.count, report.merged), (6, 3));
}

/// Spec ([`nrese_store::LoadProgress::repaired`]): the count is the latest load's, so a load that
/// is refused after another one tells nothing of the other's.
#[test]
fn a_refused_load_does_not_tell_the_one_before() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("old.nq");
    let quads = [quad("s", "p", untagged("x", rdf::LANG_STRING))];
    std::fs::write(&file, exported(RdfFormat::NQuads, &quads)).expect("a file");
    let (store, progress) = (store(), nrese_store::LoadProgress::default());
    let load = request(&file, true, InvalidStatements::Strict);
    store.bulk_load_with(&load, &progress).expect("loaded");
    assert_eq!(progress.repaired(), 1);
    std::fs::write(&file, "not a statement\n").expect("a file");
    assert!(store.bulk_load_with(&load, &progress).is_err());
    assert_eq!(progress.repaired(), 0);
    assert_eq!(progress.repaired_note(), "");
}

/// Spec: a load that adds to a store counts as merged what the store held already, and the
/// store's count has what was there before in it.
#[test]
fn an_adding_load_counts_what_the_store_held() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("old.rdf");
    std::fs::write(&file, exported(RdfFormat::RdfXml, &older())).expect("a file");
    let store = store();
    store
        .execute_update_str(
            "INSERT DATA { <http://example.com/a> <http://example.com/p2> \"two\" . \
             <http://example.com/other> <http://example.com/p> 1 }",
        )
        .expect("two statements");
    let report = store
        .bulk_load(&request(&file, false, InvalidStatements::Strict))
        .expect("loaded");
    assert_eq!((report.parsed, report.repaired.count), (6, 2));
    assert_eq!((report.merged, report.quad_count), (1, 2 + 6 - 1));
}

/// Spec: a configured ontology file that an earlier version started with is read repaired, at
/// every start alike.
#[test]
fn a_store_opens_with_the_ontology_file_an_earlier_version_took() {
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("ontology.rdf");
    std::fs::write(&file, exported(RdfFormat::RdfXml, &older())).expect("a file");
    let config = StoreConfig {
        ontology_path: Some(file),
        ..StoreConfig::on_disk(dir.path().join("store"))
    };
    for start in ["first", "second"] {
        let store = StoreService::new(config.clone()).expect(start);
        assert_eq!(held(&store), plain(&older()), "{start}");
    }
}

/// Spec ([`StoreService::settle_inferences`]): the inferences are in line before the first read,
/// so they are made of what the configured ontology file is read as, whoever opens the store.
/// Here the store held inferences that were in line, and an earlier version's file comes to it:
/// the first read has the value derived from the repaired statement, as the plain string, with
/// the completeness a file with the plain string gives. The next open finds nothing to do.
#[test]
fn the_first_read_has_the_inferences_of_a_repaired_ontology_file() {
    type Open = fn(StoreConfig) -> Arc<MutationPipeline>;
    fn reasoner() -> ReasonerService {
        ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Rl))
    }
    let embedded: Open = |config| {
        let store = Arc::new(StoreService::new(config).expect("store"));
        Arc::new(MutationPipeline::open(store, Arc::new(reasoner())).expect("in line"))
    };
    let catalogue: Open = |config| {
        let store = StoreService::new(config).expect("store");
        let catalog = Catalog::open(store, reasoner()).expect("catalogue");
        Arc::clone(&*catalog.default_repository().pipeline.read())
    };
    let sub_property = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
    let first_reads = |open: Open, value: Term| {
        let dir = tempfile::tempdir().expect("dir");
        let config = StoreConfig::on_disk(dir.path().join("store"));
        let settled = embedded(config.clone());
        let held = "INSERT DATA { <urn:z> a <urn:C> . \
             <urn:C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:D> }";
        settled.execute_update_str(held).expect("an update");
        drop(settled);
        let file = dir.path().join("ontology.rdf");
        let schema = NamedNode::new_unchecked(sub_property);
        let schema = Quad::new(iri("p"), schema, iri("q"), GraphName::DefaultGraph);
        let quads = [schema, quad("a", "p", value)];
        std::fs::write(&file, exported(RdfFormat::RdfXml, &quads)).expect("a file");
        let config = StoreConfig {
            ontology_path: Some(file),
            ..config
        };
        ["the first open", "the next"].map(|start| {
            let pipeline = open(config.clone());
            let store = pipeline.store();
            let text = format!("SELECT ?o {{ {} {} ?o }}", iri("a"), iri("q"));
            let mut request = SparqlQueryRequest::all(text);
            request.solutions_format = SolutionsResultFormat::Tsv;
            let answer = store.execute_query(&request).expect(start);
            let rows = String::from_utf8(answer.payload).expect("UTF-8");
            let status = answer.completeness.map(|claim| claim.header());
            (rows, status, store.last_materialisation().is_some())
        })
    };
    for (who, open) in [("a pipeline", embedded), ("the catalogue", catalogue)] {
        let plain = first_reads(open, Literal::new_simple_literal("x").into());
        let [(rows, _, rebuilt), (_, _, again)] = &plain;
        assert_eq!(rows.lines().collect::<Vec<_>>(), ["?o", "\"x\""], "{who}");
        assert_eq!((*rebuilt, *again), (true, false), "{who}");
        for datatype in [rdf::LANG_STRING, rdf::DIR_LANG_STRING] {
            let repaired = first_reads(open, untagged("x", datatype));
            assert_eq!(repaired, plain, "{who}, {datatype}");
        }
    }
}
