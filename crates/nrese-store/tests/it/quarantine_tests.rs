//! The quarantine (docs/design/quarantine.md): a bulk load loads every valid statement and
//! keeps each invalid one verbatim; quarantined statements reach no query, inference,
//! export or count; re-admitted ones, as kept, fixed or repaired, behave like loaded ones
//! and pass the commit gates like any write; `strict` stops the load; a load without
//! errors leaves nothing behind.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    BulkLoadReport, BulkLoadRequest, DatasetBackupFormat, EntryState, GraphTarget,
    InvalidStatements, MutationError, MutationPipeline, MutationTicket, Outcome, QuarantineFilter,
    Readmission, Repair, StoreConfig, StoreError, StoreMode, StoreService,
};
use tempfile::tempdir;

const EX: &str = "http://example.com/";
const PREFIXES: &str = "PREFIX ex: <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

/// The N-Triples lines: a domain axiom, then statements about `ex:obj{k}`, three of them
/// invalid as in the Claros case (a `%` that starts no escape, a space in an IRI, no
/// object). Enough lines that the file is parsed in several chunks.
fn lines() -> Vec<String> {
    (0..6000)
        .map(|k| match k {
            0 => format!("<{EX}p> <http://www.w3.org/2000/01/rdf-schema#domain> <{EX}C> ."),
            1000 => format!("<{EX}claros?genre=%&a=1> <{EX}p> \"bad\" ."),
            3000 => format!("<{EX}has space> <{EX}p> \"bad\" ."),
            5999 => format!("<{EX}obj5999> <{EX}p> ."),
            k => format!("<{EX}obj{k}> <{EX}p> \"value {k}\" ."),
        })
        .collect()
}

const TRIG: &str = "@prefix ex: <http://example.com/> .\n\
                    ex:g2 { ex:u1 ex:p 1 . ex:u2 ex:p <bad iri> . ex:u3 ex:p 3 . }\n";

const TURTLE: &str = "@prefix ex: <http://example.com/> .\n\
                      ex:t1 ex:p 1 .\n\
                      ex:t2 ex:p ex:q ex:r .\n\
                      ex:y a <http://www.w3.org/2002/07/owl#Nothing> ex:extra .\n\
                      ex:t3 ex:p 3 .\n\
                      _:b ex:p _:c ex:oops .\n";

struct Files {
    _dir: tempfile::TempDir,
    store: PathBuf,
    nt: PathBuf,
    trig: PathBuf,
    ttl: PathBuf,
}

fn files() -> Files {
    let dir = tempdir().unwrap();
    let nt = dir.path().join("claros.nt");
    fs::write(&nt, lines().join("\n") + "\n").unwrap();
    assert!(fs::metadata(&nt).unwrap().len() > 8 * 16 * 1024, "splits");
    let trig = dir.path().join("graphs.trig");
    fs::write(&trig, TRIG).unwrap();
    let ttl = dir.path().join("doc.ttl");
    fs::write(&ttl, TURTLE).unwrap();
    Files {
        store: dir.path().join("store"),
        _dir: dir,
        nt,
        trig,
        ttl,
    }
}

fn on_disk(dir: &Path) -> StoreConfig {
    StoreConfig {
        mode: StoreMode::OnDisk,
        data_dir: dir.to_path_buf(),
        ..StoreConfig::in_memory()
    }
}

fn pipeline(config: StoreConfig) -> MutationPipeline {
    MutationPipeline::new(
        Arc::new(StoreService::new(config).expect("store")),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Rl,
        ))),
    )
}

fn load(store: &StoreService, files: &[&Path], graph: GraphTarget) -> BulkLoadReport {
    store
        .bulk_load(&BulkLoadRequest {
            files: files.iter().map(|path| path.to_path_buf()).collect(),
            replace: false,
            graph,
            invalid: None,
        })
        .expect("load")
}

fn ask(store: &StoreService, query: &str) -> bool {
    let result = store
        .execute_query_str(&format!("{PREFIXES}ASK {{ {query} }}"))
        .expect("query");
    let json: serde_json::Value = serde_json::from_slice(&result.payload).unwrap();
    json["boolean"].as_bool().expect("a boolean")
}

/// Both loads of the files, the second into `ex:g`.
fn load_all(store: &StoreService, files: &Files) -> (BulkLoadReport, BulkLoadReport) {
    let first = load(store, &[&files.nt, &files.trig], GraphTarget::DefaultGraph);
    let second = load(
        store,
        &[&files.ttl],
        GraphTarget::NamedGraph(format!("{EX}g")),
    );
    (first, second)
}

#[test]
fn a_load_keeps_the_valid_part_and_quarantines_each_bad_statement_verbatim() {
    let files = files();
    let store = StoreService::new(on_disk(&files.store)).expect("store");
    let (first, second) = load_all(&store, &files);
    // Every valid statement, each invalid one quarantined.
    assert_eq!((first.inserted, first.quarantined), (5997 + 2, 4));
    assert_eq!((second.inserted, second.quarantined), (2, 3));
    assert_eq!(store.stats().unwrap().quad_count, 5997 + 2 + 2);
    assert_ne!(first.load, second.load);

    // The report's examples: the first in the files' order, verbatim, where and why.
    let lines = lines();
    let where_: Vec<_> = first
        .examples
        .iter()
        .map(|e| (Path::new(&e.file).file_name().unwrap().to_owned(), e.line))
        .collect();
    let named = |name: &str, line| (std::ffi::OsString::from(name), line);
    assert_eq!(
        where_,
        [
            named("claros.nt", 1001),
            named("claros.nt", 3001),
            named("claros.nt", 6000),
            named("graphs.trig", 2),
        ]
    );
    for (example, k) in first.examples.iter().zip([1000, 3000, 5999]) {
        assert_eq!(example.text.as_deref(), Some(lines[k].as_str()));
        assert!(!example.reason.is_empty() && example.column == 1);
        assert_eq!(example.load, *first.load.as_ref().unwrap());
    }
    let trig = &first.examples[3];
    assert_eq!(trig.text.as_deref(), Some("ex:u2 ex:p <bad iri> ."));
    assert_eq!(trig.graph.as_deref(), Some("<http://example.com/g2>"));
    assert!(trig.context.contains("@prefix ex: <http://example.com/> ."));
    let turtle: Vec<_> = second.examples.iter().map(|e| e.line).collect();
    assert_eq!(turtle, [3, 4, 6]);
    assert_eq!(
        second.examples[0].target.as_deref(),
        Some("<http://example.com/g>")
    );

    // Listed: all seven, open, with unique ids; the same after a restart.
    let quarantine = store.quarantine();
    let listed = quarantine.list(&QuarantineFilter::default()).unwrap();
    assert_eq!(listed.len(), 7);
    assert_eq!(quarantine.open_count(), 7);
    let mut ids: Vec<_> = listed.iter().map(|i| i.statement.id.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 7);
    let of_second = QuarantineFilter {
        load: second.load.clone(),
        ..QuarantineFilter::default()
    };
    assert_eq!(quarantine.list(&of_second).unwrap().len(), 3);
    let mut exported = Vec::new();
    assert_eq!(
        quarantine
            .export(&QuarantineFilter::default(), &mut exported)
            .unwrap(),
        7
    );
    assert_eq!(String::from_utf8(exported).unwrap().lines().count(), 7);
    drop(store);
    let store = StoreService::new(on_disk(&files.store)).expect("reopen");
    assert_eq!(store.quarantine().open_count(), 7);
    assert_eq!(
        store
            .quarantine()
            .list(&QuarantineFilter::default())
            .unwrap(),
        listed
    );
}

