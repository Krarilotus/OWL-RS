use crate::support::Writes;
use std::fs;
use std::path::PathBuf;

use nrese_store::{
    GraphReadRequest, GraphTarget, GraphWriteRequest, QueryResultKind, SparqlQueryRequest,
    SparqlUpdateRequest, StoreConfig, StoreError, StoreService,
};
use tempfile::tempdir;

fn test_ontology() -> &'static str {
    "@prefix ex: <http://example.com/> .
ex:s ex:p ex:o .
"
}

fn new_in_memory_service() -> Result<StoreService, Box<dyn std::error::Error>> {
    let config = StoreConfig::in_memory();

    Ok(StoreService::new(config)?)
}

#[test]
fn preload_ontology_and_query_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let ontology_path = temp.path().join("test_ontology.ttl");
    fs::write(&ontology_path, test_ontology())?;

    let config = StoreConfig::in_memory().with_ontology(ontology_path);

    let service = StoreService::new(config)?;
    let stats = service.stats()?;
    assert_eq!(stats.quad_count, 1);
    assert_eq!(stats.named_graph_count, 0);
    assert!(!stats.is_empty);
    assert!(service.preloaded_ontology_path().is_some());

    let select = service.execute_query_str("SELECT ?s WHERE { ?s ?p ?o }")?;
    assert_eq!(select.kind, QueryResultKind::Solutions);
    assert_eq!(select.media_type, "application/sparql-results+json");
    let select_text = String::from_utf8(select.payload)?;
    assert!(select_text.contains("http://example.com/s"));

    let ask = service.execute_query_str("ASK WHERE { <http://example.com/s> ?p ?o }")?;
    assert_eq!(ask.kind, QueryResultKind::Boolean);
    assert_eq!(ask.media_type, "application/sparql-results+json");
    let ask_text = String::from_utf8(ask.payload)?;
    assert!(ask_text.contains("true"));

    let construct = service.execute_query(&SparqlQueryRequest::all(
        "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }",
    ))?;
    assert_eq!(construct.kind, QueryResultKind::Graph);
    assert_eq!(construct.media_type, "application/n-triples");
    let graph_text = String::from_utf8(construct.payload)?;
    assert!(graph_text.contains("<http://example.com/s>"));

    Ok(())
}

#[test]
fn ontology_preload_requires_existing_file() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let missing_path: PathBuf = temp.path().join("missing.ttl");

    let config = StoreConfig::in_memory().with_ontology(missing_path);

    match StoreService::new(config) {
        Ok(_) => Err("expected ontology preload to fail".into()),
        Err(StoreError::OntologyFileNotFound { .. }) => Ok(()),
        Err(other) => Err(format!("unexpected error: {other}").into()),
    }
}

/// Spec (docs/ops/server-setup.md, "Each file's format comes from its extension"): a file a bulk
/// load reads by its extension is read as the configured ontology too, to the same statement.
#[test]
fn the_ontology_file_takes_every_extension_a_load_takes() {
    let temp = tempdir().unwrap();
    let triple = "<http://example.com/s> <http://example.com/p> <http://example.com/o> .\n";
    let xml = "<rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#' \
               xmlns:ex='http://example.com/'><rdf:Description \
               rdf:about='http://example.com/s'><ex:p rdf:resource='http://example.com/o'/>\
               </rdf:Description></rdf:RDF>";
    let json =
        r#"{"@id":"http://example.com/s","http://example.com/p":{"@id":"http://example.com/o"}}"#;
    let files = [
        (["nt", "ntriples", "nq", "nquads"].as_slice(), triple),
        (&["ttl", "turtle", "trig", "n3"], triple),
        (&["rdf", "xml", "owl", "rdfxml", "OWL"], xml),
        (&["jsonld", "json"], json),
        (&["brf"], triple),
    ];
    let holds = |service: &StoreService| {
        let ask = "ASK { <http://example.com/s> <http://example.com/p> <http://example.com/o> }";
        let answer = service.execute_query_str(ask).unwrap().payload;
        String::from_utf8(answer).unwrap().contains("true")
            && service.stats().unwrap().quad_count == 1
    };
    for (extensions, text) in files {
        for extension in extensions {
            let path = temp.path().join(format!("ontology.{extension}"));
            fs::write(&path, text).unwrap();
            if *extension == "brf" {
                let triples = temp.path().join("ontology.nt");
                nrese_store::convert_file(&triples, &path).unwrap();
            }
            let loaded = new_in_memory_service().unwrap();
            let request = nrese_store::BulkLoadRequest {
                files: vec![path.clone()],
                replace: false,
                graph: GraphTarget::DefaultGraph,
                invalid: Some(nrese_store::InvalidStatements::Strict),
            };
            loaded.bulk_load(&request).unwrap();
            assert!(holds(&loaded), ".{extension}: the load");
            let preloaded = StoreService::new(StoreConfig::in_memory().with_ontology(path))
                .unwrap_or_else(|error| panic!(".{extension}: {error}"));
            assert!(holds(&preloaded), ".{extension}: the ontology file");
        }
    }
}

