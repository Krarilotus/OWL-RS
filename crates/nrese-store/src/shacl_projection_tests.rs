//! Spec (as for reads, `ReadScope::told`): a refusal of a write's admission is told
//! to a writer who may read only some graphs as a read is: its class and configured limit,
//! not the bytes held and asked for, which a scan of graphs it may not read can size. A
//! writer of every graph is told the amounts.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::{
    BulkLoadRequest, DEFAULT_SHAPES_GRAPH, GateSeverity, GraphTarget, MutationCommand,
    MutationCommitReport, MutationError, MutationPipeline, MutationTicket, ProcessMemory,
    ReadScope, Requester, ShaclGate, SparqlUpdateRequest, StoreConfig, StoreError, StoreService,
    WriteScope,
};

const EX: &str = "http://example.com/";

/// A writer who reads and writes only `ex:g`.
fn restricted() -> Requester {
    let access = Arc::new(nrese_sparql::GraphAccess {
        graphs: vec![format!("{EX}g")],
        ..nrese_sparql::GraphAccess::default()
    });
    Requester {
        read: ReadScope::of(Some(Arc::clone(&access))),
        write: WriteScope::of(Some(access)),
    }
}

fn write(
    pipeline: &MutationPipeline,
    requester: &Requester,
    update: &str,
) -> Result<MutationCommitReport, MutationError> {
    pipeline.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(update)),
        requester,
        &MutationTicket::new(),
    )
}

fn seeded(config: StoreConfig, trig: &str, mode: ReasoningMode) -> MutationPipeline {
    let store = Arc::new(StoreService::new(config).expect("store"));
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("seed.trig");
    std::fs::write(&file, trig).expect("seed file");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: None,
        })
        .expect("seed load");
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
    MutationPipeline::new(store, Arc::new(reasoner))
}

fn source(answer: Result<MutationCommitReport, MutationError>) -> StoreError {
    match answer {
        Err(MutationError::Store { source, .. }) => source,
        answer => panic!("not a store refusal: {answer:?}"),
    }
}

/// Parent failure: the gate's SHACL-SPARQL query past the write's memory (the
/// server's query memory, 64 KiB: forty subjects of ex:p make a 64,000-row product) refuses
/// a writer of ex:g with the class and its limit, the refusal a writer of every graph gets
/// without its amounts; that writer, the control, is told them.
#[test]
fn a_gate_memory_refusal_tells_a_restricted_writer_its_class_and_limit_only() {
    let wide = "SELECT $this ?value ?b ?c WHERE { ?value <http://example.com/p> ?x .
        ?b <http://example.com/p> ?y . ?c <http://example.com/p> ?z }";
    let shapes = format!(
        "<{DEFAULT_SHAPES_GRAPH}> {{ <{EX}Wide> a <http://www.w3.org/ns/shacl#NodeShape> ;
           <http://www.w3.org/ns/shacl#targetNode> <{EX}a> ;
           <http://www.w3.org/ns/shacl#sparql> [ <http://www.w3.org/ns/shacl#select> '''{wide}''' ] . }}"
    );
    let data: String = (0..40)
        .map(|i| format!("<{EX}s{i}> <{EX}p> <{EX}o> . "))
        .collect();
    let insert = format!("INSERT DATA {{ GRAPH <{EX}g> {{ {data} }} }}");
    let refused = |requester: &Requester| {
        let config = StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            total_query_memory_bytes: 64 * 1024,
            ..StoreConfig::in_memory()
        };
        let pipeline = seeded(config, &shapes, ReasoningMode::Disabled);
        source(write(&pipeline, requester, &insert))
    };
    let told = refused(&Requester::all());
    let StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(amounts)) =
        &told
    else {
        panic!("the control isn't told the amounts: {told:?}");
    };
    assert!(amounts.requested > 0 && amounts.shared, "{amounts:?}");
    let limit = amounts.limit;
    let restricted = refused(&restricted());
    assert!(
        matches!(
            restricted,
            StoreError::MemoryLimitWithoutAmounts { limit: Some(l), shared: true } if l == limit
        ),
        "{restricted:?}"
    );
    assert_eq!(restricted.to_string(), told.without_amounts().to_string());
}

/// Control: the preflight's rebuild of a stale RDFS closure, which would
/// infer from statements in a graph the writer of ex:g may not read, refused for the
/// process's memory, is told alike to that writer and to a writer of every graph: a
/// refusal with no amounts, the class and limit kept.
#[test]
fn a_preflight_memory_refusal_is_told_alike_to_a_restricted_writer() {
    let facts: String = (0..20_000)
        .map(|i| format!("<{EX}s{i}> <{EX}says> <{EX}o{i}> . "))
        .collect();
    let trig = format!(
        "<{EX}secret> {{ {facts} }} <{EX}g> {{
           <{EX}says> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <{EX}claims> }}"
    );
    fn low() -> nrese_exec::memory::Reading {
        Ok(1 << 20)
    }
    let insert = format!("INSERT DATA {{ GRAPH <{EX}g> {{ <{EX}a> <{EX}p> <{EX}b> }} }}");
    let refused = |requester: &Requester| {
        let config = StoreConfig {
            process_memory_bytes: ProcessMemory::Bytes(2 << 20),
            ..StoreConfig::in_memory()
        };
        let pipeline = seeded(config, &trig, ReasoningMode::Rdfs);
        crate::service::test_memory_watch::with(1 << 40, low, || {
            source(write(&pipeline, requester, &insert))
        })
    };
    let told = refused(&Requester::all());
    assert!(
        matches!(told, StoreError::ProcessMemoryLimit { .. }),
        "{told:?}"
    );
    assert_eq!(format!("{:?}", refused(&restricted())), format!("{told:?}"));
}