#[test]
fn quarantined_statements_reach_no_query_inference_export_or_count() {
    let files = files();
    let pipeline = pipeline(on_disk(&files.store));
    let store = pipeline.store();
    load_all(store, &files);
    let rules = pipeline.reasoner().config().materialised_program().unwrap();
    store.rematerialise(rules).expect("materialise");

    // The domain axiom types the loaded subjects, and nothing of the quarantined ones.
    assert!(ask(store, "ex:obj1 a ex:C"));
    for bad in ["claros", "has space", "obj5999", "u2", "t2", "ex:y"] {
        let query = format!("?s ?p ?o FILTER(CONTAINS(STR(?s), \"{bad}\"))");
        assert!(!ask(store, &query), "{bad}");
        let query = format!("GRAPH ?g {{ ?s ?p ?o }} FILTER(CONTAINS(STR(?s), \"{bad}\"))");
        assert!(!ask(store, &query), "{bad}");
    }
    assert!(!ask(store, "?s a owl:Nothing"));
    let stats = store.stats().unwrap();
    assert_eq!(stats.quad_count, 5997 + 2 + 2);
    let export = store
        .export_dataset(&nrese_store::ReadScope::All, DatasetBackupFormat::NQuads)
        .unwrap();
    assert_eq!(export.quad_count, 5997 + 2 + 2);
    let text = String::from_utf8(export.payload).unwrap();
    for bad in [
        "claros",
        "has space",
        "obj5999",
        "u2",
        "t2",
        "example.com/y>",
    ] {
        assert!(!text.contains(bad), "{bad}");
    }
}

#[test]
fn readmitted_statements_behave_like_loaded_ones() {
    let files = files();
    let pipeline = pipeline(on_disk(&files.store));
    let store = pipeline.store().clone();
    let (first, second) = load_all(&store, &files);
    let id = |report: &BulkLoadReport, line: u64| {
        report
            .examples
            .iter()
            .find(|e| e.line == line)
            .unwrap()
            .id
            .clone()
    };
    let readmit = |id: &str, request: Readmission| {
        nrese_store::readmit(
            &pipeline,
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
            id,
            &request,
        )
    };
    let repaired = Readmission {
        repairs: vec![Repair::PercentEncodeIris],
        ..Readmission::default()
    };
    let fixed = |text: &str| Readmission {
        text: Some(text.to_owned()),
        ..Readmission::default()
    };

    // Repaired on request: the repair and what was admitted are recorded, and the rules
    // apply to it as to a loaded statement.
    let claros = readmit(&id(&first, 1001), repaired.clone()).expect("readmitted");
    assert!(matches!(claros.outcome, Outcome::Readmitted { .. }));
    assert_eq!(claros.repairs, [Repair::PercentEncodeIris]);
    assert_eq!(
        claros.text.as_deref(),
        Some("<http://example.com/claros?genre=%25&a=1> <http://example.com/p> \"bad\" .")
    );
    assert!(ask(
        &store,
        "<http://example.com/claros?genre=%25&a=1> ex:p \"bad\""
    ));
    assert!(ask(
        &store,
        "<http://example.com/claros?genre=%25&a=1> a ex:C"
    ));
    readmit(&id(&first, 3001), repaired).expect("readmitted");
    assert!(ask(&store, "<http://example.com/has%20space> a ex:C"));

    // Still invalid as kept: refused, and still open; fixed, admitted.
    let no_object = id(&first, 6000);
    assert!(matches!(
        readmit(&no_object, Readmission::default()),
        Err(MutationError::Store {
            source: StoreError::RdfParse(_),
            ..
        })
    ));
    let fix = "<http://example.com/obj5999> <http://example.com/p> \"fixed\" .";
    let resolution = readmit(&no_object, fixed(fix)).expect("readmitted");
    assert_eq!(resolution.text.as_deref(), Some(fix));
    assert!(ask(&store, "ex:obj5999 ex:p \"fixed\" . ex:obj5999 a ex:C"));
    // Resolved once only.
    assert!(readmit(&no_object, fixed(fix)).is_err());

    // A TriG statement goes back into its block's graph, a Turtle one into the load's
    // graph, with the directives they were read with.
    readmit(&id(&first, 2), fixed("ex:u2 ex:p ex:fixed .")).expect("readmitted");
    assert!(ask(&store, "GRAPH ex:g2 { ex:u2 ex:p ex:fixed }"));
    readmit(&id(&second, 3), fixed("ex:t2 ex:p ex:q .")).expect("readmitted");
    assert!(ask(&store, "GRAPH ex:g { ex:t2 ex:p ex:q }"));

    // The commit gates decide as for any write: an inconsistency is rejected, and the
    // statement stays open.
    let nothing = id(&second, 4);
    let rejected = readmit(
        &nothing,
        fixed("ex:y a <http://www.w3.org/2002/07/owl#Nothing> ."),
    );
    assert!(
        matches!(rejected, Err(MutationError::Rejected(_))),
        "{rejected:?}"
    );
    assert!(!ask(&store, "GRAPH ex:g { ex:y ?p ?o }"));

    // Blank nodes: refused unless fresh ones will do.
    let blank = id(&second, 6);
    let refused = readmit(&blank, fixed("_:b ex:p _:c ."));
    assert!(
        matches!(
            refused,
            Err(MutationError::Store {
                source: StoreError::Quarantine(_),
                ..
            })
        ),
        "{refused:?}"
    );
    readmit(
        &blank,
        Readmission {
            fresh_blank_nodes: true,
            ..fixed("_:b ex:p _:c .")
        },
    )
    .expect("readmitted");

    // What is left: the rejected one; discarded, nothing.
    let quarantine = store.quarantine();
    let open: Vec<_> = quarantine
        .list(&QuarantineFilter::default())
        .unwrap()
        .into_iter()
        .map(|item| item.statement.id)
        .collect();
    assert_eq!(open, std::slice::from_ref(&nothing));
    assert_eq!(
        quarantine
            .discard(
                &[nothing.clone(), nothing.clone()],
                Some("not ours".to_owned()),
            )
            .unwrap(),
        1
    );
    assert!(
        quarantine
            .discard(std::slice::from_ref(&nothing), None)
            .is_err()
    );
    assert_eq!(quarantine.open_count(), 0);

    // The resolutions survive a restart; so does what was admitted.
    let revision = store.current_revision();
    drop((pipeline, store));
    let store = StoreService::new(on_disk(&files.store)).expect("reopen");
    assert_eq!(store.current_revision(), revision);
    let quarantine = store.quarantine();
    assert_eq!(quarantine.open_count(), 0);
    let resolved = quarantine
        .list(&QuarantineFilter {
            state: EntryState::Resolved,
            ..QuarantineFilter::default()
        })
        .unwrap();
    assert_eq!(resolved.len(), 7);
    let discarded = resolved
        .iter()
        .find(|item| item.statement.id == nothing)
        .and_then(|item| item.resolution.as_ref())
        .unwrap();
    assert_eq!(discarded.outcome, Outcome::Discarded);
    assert_eq!(discarded.note.as_deref(), Some("not ours"));
    assert!(ask(
        &store,
        "<http://example.com/claros?genre=%25&a=1> ex:p \"bad\""
    ));
}

