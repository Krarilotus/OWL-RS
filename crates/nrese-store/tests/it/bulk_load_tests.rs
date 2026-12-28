//! E5 gate (store side): bulk loading files through parallel parsing and the engine's bulk
//! path.

use crate::support::Writes;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use nrese_store::{BulkLoadRequest, GraphTarget, StoreConfig, StoreError, StoreMode, StoreService};
use tempfile::tempdir;

fn service() -> StoreService {
    StoreService::new(StoreConfig::in_memory()).expect("store")
}

fn request(files: &[&Path]) -> BulkLoadRequest {
    BulkLoadRequest {
        files: files.iter().map(|path| path.to_path_buf()).collect(),
        replace: false,
        graph: GraphTarget::DefaultGraph,
        invalid: Some(nrese_store::InvalidStatements::Strict),
    }
}

/// A single integer from a `SELECT (COUNT… AS ?n)` query.
fn count(service: &StoreService, query: &str) -> u64 {
    let result = service.execute_query_str(query).expect("query");
    let json: serde_json_lite::Value = serde_json_lite::parse(&result.payload);
    json.first_binding_integer("n")
}

/// Enough lines that the parser splits the file into several chunks (oxttl's minimum chunk
/// is 16 KiB). Every subject is a blank node; `_:b{i}` recurs throughout the file, so a
/// label mapped differently in two chunks would show up as extra nodes.
fn ntriples(lines: usize) -> String {
    let mut out = String::new();
    for i in 0..lines {
        writeln!(
            out,
            "_:b{} <http://example.com/p{}> \"value {i}\" .",
            i % 97,
            i % 5
        )
        .unwrap();
    }
    out
}

#[test]
fn parallel_ntriples_keep_blank_nodes_consistent_across_chunks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.nt");
    fs::write(&path, ntriples(20_000)).unwrap();
    assert!(fs::metadata(&path).unwrap().len() > 8 * 16 * 1024, "splits");

    let service = service();
    let report = service.bulk_load(&request(&[&path])).expect("load");
    assert_eq!(
        (report.parsed, report.inserted, report.revision),
        (20_000, 20_000, 1)
    );
    assert_eq!(
        count(
            &service,
            "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }"
        ),
        97
    );

    // A second load of the same file gets fresh blank nodes.
    let report = service.bulk_load(&request(&[&path])).expect("load");
    assert_eq!(report.inserted, 20_000);
    assert_eq!(
        count(
            &service,
            "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }"
        ),
        194
    );
}

#[test]
fn quads_turtle_and_graph_targets() {
    let dir = tempdir().unwrap();
    let nquads = dir.path().join("data.nq");
    fs::write(
        &nquads,
        "<http://example.com/a> <http://example.com/p> \"1\" <http://example.com/g1> .\n\
         <http://example.com/a> <http://example.com/p> \"2\" .\n",
    )
    .unwrap();
    let turtle = dir.path().join("data.ttl");
    fs::write(
        &turtle,
        "@prefix ex: <http://example.com/> .\n\
         ex:b ex:p [ ex:q \"nested\" ] .\n\
         <relative> ex:p ex:c .\n",
    )
    .unwrap();

    let service = service();
    let mut load = request(&[&nquads, &turtle]);
    load.graph = GraphTarget::NamedGraph("http://example.com/g2".to_owned());
    let report = service.bulk_load(&load).expect("load");
    assert_eq!(report.inserted, 5);
    // N-Quads keep their graphs; Turtle goes to the target graph.
    let in_graph = |graph: &str| {
        count(
            &service,
            &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{graph}> {{ ?s ?p ?o }} }}"),
        )
    };
    assert_eq!(in_graph("http://example.com/g1"), 1);
    assert_eq!(in_graph("http://example.com/g2"), 3);
    assert_eq!(
        count(&service, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }"),
        1
    );
    // Relative IRIs resolve against the file's URL.
    let relative = url_of(&turtle).replace("data.ttl", "relative");
    assert_eq!(
        count(
            &service,
            &format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <http://example.com/g2> {{ <{relative}> ?p ?o }} }}"
            )
        ),
        1
    );
}

fn url_of(path: &Path) -> String {
    let canonical = path.canonicalize().unwrap();
    url::Url::from_file_path(canonical).unwrap().to_string()
}

#[test]
fn replace_swaps_the_dataset() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("first.nt");
    let second = dir.path().join("second.nt");
    fs::write(&first, ntriples(100)).unwrap();
    fs::write(
        &second,
        "<http://example.com/x> <http://example.com/p> <http://example.com/y> .\n",
    )
    .unwrap();
    let service = service();
    service.bulk_load(&request(&[&first])).expect("load");
    let mut replace = request(&[&second]);
    replace.replace = true;
    let report = service.bulk_load(&replace).expect("replace");
    assert_eq!((report.inserted, report.deleted), (1, 100));
    assert_eq!(service.stats().unwrap().quad_count, 1);
}

