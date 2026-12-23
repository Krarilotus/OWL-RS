//! Files an earlier version exported may hold `"x"^^rdf:langString` or `"x"^^rdf:dirLangString`,
//! which RDF doesn't have: those datatypes need a language tag (RDF 1.2 Concepts §3.3). A
//! restore, a replacing load, and a load of the formats that version read them in read the plain
//! string `"x"` instead, count it, and lose nothing beside it. Any other load quarantines the
//! statement.

use std::path::Path;

use nrese_rdf::vocab::rdf;
use nrese_rdf::{
    Datatype, GraphName, Literal, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad, Term, Triple,
};
use nrese_rdf_io::{RdfFormat, RdfSerializer};
use nrese_store::{
    BulkLoadRequest, DatasetBackupFormat, DatasetRestoreRequest, GraphTarget, InvalidStatements,
    ReadScope, StoreConfig, StoreService,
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
/// quarantined, and strict refuses the file.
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
                        (*repaired, *quarantined) == (0, 2)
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
/// and its report gives them as the backup has them.
#[test]
fn an_older_backup_restores_whole() {
    let mut quads = older();
    let inner = Triple::new(iri("s"), iri("p"), untagged("deep", rdf::LANG_STRING));
    quads.push(quad("c", "p", Triple::new(iri("t"), iri("p"), inner)));
    quads[4].graph_name = iri("g").into();
    let store = store();
    let report = store
        .restore_dataset(&DatasetRestoreRequest {
            format: DatasetBackupFormat::NQuads,
            payload: exported(RdfFormat::NQuads, &quads),
        })
        .expect("restored");
    assert_eq!(held(&store), plain(&quads));
    assert_eq!((report.read, report.merged, report.quad_count), (7, 0, 7));
    assert_eq!(report.repaired.count, 3);
    let examples = [2, 5, 7].map(|line| format!("line {line}: {}", quads[line - 1]));
    assert_eq!(report.repaired.examples, examples);
}

/// Spec: `"x"`, `"x"^^rdf:langString` and `"x"^^rdf:dirLangString` with one subject, predicate
/// and graph are three statements in the file and one in the store, two merged. The numbers add
/// up beside a line that can't be read: the file's lines are those quarantined and those parsed,
/// and the parsed ones those merged and those the store holds. Each example has its line.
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
    let examples = [2, 3, 4].map(|line| format!("line {line}: {}", quads[line - 1]));
    let mut payload = exported(RdfFormat::NQuads, &quads);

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
    assert_eq!(report.repaired.examples, examples);

    payload.extend_from_slice(b"<urn:no object> .\n");
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("old.nq");
    std::fs::write(&file, payload).expect("a file");
    let loaded = store();
    let report = loaded
        .bulk_load(&request(&file, true, InvalidStatements::Quarantine))
        .expect("loaded");
    assert_eq!(held(&loaded), expected);
    assert_eq!((report.parsed, report.quarantined), (4, 1));
    assert_eq!((report.merged, report.quad_count), (2, 2));
    let named = examples.map(|example| format!("{}, {example}", file.display()));
    assert_eq!(report.repaired.examples, named);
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