#[test]
fn strict_stops_at_the_first_bad_statement_and_keeps_nothing() {
    let files = files();
    let request = |invalid| BulkLoadRequest {
        files: vec![files.nt.clone()],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid,
    };
    // Asked for by the load, or the store's setting.
    let store = StoreService::new(on_disk(&files.store)).expect("store");
    let error = store
        .bulk_load(&request(Some(InvalidStatements::Strict)))
        .unwrap_err();
    assert!(matches!(error, StoreError::FileParse { .. }), "{error}");
    drop(store);
    let config = StoreConfig {
        invalid_statements: InvalidStatements::Strict,
        ..on_disk(&files.store)
    };
    let store = StoreService::new(config).expect("store");
    assert!(store.bulk_load(&request(None)).is_err());
    assert_eq!(store.current_revision(), 0);
    assert_eq!(store.stats().unwrap().quad_count, 0);
    assert_eq!(store.quarantine().open_count(), 0);
    assert!(!files.store.join("quarantine").exists());
    // A load may still ask for the quarantine.
    let report = store
        .bulk_load(&request(Some(InvalidStatements::Quarantine)))
        .unwrap();
    assert_eq!(report.quarantined, 3);
}

/// Without errors, a load leaves no trace of the quarantine; a load that fails leaves
/// none of what it had quarantined.
#[test]
fn a_load_without_errors_or_that_fails_leaves_no_quarantine() {
    let files = files();
    let good = files._dir.path().join("good.nt");
    let text: String = lines()
        .into_iter()
        .enumerate()
        .filter(|(k, _)| ![1000, 3000, 5999].contains(k))
        .map(|(_, line)| line + "\n")
        .collect();
    fs::write(&good, text).unwrap();
    let store = StoreService::new(on_disk(&files.store)).expect("store");
    let report = load(&store, &[&good], GraphTarget::DefaultGraph);
    assert_eq!((report.inserted, report.quarantined), (5997, 0));
    assert_eq!((report.load, report.examples.len()), (None, 0));
    assert!(!files.store.join("quarantine").exists());

    // The bad lines are quarantined as it goes; then a file can't be read.
    let unreadable = files._dir.path().join("directory.nt");
    fs::create_dir(&unreadable).unwrap();
    let failed = store.bulk_load(&BulkLoadRequest {
        files: vec![files.nt.clone(), unreadable],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: None,
    });
    assert!(failed.is_err());
    assert_eq!(store.quarantine().open_count(), 0);
    let left: Vec<_> = fs::read_dir(files.store.join("quarantine"))
        .map(|dir| dir.map(|entry| entry.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
    drop(store);
    let store = StoreService::new(on_disk(&files.store)).expect("reopen");
    assert_eq!(store.quarantine().open_count(), 0);
    assert_eq!(store.stats().unwrap().quad_count, 5997);
}

/// A load of only invalid statements, into a new store, keeps them after a reopen:
/// the engine publishes nothing for it, so the quarantine's own
/// directory and file are all that hold them. A guard: without a power cut it passes before the
/// fix too; the fix makes their names durable (`nrese_engine::place`), which the source scan of
/// the placement owner's callers checks.
#[test]
fn a_load_of_only_invalid_statements_keeps_them_across_a_reopen() {
    let dir = tempdir().unwrap();
    let store_dir = dir.path().join("store");
    let file = dir.path().join("bad.nt");
    fs::write(
        &file,
        "<http://example.com/a> <http://example.com/p> .\n<http://example.com/b> \"no predicate\" .\n",
    )
    .unwrap();
    let store = StoreService::new(on_disk(&store_dir)).expect("store");
    let report = load(&store, &[&file], GraphTarget::DefaultGraph);
    assert_eq!(store.quarantine().open_count(), 2, "{report:?}");
    assert_eq!(store.stats().unwrap().quad_count, 0);
    drop(store);
    let store = StoreService::new(on_disk(&store_dir)).expect("reopen");
    assert_eq!(store.quarantine().open_count(), 2);
}

/// Re-admits the statement `id` as kept, or with `text` in its place.
fn readmit(
    pipeline: &MutationPipeline,
    id: &str,
    text: Option<String>,
) -> Result<nrese_store::Resolution, MutationError> {
    let request = Readmission {
        text,
        ..Readmission::default()
    };
    readmit_as(pipeline, id, &request)
}

fn readmit_as(
    pipeline: &MutationPipeline,
    id: &str,
    request: &Readmission,
) -> Result<nrese_store::Resolution, MutationError> {
    nrese_store::readmit(
        pipeline,
        &nrese_store::Requester::all(),
        &MutationTicket::new(),
        id,
        request,
    )
}

/// The records of the load of `document`, written to a file named `name`, into `graph`, which
/// loads `inserted` statements.
fn quarantined(
    pipeline: &MutationPipeline,
    dir: &Path,
    name: &str,
    document: &str,
    graph: GraphTarget,
    inserted: u64,
) -> Vec<nrese_store::QuarantinedStatement> {
    let file = dir.join(name);
    fs::write(&file, document).unwrap();
    let report = load(pipeline.store(), &[&file], graph);
    let listed = pipeline
        .store()
        .quarantine()
        .list(&QuarantineFilter::default())
        .unwrap();
    assert_eq!(
        (report.inserted, report.quarantined_records),
        (inserted, listed.len() as u64)
    );
    listed.into_iter().map(|item| item.statement).collect()
}

/// An RDF/XML record is its node element verbatim, where it starts, with what it needs from
/// the document around it (its entities, `xml:base` and namespaces): the element, as kept or
/// fixed, is admitted as the load would have read it.
#[test]
fn rdf_xml_quarantine_keeps_text_line_and_context_and_readmits() {
    let dir = tempdir().unwrap();
    let pipeline = pipeline(on_disk(&dir.path().join("store")));
    let bad = r#"<r:Description r:about="bad iri"><ex:p r:resource="&v;two"/></r:Description>"#;
    // Its `rdf:ID` is taken in the document, and free on its own.
    let taken = "<r:Description r:ID=\"id\">\n    <ex:p>é</ex:p>\n  </r:Description>";
    let document = format!(
        r##"<?xml version="1.0"?>
<!DOCTYPE r:RDF [<!ENTITY v "http://example.org/v#">]>
<r:RDF xml:base="http://example.org/base/"
  xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
  xmlns:ex="http://example.org/ns#">
  <r:Description r:ID="id"><ex:p>one</ex:p></r:Description>
  {bad}
  <ex:é r:about="s"/> {taken}
</r:RDF>
"##
    );
    let graph = GraphTarget::NamedGraph("http://example.org/g".to_owned());
    let records = quarantined(&pipeline, dir.path(), "doc.rdf", &document, graph, 2);
    let kept: Vec<_> = records
        .iter()
        .map(|s| (s.text.as_deref(), s.line, s.column, s.truncated))
        .collect();
    assert_eq!(
        kept,
        [(Some(bad), 7, 3, false), (Some(taken), 8, 23, false)]
    );
    for declared in [
        r#"xml:base="http://example.org/base/""#,
        r#"xmlns:ex="http://example.org/ns#""#,
        r#"<!ENTITY v "http://example.org/v#">"#,
    ] {
        assert!(records[0].context.contains(declared), "{declared}");
    }

    // As kept, still invalid: the parser refuses it, and it stays open.
    let refused = readmit(&pipeline, &records[0].id, None);
    assert!(
        matches!(
            refused,
            Err(MutationError::Store {
                source: StoreError::RdfParse(_),
                ..
            })
        ),
        "{refused:?}"
    );
    readmit(
        &pipeline,
        &records[0].id,
        Some(bad.replace("bad iri", "s2")),
    )
    .expect("fixed");
    readmit(&pipeline, &records[1].id, None).expect("as kept");
    let store = pipeline.store();
    assert!(ask(
        store,
        "GRAPH <http://example.org/g> {
           <http://example.org/base/s2> <http://example.org/ns#p> <http://example.org/v#two> .
           <http://example.org/base/#id> <http://example.org/ns#p> \"é\" }"
    ));
    assert_eq!(store.quarantine().open_count(), 0);
}

/// A JSON-LD record is its node object verbatim, where it starts, with the document's
/// `@context`: fixed, it is admitted as the load would have read it.
#[test]
fn json_ld_quarantine_keeps_text_line_and_context_and_readmits() {
    let dir = tempdir().unwrap();
    let pipeline = pipeline(on_disk(&dir.path().join("store")));
    let bad = r#"{"@id": 42, "p": "two"}"#;
    let context = r#"{"p": "http://example.org/ns#p", "@base": "http://example.org/base/"}"#;
    let document = format!(
        r#"{{
  "@context": {context},
  "@graph": [
    {{"@id": "s1", "p": "one"}},
    {bad}, {bad}
  ]
}}
"#
    );
    let graph = GraphTarget::DefaultGraph;
    let records = quarantined(&pipeline, dir.path(), "doc.jsonld", &document, graph, 1);
    let kept: Vec<_> = records
        .iter()
        .map(|s| (s.text.as_deref(), s.line, s.column, &*s.context))
        .collect();
    assert_eq!(
        kept,
        [(Some(bad), 5, 5, context), (Some(bad), 5, 30, context)]
    );

    let refused = readmit(&pipeline, &records[0].id, None);
    assert!(
        matches!(
            refused,
            Err(MutationError::Store {
                source: StoreError::RdfParse(_),
                ..
            })
        ),
        "{refused:?}"
    );
    readmit(&pipeline, &records[0].id, Some(bad.replace("42", "\"s2\""))).expect("fixed");
    assert!(ask(
        pipeline.store(),
        "<http://example.org/base/s2> <http://example.org/ns#p> \"two\""
    ));
}