#[test]
fn a_parse_error_names_the_file_and_changes_nothing() {
    let dir = tempdir().unwrap();
    let good = dir.path().join("good.nt");
    let bad = dir.path().join("bad.nt");
    fs::write(&good, ntriples(10)).unwrap();
    fs::write(&bad, "<http://example.com/x> <broken\n").unwrap();
    let service = service();
    let error = service.bulk_load(&request(&[&good, &bad])).unwrap_err();
    match error {
        StoreError::FileParse { path, .. } => assert_eq!(path, bad),
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(service.stats().unwrap().quad_count, 0);
    assert_eq!(service.current_revision(), 0);

    let error = service
        .bulk_load(&request(&[&dir.path().join("data.unknown")]))
        .unwrap_err();
    assert!(matches!(error, StoreError::Configuration(_)), "{error}");
}

/// By default bad statements are quarantined and the rest loads: lines of N-Triples,
/// statements of Turtle, node elements of RDF/XML (more in quarantine_tests.rs).
#[test]
fn bad_statements_are_quarantined_and_the_rest_loads() {
    let dir = tempdir().unwrap();
    let lines = dir.path().join("lines.nt");
    let mut text = ntriples(10);
    text.push_str("<http://example.com/x> <broken\n");
    text.push_str("<http://example.com/y> <http://example.com/p> \"ok\" .\n");
    fs::write(&lines, text).unwrap();
    let turtle = dir.path().join("doc.ttl");
    fs::write(
        &turtle,
        "@prefix ex: <http://example.com/> .\nex:t1 ex:p 1 .\nex:t2 ex:p ex:q ex:r .\nex:t3 ex:p 3 .\n",
    )
    .unwrap();
    // RDF/XML: the node element with the bad language tag goes, the others stay.
    let xml = dir.path().join("doc.rdf");
    fs::write(
        &xml,
        "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\" xmlns:e=\"http://example.com/\">         <rdf:Description rdf:about=\"http://example.com/x1\"><e:p>1</e:p></rdf:Description>         <rdf:Description rdf:about=\"http://example.com/x2\"><e:p xml:lang=\"es/wn\">2</e:p></rdf:Description>         <rdf:Description rdf:about=\"http://example.com/x3\"><e:p>3</e:p></rdf:Description>         </rdf:RDF>",
    )
    .unwrap();
    let service = service();
    let report = service
        .bulk_load(&BulkLoadRequest {
            invalid: None,
            ..request(&[&lines, &turtle, &xml])
        })
        .unwrap();
    assert_eq!(report.quarantined, 3);
    assert_eq!(report.inserted, 15);
    // Strict: the first bad statement stops the load.
    let service = self::service();
    assert!(service.bulk_load(&request(&[&lines])).is_err());
}

#[test]
fn durable_bulk_loads_survive_a_restart() {
    let dir = tempdir().unwrap();
    let data = dir.path().join("data.nt");
    fs::write(&data, ntriples(5_000)).unwrap();
    let config = StoreConfig {
        mode: StoreMode::OnDisk,
        data_dir: dir.path().join("store"),
        ..StoreConfig::in_memory()
    };
    {
        let service = StoreService::new(config.clone()).expect("store");
        service.bulk_load(&request(&[&data])).expect("load");
        service
            .execute_update_str(
                "INSERT DATA { <http://example.com/after> <http://example.com/p> 1 }",
            )
            .expect("update");
    }
    let service = StoreService::new(config).expect("reopen");
    assert_eq!(service.stats().unwrap().quad_count, 5_001);
    assert_eq!(service.current_revision(), 2);
}

/// Just enough JSON to read a count out of SPARQL JSON results, without a dependency.
mod serde_json_lite {
    pub struct Value(String);

    pub fn parse(bytes: &[u8]) -> Value {
        Value(String::from_utf8(bytes.to_vec()).expect("utf-8"))
    }

    impl Value {
        pub fn first_binding_integer(&self, variable: &str) -> u64 {
            let key = format!("\"{variable}\"");
            let after = &self.0[self.0.find(&key).expect("binding") + key.len()..];
            let value = after.find("\"value\"").expect("value") + "\"value\"".len();
            after[value..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .expect("integer")
        }
    }
}

/// A load reports its progress, and a cancelled one stops before its next file and
/// commits nothing.
#[test]
fn loads_report_progress_and_stop_when_cancelled() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("a.nt");
    let second = dir.path().join("b.nt");
    fs::write(&first, ntriples(50)).unwrap();
    fs::write(&second, ntriples(70)).unwrap();
    let service = service();
    let progress = nrese_store::LoadProgress::default();
    let report = service
        .bulk_load_with(&request(&[&first, &second]), &progress)
        .unwrap();
    assert_eq!(progress.files(), (2, 2));
    assert_eq!(progress.parsed(), report.parsed);
    let before = count(&service, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }");
    // New statements, which a load that went through would add.
    let third = dir.path().join("c.nt");
    fs::write(&third, ntriples(80).replace("http://", "urn:other:http://")).unwrap();
    let cancelled = nrese_store::LoadProgress::default();
    cancelled.cancel();
    let error = service
        .bulk_load_with(&request(&[&third]), &cancelled)
        .unwrap_err();
    assert!(matches!(error, StoreError::LoadCancelled), "{error}");
    assert_eq!(
        count(&service, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }"),
        before
    );
}

/// Bulk loads number new terms in the order they first occur in the files, whatever the
/// number of threads parsing them (one chunk per thread): the same ids, so the same
/// answers in the same order (a scan answers in id order).
#[test]
fn loads_give_the_same_ids_at_any_thread_count() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.nt");
    let mut text = ntriples(20_000);
    for i in 0..20_000 {
        writeln!(
            text,
            "<http://example.com/s{}> <http://example.com/q{}> <http://example.com/o{}> .",
            (i * 7919) % 5000,
            i % 11,
            (i * 104_729) % 3000
        )
        .unwrap();
    }
    fs::write(&path, text).unwrap();
    let answers = |threads: usize| {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        let service = service();
        pool.install(|| service.bulk_load(&request(&[&path])).expect("load"));
        // Blank nodes are labelled afresh per load: the IRIs' statements, whose ids lie
        // among the blank nodes' (any difference there moves them too).
        service
            .execute_query_str("SELECT * WHERE { ?s ?p ?o FILTER(isIRI(?s)) }")
            .expect("query")
            .payload
    };
    let one = answers(1);
    assert_eq!(answers(6), one);
    assert_eq!(answers(3), one);
}