#[test]
fn graph_store_named_graph_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
    let config = StoreConfig::in_memory();
    let service = StoreService::new(config)?;
    let named_graph = GraphTarget::NamedGraph("http://example.com/graph/one".to_owned());

    let write_report = service.execute_graph_write(&GraphWriteRequest {
        target: named_graph.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:s ex:p ex:o ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    assert!(write_report.modified);
    assert!(write_report.created);
    assert_eq!(write_report.revision, 1);

    let read = service.execute_graph_read(
        &nrese_store::ReadContext::all(),
        &GraphReadRequest {
            target: named_graph.clone(),
            format: nrese_store::GraphResultFormat::NTriples,
        },
    )?;
    let read_body = String::from_utf8(read.payload)?;
    assert!(read_body.contains("http://example.com/s"));

    let delete_report = service.execute_graph_delete(&named_graph)?;
    assert!(delete_report.modified);
    assert_eq!(delete_report.revision, 2);
    let read_after_delete = service.execute_graph_read(
        &nrese_store::ReadContext::all(),
        &GraphReadRequest {
            target: named_graph,
            format: nrese_store::GraphResultFormat::NTriples,
        },
    )?;
    assert!(
        String::from_utf8(read_after_delete.payload)?
            .trim()
            .is_empty()
    );

    Ok(())
}

#[test]
fn revision_increments_monotonically_across_mutations() -> Result<(), Box<dyn std::error::Error>> {
    let service = new_in_memory_service()?;
    assert_eq!(service.current_revision(), 0);

    let update_report = service.execute_update(&SparqlUpdateRequest::new(
        "INSERT DATA { <http://example.com/a> <http://example.com/p> <http://example.com/b> }",
    ))?;
    assert_eq!(update_report.revision, 1);
    assert_eq!(service.current_revision(), 1);

    let write_report = service.execute_graph_write(&GraphWriteRequest {
        target: GraphTarget::DefaultGraph,
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:s ex:p ex:o ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    assert_eq!(write_report.revision, 2);
    assert_eq!(service.current_revision(), 2);

    let delete_report = service.execute_graph_delete(&GraphTarget::DefaultGraph)?;
    assert_eq!(delete_report.revision, 3);
    assert_eq!(service.current_revision(), 3);

    Ok(())
}

#[test]
fn graph_write_replace_true_replaces_only_target_graph() -> Result<(), Box<dyn std::error::Error>> {
    let service = new_in_memory_service()?;
    let named_graph = GraphTarget::NamedGraph("http://example.com/graph/replace".to_owned());

    service.execute_graph_write(&GraphWriteRequest {
        target: named_graph.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:old ex:p ex:one ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    service.execute_graph_write(&GraphWriteRequest {
        target: named_graph.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:new ex:p ex:two ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    service.execute_graph_write(&GraphWriteRequest {
        target: GraphTarget::DefaultGraph,
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:default ex:p ex:v ."
            .to_vec()
            .into(),
        replace: true,
    })?;

    let named_read = service.execute_graph_read(
        &nrese_store::ReadContext::all(),
        &GraphReadRequest {
            target: named_graph,
            format: nrese_store::GraphResultFormat::NTriples,
        },
    )?;
    let named_text = String::from_utf8(named_read.payload)?;
    assert!(named_text.contains("http://example.com/new"));
    assert!(!named_text.contains("http://example.com/old"));
    assert!(!named_text.contains("http://example.com/default"));

    Ok(())
}

#[test]
fn graph_write_reports_existing_named_graph_replacements_as_not_created()
-> Result<(), Box<dyn std::error::Error>> {
    let service = new_in_memory_service()?;
    let named_graph = GraphTarget::NamedGraph("http://example.com/graph/existing".to_owned());

    let first = service.execute_graph_write(&GraphWriteRequest {
        target: named_graph.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:first ex:p ex:one ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    let second = service.execute_graph_write(&GraphWriteRequest {
        target: named_graph,
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:second ex:p ex:two ."
            .to_vec()
            .into(),
        replace: true,
    })?;

    assert!(first.created);
    assert!(!second.created);

    Ok(())
}

#[test]
fn graph_write_accepts_relative_iris_when_base_iri_is_provided()
-> Result<(), Box<dyn std::error::Error>> {
    let service = new_in_memory_service()?;

    service.execute_graph_write(&GraphWriteRequest {
        target: GraphTarget::DefaultGraph,
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: Some("https://www.w3.org/ns/prov.ttl".to_owned()),
        payload: b"@prefix : <#> . :generated <http://www.w3.org/2002/07/owl#inverseOf> :wasGeneratedBy ."
            .to_vec().into(),
        replace: true,
    })?;

    let ask = service.execute_query_str(
        "PREFIX owl: <http://www.w3.org/2002/07/owl#>
         ASK WHERE {
           <https://www.w3.org/ns/prov.ttl#generated> owl:inverseOf <https://www.w3.org/ns/prov.ttl#wasGeneratedBy>
         }",
    )?;
    assert!(String::from_utf8(ask.payload)?.contains("true"));

    Ok(())
}

#[test]
fn graph_write_replace_false_appends_to_existing_graph() -> Result<(), Box<dyn std::error::Error>> {
    let service = new_in_memory_service()?;
    let named_graph = GraphTarget::NamedGraph("http://example.com/graph/append".to_owned());

    service.execute_graph_write(&GraphWriteRequest {
        target: named_graph.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:a ex:p ex:one ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    service.execute_graph_write(&GraphWriteRequest {
        target: named_graph.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:b ex:p ex:two ."
            .to_vec()
            .into(),
        replace: false,
    })?;

    let read = service.execute_graph_read(
        &nrese_store::ReadContext::all(),
        &GraphReadRequest {
            target: named_graph,
            format: nrese_store::GraphResultFormat::NTriples,
        },
    )?;
    let text = String::from_utf8(read.payload)?;
    assert!(text.contains("http://example.com/a"));
    assert!(text.contains("http://example.com/b"));

    Ok(())
}

#[test]
fn graph_delete_only_affects_target_named_graph() -> Result<(), Box<dyn std::error::Error>> {
    let service = new_in_memory_service()?;
    let graph_one = GraphTarget::NamedGraph("http://example.com/graph/one".to_owned());
    let graph_two = GraphTarget::NamedGraph("http://example.com/graph/two".to_owned());

    service.execute_graph_write(&GraphWriteRequest {
        target: graph_one.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:g1 ex:p ex:o ."
            .to_vec()
            .into(),
        replace: true,
    })?;
    service.execute_graph_write(&GraphWriteRequest {
        target: graph_two.clone(),
        format: nrese_store::GraphResultFormat::Turtle,
        base_iri: None,
        payload: b"@prefix ex: <http://example.com/> . ex:g2 ex:p ex:o ."
            .to_vec()
            .into(),
        replace: true,
    })?;

    service.execute_graph_delete(&graph_one)?;

    let one_after = service.execute_graph_read(
        &nrese_store::ReadContext::all(),
        &GraphReadRequest {
            target: graph_one,
            format: nrese_store::GraphResultFormat::NTriples,
        },
    )?;
    let two_after = service.execute_graph_read(
        &nrese_store::ReadContext::all(),
        &GraphReadRequest {
            target: graph_two,
            format: nrese_store::GraphResultFormat::NTriples,
        },
    )?;
    assert!(String::from_utf8(one_after.payload)?.trim().is_empty());
    assert!(String::from_utf8(two_after.payload)?.contains("http://example.com/g2"));

    Ok(())
}

#[test]
fn on_disk_mode_persists_data_and_revision_across_reopen() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempdir()?;
    let data_dir = temp.path().join("nrese-store-data");
    let config = StoreConfig::on_disk(data_dir.clone());

    {
        let service = StoreService::new(config.clone())?;
        let report = service.execute_update(&SparqlUpdateRequest::new(
            "INSERT DATA { <http://example.com/persist/s> <http://example.com/persist/p> <http://example.com/persist/o> }",
        ))?;
        assert!(report.applied);
    }

    let reopened = StoreService::new(config)?;
    assert_eq!(reopened.current_revision(), 1, "revision is persistent");
    let ask = reopened.execute_query_str(
        "ASK WHERE { <http://example.com/persist/s> <http://example.com/persist/p> <http://example.com/persist/o> }",
    )?;
    assert_eq!(ask.kind, QueryResultKind::Boolean);
    assert!(String::from_utf8(ask.payload)?.contains("true"));

    Ok(())
}

/// A reasoning marker whose removal failed is removed by the next invalidation (the
/// review of 3 October 2026, A4): it was considered gone, so a later write left the stale
/// marker claiming the inferences were current.
#[test]
fn a_failed_marker_removal_is_retried() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let store = StoreService::new(StoreConfig::on_disk(dir.path()))?;
    store.execute_update_str("INSERT DATA { <http://e/a> <http://e/p> <http://e/b> }")?;
    store.rematerialise(nrese_reasoner::rulesets::Ruleset::Rdfs)?;
    let marker = dir.path().join("reasoning.state");
    let recorded = fs::read_to_string(&marker)?;
    // A directory in its place: removing the file fails on every platform.
    fs::remove_file(&marker)?;
    fs::create_dir(&marker)?;
    fs::write(marker.join("in-the-way"), "")?;
    assert!(store.invalidate_reasoning().is_err());
    // The fault is repaired, and the stale marker is back on disk.
    fs::remove_dir_all(&marker)?;
    fs::write(&marker, recorded)?;
    store.invalidate_reasoning()?;
    assert!(!marker.exists(), "the stale marker survived");
    assert!(store.reasoning_state().is_none());
    Ok(())
}

/// A graph read stops when its token is cancelled (the HTTP timeout cancels it), instead of
/// running on for a response that gave up (the review of 3 October 2026, P5).
#[test]
fn a_cancelled_graph_read_stops() -> Result<(), Box<dyn std::error::Error>> {
    let service = StoreService::new(StoreConfig::in_memory())?;
    service.execute_update_str("INSERT DATA { <http://e/a> <http://e/p> <http://e/b> }")?;
    let request = GraphReadRequest {
        target: nrese_store::GraphTarget::DefaultGraph,
        format: nrese_store::GraphResultFormat::NTriples,
    };
    let read = nrese_store::ReadContext::all();
    assert!(service.execute_graph_read(&read, &request).is_ok());
    read.cancel.cancel();
    let error = service.execute_graph_read(&read, &request).unwrap_err();
    assert!(!error.is_request_error(), "{error}");
    Ok(())
}

/// A materialisation stops at the process's memory limit with its own error and changes
/// nothing, instead of taking the machine (a test of the U1 bound grew to 128 GB on a
/// 64 GB machine on 3 October 2026).
#[test]
fn a_materialisation_stops_at_the_process_memory_limit() -> Result<(), Box<dyn std::error::Error>> {
    let config = StoreConfig {
        process_memory_bytes: nrese_store::ProcessMemory::Bytes(1),
        ..StoreConfig::in_memory()
    };
    let store = StoreService::new(config)?;
    // Loaded past the pipeline: a write's pending changes draw on the process's memory, 1 byte
    // here (D16-039), and the data is the materialisation's, not what this tests.
    crate::support::load_past_the_pipeline(
        &store,
        "<http://e/C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://e/D> .
         <http://e/a> a <http://e/C> .",
    );
    let error = store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Rdfs)
        .unwrap_err();
    assert!(
        matches!(
            error,
            nrese_store::StoreError::ProcessMemoryLimit { limit: 1 }
        ),
        "{error}"
    );
    assert!(!error.is_request_error());
    assert!(store.reasoning_state().is_none(), "nothing was applied");
    // By default the limit is three quarters of what the process may use, read at its
    // first need.
    assert_eq!(
        StoreConfig::in_memory().process_memory_bytes,
        nrese_store::ProcessMemory::Default
    );
    let store = StoreService::new(StoreConfig::in_memory())?;
    assert!(store.process_memory_bytes().expect("the limit reads here") > 0);
    Ok(())
}

/// Spec (`RdfParser::with_preload_names`): the startup preload gives the names it has always given,
/// so that the same file adds nothing at a second start, nor at the first one after an upgrade: the
/// names here are those that stores of earlier versions hold. A JSON-LD node without an `@id` and
/// one with a label; and a Binary RDF label that N-Triples can't write, `a.`.
#[test]
fn an_ontology_keeps_its_names_at_a_second_start() -> Result<(), Box<dyn std::error::Error>> {
    use nrese_rdf_io::{RdfFormat, RdfSerializer};
    let json = r#"[{"http://e/p": "x"}, {"@id": "_:jane", "http://e/p": "y"}]"#;
    let mut binary = RdfSerializer::from_format(RdfFormat::BinaryRdf).for_writer(Vec::new());
    binary.serialize_quad(&nrese_rdf::Quad::new(
        nrese_rdf::BlankNode::new_unchecked("a."),
        nrese_rdf::NamedNode::new_unchecked("http://e/p"),
        nrese_rdf::Literal::new_simple_literal("x"),
        nrese_rdf::GraphName::DefaultGraph,
    ))?;
    let mut wrong = Vec::new();
    for (name, document, names) in [
        (
            "ontology.jsonld",
            json.as_bytes().to_vec(),
            vec!["_:jg0", "_:jx6a616e65"],
        ),
        ("ontology.brf", binary.finish()?, vec!["_:a."]),
    ] {
        let temp = tempdir()?;
        let ontology = temp.path().join(name);
        fs::write(&ontology, document)?;
        let config = StoreConfig::on_disk(temp.path().join("data")).with_ontology(ontology);
        for start in 1..=2 {
            let store = StoreService::new(config.clone())?;
            let quads = store.statements(
                &nrese_store::ReadContext::all(),
                &nrese_store::StatementPattern::default(),
            )?;
            let mut subjects: Vec<String> = quads.iter().map(|q| q.subject.to_string()).collect();
            subjects.sort();
            if subjects != names {
                wrong.push(format!(
                    "{name}, start {start}: {subjects:?}, not {names:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// The statements after a start on the store in `dir` with `document` in `dir`'s file `name`.
fn started_with(dir: &std::path::Path, name: &str, document: &str) -> Vec<String> {
    let ontology = dir.join(name);
    fs::write(&ontology, document).unwrap();
    let config = StoreConfig::on_disk(dir.join("data")).with_ontology(ontology);
    let store = StoreService::new(config).unwrap();
    let all = nrese_store::StatementPattern::default();
    let quads = store.statements(&nrese_store::ReadContext::all(), &all);
    let mut rows: Vec<String> = quads.unwrap().iter().map(ToString::to_string).collect();
    rows.sort();
    rows
}

/// Spec (docs/spec/02, blank nodes): an unchanged ontology file adds nothing at a later start,
/// whatever nodes it has: with a label, without one, a list's.
#[test]
fn an_unchanged_ontology_adds_nothing_at_a_later_start() {
    let turtle = r#"<http://e/a> <http://e/p> [ <http://e/q> "x" ] ; <http://e/l> ( 1 2 ) .
        _:b <http://e/q> "y" ."#;
    let xml = r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://e/">
        <rdf:Description rdf:about="http://e/a">
          <e:p rdf:parseType="Resource"><e:q>x</e:q></e:p>
        </rdf:Description>
        <rdf:Description rdf:nodeID="b"><e:q>y</e:q></rdf:Description>
      </rdf:RDF>"#;
    let mut wrong = Vec::new();
    for (name, document, statements) in [
        ("ontology.nt", r#"_:b <http://e/q> "y" ."#, 1),
        ("ontology.ttl", turtle, 8),
        ("ontology.trig", turtle, 8),
        ("ontology.n3", turtle, 8),
        ("ontology.rdf", xml, 3),
    ] {
        let temp = tempdir().unwrap();
        let first = started_with(temp.path(), name, document);
        assert_eq!(first.len(), statements, "{name}: {first:#?}");
        for start in 2..=3 {
            let later = started_with(temp.path(), name, document);
            if later != first {
                wrong.push(format!("{name}, start {start}: {} statements", later.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (the same): Turtle and N3 number a list's nodes otherwise, so a file that two links give as
/// the one and the other has nodes of its own in each: no list's cell of one is a member in the
/// other.
#[cfg(unix)]
#[test]
fn an_ontology_read_in_another_format_joins_no_nodes() {
    let temp = tempdir().unwrap();
    let file = temp.path().join("file");
    let mut rows = Vec::new();
    for name in ["o.ttl", "o.n3"] {
        fs::write(&file, "").unwrap();
        std::os::unix::fs::symlink(&file, temp.path().join(name)).unwrap();
        let document = "<http://e/C> <http://e/p> ( [ <http://e/q> 1 ] ) .";
        rows = started_with(temp.path(), name, document);
    }
    let subjects = |of: &str| -> std::collections::BTreeSet<&str> {
        let of = rows.iter().filter(|row| row.contains(of));
        of.map(|row| row.split(' ').next().unwrap()).collect()
    };
    let (cells, members) = (subjects("#first>"), subjects("<http://e/q>"));
    assert_eq!((cells.len(), members.len()), (2, 2), "{rows:#?}");
    assert!(cells.is_disjoint(&members), "{rows:#?}");
}

/// Spec (the same): so it is for a file of some megabytes, all of which is read: the same adds
/// nothing, and one with another byte near its end adds every node without a label anew.
#[test]
fn a_large_ontology_is_read_whole_and_named_from_all_of_it() {
    let nodes = 20_000;
    let statement = |i: usize| {
        let padded = "x".repeat(100);
        format!("[] <http://e/p> \"{i} {padded}\" .\n")
    };
    let document: String = (0..nodes).map(statement).collect();
    assert!(document.len() > 2 << 20);
    let document = document + "# A\n";
    let edited = document.replace("# A", "# B");
    let temp = tempdir().unwrap();
    for (what, document, statements) in [
        ("the first start", &document, nodes),
        ("the next", &document, nodes),
        ("edited", &edited, 2 * nodes),
    ] {
        let rows = started_with(temp.path(), "o.ttl", document);
        assert_eq!(rows.len(), statements, "{what}");
        let last = format!("\"{} x", nodes - 1);
        assert!(rows.iter().any(|row| row.contains(&last)), "{what}");
    }
}

/// Spec (the same): the nodes without a label of a file that was edited, or is at another place,
/// where its relative IRIs are others, are nodes of their own: none has the statements of two.
#[test]
fn another_ontology_file_s_unlabelled_nodes_join_no_earlier_ones() {
    let xml = |what: &str| {
        format!(
            r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#" xmlns:e="http://e/">
            <rdf:Description><e:p rdf:resource="{what}"/></rdf:Description></rdf:RDF>"#
        )
    };
    let turtle = |what: &str| format!("[] <http://e/p> <{what}> .");
    let mut wrong = Vec::new();
    for (extension, first, edited) in [
        ("ttl", turtle("#x"), turtle("http://e/y")),
        ("trig", turtle("#x"), turtle("http://e/y")),
        ("n3", turtle("#x"), turtle("http://e/y")),
        ("rdf", xml("#x"), xml("http://e/y")),
    ] {
        let name = format!("o.{extension}");
        for (change, later, document) in [
            ("edited", name.clone(), &edited),
            ("moved", format!("moved.{extension}"), &first),
        ] {
            let temp = tempdir().unwrap();
            started_with(temp.path(), &name, &first);
            let rows = started_with(temp.path(), &later, document);
            let subjects: std::collections::BTreeSet<_> =
                rows.iter().map(|row| row.split(' ').next()).collect();
            if (rows.len(), subjects.len()) != (2, 2) {
                wrong.push(format!("{extension}, {change}: {rows:#?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