/// A `@context` past the longest text a record keeps is left out, and the record says it
/// isn't whole: it isn't admitted as kept, and a fix brings the context it needs.
#[test]
fn a_json_ld_context_past_the_limit_is_left_out() {
    let dir = tempdir().unwrap();
    let pipeline = pipeline(on_disk(&dir.path().join("store")));
    let bad = r#"{"@id": 42, "p": "two"}"#;
    let long = "x".repeat(nrese_rdf_io::MAX_STATEMENT_TEXT);
    let document = format!(
        r#"{{"@context": {{"p": "http://example.org/p", "q": "http://example.org/{long}"}}, "@graph": [{bad}]}}"#
    );
    let graph = GraphTarget::DefaultGraph;
    let records = quarantined(&pipeline, dir.path(), "doc.jsonld", &document, graph, 0);
    let record = &records[0];
    assert_eq!(record.text.as_deref(), Some(bad));
    assert_eq!((&*record.context, record.truncated), ("", true));

    let refused = readmit(&pipeline, &record.id, None);
    assert!(
        matches!(
            refused,
            Err(MutationError::Store {
                source: StoreError::Quarantine(_),
                ..
            })
        ),
        "{refused:?}"
    );
    let fixed =
        r#"{"@context": {"p": "http://example.org/p"}, "@id": "http://example.org/s", "p": "two"}"#;
    readmit(&pipeline, &record.id, Some(fixed.to_owned())).expect("fixed");
    assert!(ask(
        pipeline.store(),
        "<http://example.org/s> <http://example.org/p> \"two\""
    ));
}