/// A node object without an `@id` is a blank node of its own document (JSON-LD 1.1 §3.3), so two
/// files of one load that each hold one give two nodes.
#[test]
fn nodes_without_an_id_in_two_json_ld_files_stay_apart() {
    let dir = tempdir().unwrap();
    let files = ["a", "b"].map(|name| {
        let path = dir.path().join(format!("{name}.jsonld"));
        fs::write(&path, format!(r#"{{"http://example.com/{name}": "x"}}"#)).unwrap();
        path
    });
    let service = service();
    (service.bulk_load(&request(&[&files[0], &files[1]]))).expect("load");
    let subjects = "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }";
    assert_eq!(count(&service, subjects), 2);
}

/// Binary RDF takes any string as a label, here `a.`, which N-Triples can't end with: a file that
/// uses it twice loads as one node, and what the store then exports as N-Quads reads back as the
/// same two statements.
#[test]
fn a_label_only_binary_rdf_can_write_loads_as_one_the_export_can_write() {
    use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad};
    use nrese_rdf_io::{RdfFormat, RdfParser, RdfSerializer};
    let dir = tempdir().unwrap();
    let path = dir.path().join("data.brf");
    let file = fs::File::create(&path).unwrap();
    let mut writer = RdfSerializer::from_format(RdfFormat::BinaryRdf).for_writer(file);
    for property in ["name", "age"] {
        let quad = Quad::new(
            BlankNode::new_unchecked("a."),
            NamedNode::new_unchecked(format!("http://example.com/{property}")),
            Literal::new_simple_literal("x"),
            GraphName::DefaultGraph,
        );
        writer.serialize_quad(&quad).unwrap();
    }
    writer.finish().unwrap();
    let service = service();
    service.bulk_load(&request(&[&path])).expect("load");
    let format = nrese_store::DatasetBackupFormat::NQuads;
    let export = service.export_dataset(&nrese_store::ReadScope::All, format);
    let export = export.unwrap().payload;
    let read: Result<Vec<Quad>, _> = RdfParser::from_format(RdfFormat::NQuads)
        .for_slice(&export)
        .collect();
    let text = String::from_utf8_lossy(&export);
    let read = read.unwrap_or_else(|error| panic!("{error} in {text}"));
    assert_eq!(read.len(), 2, "{text}");
    assert_eq!(read[0].subject, read[1].subject, "{text}");
}