/// A record of an array's element is read as one again: a graph object without an `@id` names
/// its graph with a blank node there, as in a load of the corrected file, where alone it would
/// be the document's default graph.
#[test]
fn a_json_ld_array_element_is_readmitted_as_one() {
    let element = r#"{"@graph":[{"@id":42,"urn:p":"v"}]}"#;
    let fixed = element.replace("42", "\"urn:s\"");
    let exported = |pipeline: &MutationPipeline| {
        let export = pipeline
            .store()
            .export_dataset(&nrese_store::ReadScope::All, DatasetBackupFormat::NQuads)
            .unwrap();
        let text = String::from_utf8(export.payload).unwrap();
        let quads = text.lines().filter(|line| !line.starts_with('#'));
        quads.map(str::to_owned).collect::<Vec<_>>()
    };
    let one_quad_in_a_blank_graph =
        |quads: &[String]| matches!(quads, [quad] if quad.starts_with("<urn:s> <urn:p> \"v\" _:"));
    for document in [
        format!("[{element}]"),
        format!(r#"{{"@graph":[{element}]}}"#),
    ] {
        let dir = tempdir().unwrap();
        let corrected = pipeline(StoreConfig::in_memory());
        let file = dir.path().join("corrected.jsonld");
        fs::write(&file, document.replace(element, &fixed)).unwrap();
        load(corrected.store(), &[&file], GraphTarget::DefaultGraph);
        let loaded = exported(&corrected);
        assert!(one_quad_in_a_blank_graph(&loaded), "{loaded:?}");

        let pipeline = pipeline(StoreConfig::in_memory());
        let graph = GraphTarget::DefaultGraph;
        let records = quarantined(&pipeline, dir.path(), "doc.jsonld", &document, graph, 0);
        assert_eq!(records[0].text.as_deref(), Some(element));
        let refused = readmit(&pipeline, &records[0].id, Some(fixed.clone()));
        assert!(
            matches!(
                refused,
                Err(MutationError::Store {
                    source: StoreError::Quarantine(_),
                    ..
                })
            ),
            "{document}: {refused:?}"
        );
        let request = Readmission {
            text: Some(fixed.clone()),
            fresh_blank_nodes: true,
            ..Readmission::default()
        };
        readmit_as(&pipeline, &records[0].id, &request).expect("with fresh blank nodes");
        let admitted = exported(&pipeline);
        assert!(one_quad_in_a_blank_graph(&admitted), "{admitted:?}");
    }
}

/// The repair of IRIs in `<…>` is for the formats that write them so: asked of an RDF/XML or
/// JSON-LD record it is refused, naming the format, and the record stays open.
#[test]
fn an_iri_repair_is_refused_where_iris_are_not_in_angle_brackets() {
    let xml = r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://example.org/ns#"><e:C about="bad iri"/></r:RDF>"#;
    for (name, document, format) in [
        ("doc.rdf", xml, "RDF/XML"),
        (
            "doc.jsonld",
            r#"[{"@id": 42, "urn:p": "<a b>"}]"#,
            "JSON-LD",
        ),
    ] {
        let dir = tempdir().unwrap();
        let pipeline = pipeline(StoreConfig::in_memory());
        let graph = GraphTarget::DefaultGraph;
        let records = quarantined(&pipeline, dir.path(), name, document, graph, 0);
        let request = Readmission {
            repairs: vec![Repair::PercentEncodeIris],
            fresh_blank_nodes: true,
            ..Readmission::default()
        };
        match readmit_as(&pipeline, &records[0].id, &request) {
            Err(MutationError::Store {
                source: StoreError::Quarantine(message),
                ..
            }) => assert!(message.contains(format), "{message}"),
            other => panic!("{format}: {other:?}"),
        }
        assert_eq!(pipeline.store().stats().unwrap().quad_count, 0);
        assert_eq!(pipeline.store().quarantine().open_count(), 1);
    }
}

/// The document's start is closed as it was opened: with an attribute that holds what ends a
/// document type, with and without one, and where the element is the document's root.
#[test]
fn an_rdf_xml_record_is_readmitted_whatever_its_documents_start_holds() {
    let doctype = "<!DOCTYPE r:RDF [<!ENTITY v \"http://example.org/v#\">]>\n";
    let names =
        r#"xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://example.org/ns#""#;
    let wrapper = format!("<r:RDF {names} e:note=\"]>\nx\">");
    let element = format!(
        r#"<r:Description {names} r:about="http://example.org/s"><e:p r:resource="bad iri"/></r:Description>"#
    );
    for document in [
        format!("{wrapper}{element}</r:RDF>"),
        format!("{doctype}{wrapper}{element}</r:RDF>"),
        format!("{doctype}{element}"),
    ] {
        let dir = tempdir().unwrap();
        let pipeline = pipeline(StoreConfig::in_memory());
        let graph = GraphTarget::DefaultGraph;
        let records = quarantined(&pipeline, dir.path(), "doc.rdf", &document, graph, 0);
        let fixed = element.replace("bad iri", "http://example.org/o");
        let admitted = readmit(&pipeline, &records[0].id, Some(fixed));
        assert!(admitted.is_ok(), "{document}: {admitted:?}");
        assert!(ask(
            pipeline.store(),
            "<http://example.org/s> <http://example.org/ns#p> <http://example.org/o>"
        ));
    }
}

/// XML that stops being well-formed inside an element already found bad stops the load: the
/// valid element before it isn't loaded, and nothing is quarantined.
#[test]
fn rdf_xml_broken_inside_a_bad_element_stops_the_load() {
    let dir = tempdir().unwrap();
    let store = StoreService::new(StoreConfig::in_memory()).expect("store");
    let file = dir.path().join("doc.rdf");
    fs::write(
        &file,
        r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://example.org/ns#"><r:Description r:about="http://example.org/s" e:p="1"/><r:Description r:about="bad iri"><e:p>x</e:q></r:Description></r:RDF>"#,
    )
    .unwrap();
    let stopped = store.bulk_load(&BulkLoadRequest {
        files: vec![file],
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: None,
    });
    assert!(
        matches!(stopped, Err(StoreError::FileParse { .. })),
        "{stopped:?}"
    );
    assert_eq!(store.stats().unwrap().quad_count, 0);
    assert_eq!(store.quarantine().open_count(), 0);
}

/// The count a load reports is the count it lost: what the corrected file gives more, duplicates
/// included. An element or statement skipped for one bad term takes its other statements with it.
/// Where that isn't certain the report says that there may be more, and it is never too high. A
/// table, a case a line: the file's name, the document around a statement, the statement with `@@`
/// for what is wrong, the wrong text, the right one, and the count where it isn't certain. Each is
/// loaded beside a file with one bad statement, since a load's report never says that none was lost.
#[rustfmt::skip]
#[test]
fn a_load_reports_as_many_statements_as_it_lost() {
    let alone = |s: &str| s.to_owned();
    let xml = |s: &str| format!(r#"<r:RDF xml:base="urn:x:" xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="urn:e:"><r:Description r:about="urn:a" e:p="1"/>{s}<e:C r:about="urn:z"/></r:RDF>"#);
    let turtle = |s: &str| format!("@prefix e: <urn:e:> .\ne:a e:p 1 .\n{s}\ne:z a e:C .\n");
    let trig = |s: &str| format!("@prefix e: <urn:e:> .\ne:g {{ e:a e:p 1 .\n{s}\ne:z a e:C . }}\n");
    let json = |s: &str| format!(r#"[{{"@id": "urn:a", "urn:p": 1}}, {s}, {{"@id": "urn:z", "@type": "urn:C"}}]"#);
    let lines = |s: &str| format!("<urn:a> <urn:p> \"1\" .\n{s}\n<urn:z> <urn:p> \"1\" .\n");
    let element = |text: &str| format!(r#"<r:Description r:about="urn:s"><e:p r:resource="@@"/><e:q>{text}</e:q><e:r>3</e:r></r:Description>"#);
    let (whole, long) = (element(&"long ".repeat(12_000)), element(&"long ".repeat(14_000)));
    // Longer than a reader's window.
    let cut = format!("<urn:s> <urn:p> {}1.5 ; <urn:q> <@@> .", " ".repeat((64 << 10) - 18));
    let mut wrong = Vec::new();
    for (name, document, statement, bad, good, at_least) in [
        ("a.rdf", &xml as &dyn Fn(&str) -> String, r#"<r:Description r:about="urn:s"><e:p>1</e:p><e:q r:resource="@@"/><e:r>3</e:r><e:t>4</e:t></r:Description>"#, "bad iri", "urn:o", None),
        ("a.rdf", &xml, r#"<e:C r:about="@@"><e:p>1</e:p><e:q>2</e:q><e:r><e:D r:about="urn:d"/></e:r></e:C>"#, "bad iri", "urn:s", None),
        ("a.rdf", &xml, r#"<r:Description r:about="@@"/>"#, "bad iri", "urn:s", None),
        ("a.rdf", &xml, &whole, "bad iri", "urn:o", None),
        ("a.rdf", &xml, &long, "bad iri", "urn:o", None),
        // Refused in the name of the element's class, and once more behind it.
        ("a.rdf", &xml, r#"<C xmlns="@@" r:about="urn:s"><e:p>1</e:p></C>"#, "bad iri", "urn:e:", None),
        ("a.rdf", &xml, r#"<e:C r:about="@@"><e:p r:resource="@@"/><e:q>2</e:q></e:C>"#, "bad iri", "urn:o", None),
        // What can't be read behind a refused term: at least what was read until there.
        ("a.rdf", &xml, r#"<e:C r:about="urn:@@"><e:p>1</e:p><e:q r:nodeID="n@@"/></e:C>"#, " ", "x", Some(2)),
        // Its base is relative to the file's.
        ("a.rdf", &alone, r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="urn:e:" xml:base="sub/"><e:C r:about="@@" e:p="1"/></r:RDF>"#, "bad iri", "s", None),
        ("a.rdf", &xml, r#"<r:Description r:about="urn:s"><@@:p>1</@@:p><e:q>2</e:q></r:Description>"#, "x", "e", Some(1)),
        ("a.ttl", &turtle, "e:s e:p 1, 1 ; e:q ( <@@> 3 ) ; e:r [ e:p 3 ] .", "a%&b", "urn:o", None),
        ("a.ttl", &turtle, r#"e:s e:p 1 ; e:q "x"@@ ."#, "@abcdefghijk", "@en", None),
        ("a.ttl", &turtle, "e:s e:p 1, 1 ; e:q 2 ; e:r <@@> .", "bad iri", "urn:o", Some(4)),
        ("a.ttl", &turtle, "e:s e:p 1 ; e:q 2 @@ 3 .", "", ",", Some(2)),
        ("a.ttl", &turtle, "<urn:s> <urn:p> <urn:a@@ , <urn:b> .", "", ">", Some(1)),
        ("a.ttl", &turtle, "<urn:s> <urn:p> <urn:a@@ , 2 . # > .", "", ">", Some(1)),
        ("a.ttl", &turtle, &cut, "bad iri", "urn:o", Some(2)),
        // What ends the count: a prefix that isn't declared, and a real fault behind a refused term.
        ("a.ttl", &turtle, "e:s e:p 1, 2 ; @@:q 3 ; e:r 4 .", "f", "e", Some(2)),
        // A `>` or a quote is missing, and what is refused stands in the comment it should be in.
        ("a.ttl", &turtle, r"<urn:s> <urn:p> <urn:x@@.#\q>, 1, 2 .", "", ">", Some(1)),
        ("a.ttl", &turtle, r#"<urn:s> <urn:p> "x@@ . # "^^u:t, 1, 2 ."#, "", "\"", Some(1)),
        ("a.ttl", &turtle, "e:s e:p <a%@@b> ; e:q 2 ; e:r @@ .", "&", "20", Some(2)),
        // A directive holds nothing; without its dot it may have taken a statement with it.
        ("a.ttl", &turtle, "@prefix f@@ <urn:f:> .", "", ":", Some(0)),
        ("a.ttl", &alone, "@prefix e: <urn:e:>@@\ne:s e:p 1, 2 .\n", "", " .", Some(0)),
        ("a.trig", &alone, "@prefix e: <urn:e:>@@\ne:s e:p 1, 2 .\n", "", " .", Some(0)),
        ("a.ttl", &turtle, "@p@@ix f: <urn:f:> .", "rf", "ref", Some(0)),
        ("a.trig", &trig, "e:s e:p 1 ; e:r <@@> .", "a%&b", "urn:o", None),
        // A refused graph name takes its block with it.
        ("a.trig", &alone, "<urn:@@> { <urn:s> <urn:p> 1, 2 . <urn:t> <urn:p> 3 }\n", "a%zz", "g", None),
        ("a.trig", &alone, "GRAPH <urn:@@> { <urn:s> <urn:p> 1, 2 . <urn:t> <urn:p> 3 . }\n", "a b", "g", Some(3)),
        ("a.trig", &alone, "<urn:@@g> { <urn:s> <urn:p> 1 . <urn:t> <urn:p> 2@@ 3 . }\n<urn:h> { <urn:s> <urn:p> 4 }\n", "%", ",", Some(2)),
        ("a.trig", &alone, "<urn:@@g> { <urn:s> <urn:p> 1 . @@<urn:t> <urn:p> 2 . }\n", "%", "", Some(1)),
        ("a.trig", &trig, "<urn:s> <urn:p> <urn:a@@ , <urn:b> .", "", ">", Some(1)),
        ("a.trig", &trig, "<urn:s> <urn:p> <urn:a@@ , 2 . # > .", "", ">", Some(1)),
        ("a.trig", &trig, &cut, "bad iri", "urn:o", Some(2)),
        ("a.trig", &alone, "<urn:g> { <urn:s> <urn:p> 1 ; <urn:q> <@@> }", "bad iri", "urn:o", Some(2)),
        ("a.jsonld", &json, r#"{"@id": @@, "urn:p": [1, 1], "urn:q": 2}"#, "42", r#""urn:s""#, Some(1)),
        ("a.jsonld", &json, r#"{"@id": "urn:s", "urn:p": {"@value": "2", "@language": @@}, "urn:q": 1}"#, "42", r#""en""#, Some(1)),
        ("a.jsonld", &alone, r#"{"@context": {"id": "@id"}, "@graph": [{"@context": {"id": "urn:id"}, "id": null, "@type": @@}]}"#, "42", r#""urn:C""#, Some(1)),
        ("a.nt", &lines, "<urn:s> <urn:p> <@@> .", "bad iri", "urn:o", None),
        ("a.nt", &lines, r#"VERSION "1.2"@@"#, " .", "", Some(0)),
        ("a.nq", &lines, r#"VERSION@@ "1.2""#, ":", "", Some(0)),
        // Two on one line, as when files are joined without the first one's last line end.
        ("a.nt", &lines, "<urn:s> <urn:p> <urn:a> .@@<urn:s> <urn:p> <urn:b> .", " ", "\n", Some(1)),
        ("a.nq", &lines, "<urn:s> <urn:p> <urn:a> .@@<urn:s> <urn:p> <urn:b> .", "", "\n", Some(1)),
        ("a.nt", &lines, "<urn:s> <urn:p> <urn:a> .@@<urn:s> <urn:p> <urn:b> .", "\u{FEFF}", "\n", Some(1)),
        ("a.nq", &lines, "<urn:s> <urn:p> <urn:a> .@@<urn:s> <urn:p> <urn:b> .", "\u{A0}", "\n", Some(1)),
        ("a.nt", &lines, "<urn:s> <urn:p> <@@<urn:s> <urn:p> <urn:b> .", "a b> . ", "urn:a> .\n", Some(1)),
        // And as when the first one was cut off: in a string, in an IRI, between two terms.
        ("a.nt", &lines, r#"<urn:s> <urn:p> "ab@@<urn:s> <urn:p> "x" ."#, "", "\" .\n", Some(1)),
        ("a.nq", &lines, r#"<urn:s> <urn:p> "ab@@<urn:s> <urn:p> "x" ."#, "", "\" .\n", Some(1)),
        ("a.nt", &lines, "<urn:s> <urn:p> <urn:a@@<urn:s> <urn:p> <urn:b> .", "", "> .\n", Some(1)),
        ("a.nq", &lines, "<urn:s> <urn:p> <urn:a@@<urn:s> <urn:p> <urn:b> .", "", "> .\n", Some(1)),
        ("a.nt", &lines, "<urn:s@@<urn:s> <urn:p> <urn:b> .", "", "> <urn:p> <urn:a> .\n", Some(1)),
        ("a.nt", &lines, "<urn:s> <urn:p> @@<urn:s> <urn:p> <urn:b> .", "", "<urn:a> .\n", Some(1)),
        ("a.nq", &lines, "<urn:s> <urn:p> @@<urn:s> <urn:p> <urn:b> .", "", "<urn:a> .\n", Some(1)),
        // A dot in a string and a comment behind the statement start no second one.
        ("a.nq", &lines, r#"<urn:s> <@@> "a. b" <urn:g> ."#, "bad iri", "urn:p", None),
        ("a.nt", &lines, "<urn:s> <urn:p> <@@> . # as <urn:a> .", "bad iri", "urn:o", None),
        // Refused by the unchecked reading, too.
        ("a.nt", &lines, r#"<urn:s> <urn:p> "@@" ."#, r"\q", "q", Some(1)),
        ("a.nt", &lines, "<urn:s> <urn:p> @@ .", "42", r#""42""#, Some(1)),
        // A byte order mark before a statement, and before what holds none. No statement starts so.
        ("a.nt", &alone, "@@<urn:a> <urn:p> <urn:o> .\n", "\u{FEFF}", "", Some(1)),
        ("a.nt", &alone, "@@# made by hand\n<urn:a> <urn:p> <urn:o> .\n", "\u{FEFF}", "", Some(0)),
        ("a.nq", &lines, r#"@@VERSION "1.2""#, "\u{A0}", "", Some(0)),
        ("a.nq", &lines, r#"VERSION "1.2"@@<urn:s> <urn:p> <urn:a> ."#, " ", "\n", Some(0)),
    ] {
        let loaded = |text: &str| {
            let dir = tempdir().unwrap();
            let file = dir.path().join(name);
            fs::write(&file, document(&statement.replace("@@", text))).unwrap();
            let beside = dir.path().join("beside.nt");
            fs::write(&beside, "<urn:s> <urn:p> <bad iri> .\n").unwrap();
            let store = StoreService::new(StoreConfig::in_memory()).unwrap();
            load(&store, &[&file, &beside], GraphTarget::DefaultGraph)
        };
        let (report, corrected) = (loaded(bad), loaded(good));
        assert_eq!((report.quarantined_records, corrected.quarantined_records), (2, 1), "{name} {statement:.120}");
        let (lost, count) = (corrected.parsed - report.parsed, report.quarantined - 1);
        let right = count == at_least.unwrap_or(lost) && count <= lost;
        if !right || report.quarantined_at_least != at_least.is_some() {
            wrong.push(format!("{name} {statement:.120}: {count} for {lost}, at least: {}", report.quarantined_at_least));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What a load reports as lost doesn't depend on how much of a statement's text it keeps
/// (`store.quarantine_text_bytes`): the first is about the load, the second about the record. A load
/// with a record reports one at least, also where the record counts as none.
#[test]
fn the_count_of_what_was_lost_is_the_same_however_much_text_is_kept() {
    let dir = tempdir().unwrap();
    // Refused past the first MiB of the line, so there may be more than the one.
    let long = format!("<urn:s> <urn:p> \"{}\" <bad iri> .", "x".repeat(1 << 20));
    let mut wrong = Vec::new();
    let ttl = "<urn:s> <urn:p> 1, 1 ; <urn:q> <a%&b> .";
    // The file's name, its text, the records, and the count with whether there may be more.
    type Case<'t> = (&'t str, &'t [u8], u64, (u64, bool));
    let rdf = r#"<r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><r:Description r:about="bad iri"/></r:RDF>"#;
    let cases: [Case<'_>; 13] = [
        ("a.nt", b"<urn:s> <urn:p> <bad iri> .", 1, (1, false)),
        ("a.nt", b"<urn:s> <urn:p> \"\xFF\" .", 1, (1, false)),
        (
            "a.nt",
            b"<urn:s> <urn:p> _:a . <urn:s> <urn:p> _:b .",
            1,
            (1, true),
        ),
        (
            "a.nq",
            b"<urn:s> <urn:p> _:a . _:a <urn:p> \"\xFF\" .",
            1,
            (1, true),
        ),
        // One statement, broken into two lines.
        ("a.nt", b"<urn:s> <urn:p> \"a\nb\" .", 2, (1, true)),
        ("a.nq", b"VERSION \"1.2\" .", 1, (1, true)),
        ("a.nt", b"not rdf", 1, (1, true)),
        (
            "a.nt",
            b"not rdf\n<urn:s> <urn:p> <bad iri> .",
            2,
            (1, true),
        ),
        ("a.rdf", rdf.as_bytes(), 1, (1, true)),
        ("a.nq", long.as_bytes(), 1, (1, true)),
        ("a.ttl", ttl.as_bytes(), 1, (3, false)),
        ("a.jsonld", b"[{\"@id\": 42, \"urn:p\": 1}]", 1, (1, true)),
        // An element counts as one, however many statements it would have given
        // (docs/design/quarantine.md).
        (
            "a.jsonld",
            b"[{\"@id\": 42, \"urn:p\": [1, 2, 3]}]",
            1,
            (1, true),
        ),
    ];
    for (name, text, records, lost) in cases {
        let file = dir.path().join(name);
        fs::write(&file, [text, b"\n"].concat()).unwrap();
        let text = String::from_utf8_lossy(text);
        for kept in [0, 8, 1 << 20, 4 << 20] {
            let store = StoreService::new(StoreConfig {
                quarantine_text_bytes: kept,
                ..StoreConfig::in_memory()
            })
            .unwrap();
            let report = load(&store, &[&file], GraphTarget::DefaultGraph);
            let got = (report.quarantined, report.quarantined_at_least);
            if got != lost || report.quarantined_records != records {
                wrong.push(format!("{text:.60}, {kept} bytes kept: {got:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Counting what was lost changes nothing of what is loaded: a node without an `@id` after a
/// skipped element keeps its own name, and isn't taken for the next file's.
#[test]
fn a_skipped_element_leaves_the_names_of_later_nodes() {
    let dir = tempdir().unwrap();
    let files = [
        ("a.jsonld", r#"[{"@id": 42, "urn:q": 0}, {"urn:p": 1}]"#),
        ("b.jsonld", r#"[{"urn:other": 2}, {"urn:p": 1}]"#),
    ]
    .map(|(name, document)| {
        let file = dir.path().join(name);
        fs::write(&file, document).unwrap();
        file
    });
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let report = load(&store, &[&files[0], &files[1]], GraphTarget::DefaultGraph);
    assert_eq!((report.parsed, report.inserted), (3, 3));
}
