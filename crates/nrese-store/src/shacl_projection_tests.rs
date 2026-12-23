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
        patterns: nrese_sparql::GraphPatterns {
            graphs: vec![format!("{EX}g")],
            ..nrese_sparql::GraphPatterns::default()
        },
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

/// The server's query memory in these tests, the one limit a restricted caller is told.
const QUERY_MEMORY: usize = 64 * 1024;

/// Forty subjects of ex:p in ex:g: three of them joined make a 64,000-row product, past
/// [`QUERY_MEMORY`].
fn forty() -> String {
    (0..40)
        .map(|i| format!("<{EX}s{i}> <{EX}p> <{EX}o> . "))
        .collect()
}

/// What the gate tells `requester` of a write of [`forty`] into ex:g under enforcing shapes
/// whose SHACL-SPARQL query is that product, the shapes graph also asking for the
/// entailment regime `regime` (none where empty).
fn gate_refusal(requester: &Requester, regime: &str) -> StoreError {
    let wide = "SELECT $this ?value ?b ?c WHERE { ?value <http://example.com/p> ?x .
        ?b <http://example.com/p> ?y . ?c <http://example.com/p> ?z }";
    let entailment = match regime {
        "" => String::new(),
        regime => format!("<{EX}any> <http://www.w3.org/ns/shacl#entailment> <{regime}> ."),
    };
    let shapes = format!(
        "<{DEFAULT_SHAPES_GRAPH}> {{ <{EX}Wide> a <http://www.w3.org/ns/shacl#NodeShape> ;
           <http://www.w3.org/ns/shacl#targetNode> <{EX}a> ;
           <http://www.w3.org/ns/shacl#sparql> [ <http://www.w3.org/ns/shacl#select> '''{wide}''' ] .
           {entailment} }}"
    );
    let config = StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        total_query_memory_bytes: QUERY_MEMORY,
        ..StoreConfig::in_memory()
    };
    let pipeline = seeded(config, &shapes, ReasoningMode::Disabled);
    let insert = format!("INSERT DATA {{ GRAPH <{EX}g> {{ {} }} }}", forty());
    source(write(&pipeline, requester, &insert))
}

/// The refusal a restricted caller is to be told: the class, and the configured query
/// memory.
fn told_the_setting(refusal: &StoreError) -> bool {
    matches!(
        refusal,
        StoreError::MemoryLimitWithoutAmounts {
            limit: Some(QUERY_MEMORY),
            shared: true
        }
    )
}

/// Parent failure: the gate's SHACL-SPARQL join past the server's query memory
/// refuses a writer of ex:g with the class and the configured limit, 64 KiB, not the
/// join's working allowance; a writer of every graph, the control, is told the join's
/// diagnostic with its amounts.
#[test]
fn a_gate_memory_refusal_tells_a_restricted_writer_its_class_and_limit_only() {
    let told = gate_refusal(&Requester::all(), "");
    let StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(amounts)) =
        &told
    else {
        panic!("the control isn't told the amounts: {told:?}");
    };
    assert!(
        amounts.requested > 0 && amounts.shared && amounts.rows.is_some(),
        "{amounts:?}"
    );
    let restricted = gate_refusal(&restricted(), "");
    assert!(told_the_setting(&restricted), "{restricted:?}");
}

/// Parent failure: the same refusal is told alike to a writer of ex:g whatever else the
/// validation holds that it can't see: here the failure of a hidden shapes graph's
/// `sh:entailment`, charged before the join runs, as long or longer.
#[test]
fn a_hidden_charge_beside_a_gate_memory_refusal_is_not_told() {
    let short = gate_refusal(&restricted(), "http://example.com/e");
    let long = gate_refusal(
        &restricted(),
        &format!("http://example.com/e/{}", "x".repeat(512)),
    );
    assert!(told_the_setting(&short), "{short:?}");
    assert_eq!(format!("{long:?}"), format!("{short:?}"));
}

/// Parent failure, a read: the same join, run as a query by a reader of ex:g, is refused
/// with the class and the configured limit; a reader of every graph, the control, is told
/// the join's diagnostic.
#[test]
fn a_join_memory_refusal_tells_a_restricted_reader_its_class_and_limit_only() {
    let config = StoreConfig {
        total_query_memory_bytes: QUERY_MEMORY,
        ..StoreConfig::in_memory()
    };
    let pipeline = seeded(
        config,
        &format!("<{EX}g> {{ {} }}", forty()),
        ReasoningMode::Disabled,
    );
    let query = format!(
        "SELECT * WHERE {{ GRAPH <{EX}g> {{ ?a <{EX}p> ?x . ?b <{EX}p> ?y . ?c <{EX}p> ?z }} }}"
    );
    let read = |scope: ReadScope| {
        let store = pipeline.store();
        let prepared = store
            .prepare_query(&crate::SparqlQueryRequest::new(&query, scope))
            .expect("prepared");
        store
            .run_query(&prepared, &crate::CancellationToken::new(), std::io::sink())
            .expect_err("refused")
    };
    let told = read(ReadScope::All);
    assert!(
        matches!(
            &told,
            StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(
                amounts
            )) if amounts.rows.is_some()
        ),
        "{told:?}"
    );
    let restricted = read(restricted().read);
    assert!(told_the_setting(&restricted), "{restricted:?}");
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

/// The limit a request with no limit of its own is told: the queries' pool, its 64 KiB.
const POOL: usize = QUERY_MEMORY;
/// A request's own limit, below the pool's.
const OWN: usize = 48 * 1024;
/// The process's limit, above the pool's.
const PROCESS: usize = 1 << 20;

/// A store over `runtime` (a process of [`PROCESS`] and a pool of [`POOL`]), holding `n`
/// subjects of ex:p in ex:g, read under no memory watch of its own.
fn store_on(runtime: &Arc<crate::Runtime>, n: usize) -> Arc<StoreService> {
    let config = StoreConfig {
        process_memory_bytes: ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::with_runtime(config, Arc::clone(runtime)).expect("store"));
    let dir = tempfile::tempdir().expect("dir");
    let file = dir.path().join("seed.trig");
    let data: String = (0..n)
        .map(|i| format!("<{EX}s{i}> <{EX}p> <{EX}o{i}> . "))
        .collect();
    std::fs::write(&file, format!("<{EX}g> {{ {data} }}")).expect("seed file");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: None,
        })
        .expect("seed load");
    store
}

fn runtime() -> Arc<crate::Runtime> {
    Arc::new(crate::Runtime::new(PROCESS as u64, POOL))
}

/// `bytes` held of `budget` by another holder, as long as the result lives.
fn held_of(
    budget: Arc<nrese_exec::SharedBudget>,
    bytes: usize,
) -> (nrese_exec::Envelope, nrese_exec::Reservation) {
    let other = nrese_exec::Envelope::new(None, Some(budget));
    let mut held = nrese_exec::Reservation::new(Arc::new(other.part()));
    held.charge(bytes).expect("room for the other holder");
    (other, held)
}

/// The query's refusal for `scope`, with the request's own limit `limit`, at its
/// preparation or its run.
fn read_refusal(
    store: &StoreService,
    query: &str,
    scope: ReadScope,
    limit: Option<usize>,
) -> StoreError {
    let mut request = crate::SparqlQueryRequest::new(query, scope);
    request.memory_limit = limit;
    let prepared = match store.prepare_query(&request) {
        Ok(prepared) => prepared,
        Err(refused) => return refused,
    };
    store
        .run_query(&prepared, &crate::CancellationToken::new(), std::io::sink())
        .expect_err("refused")
}

/// The join of [`forty`]'s product, past every limit here.
fn join() -> String {
    format!(
        "SELECT * WHERE {{ GRAPH <{EX}g> {{ ?a <{EX}p> ?x . ?b <{EX}p> ?y . ?c <{EX}p> ?z }} }}"
    )
}

/// Whether `refusal` is a memory refusal with the amounts a reader of every graph is told,
/// a join's (`rows`) or an ordinary charge's.
fn full(refusal: &StoreError, join: bool) -> bool {
    matches!(
        refusal,
        StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(amounts))
            if amounts.rows.is_some() == join
    )
}

/// Parent failure: a restricted reader's join, with a limit of its own, is told that limit
/// whether its own envelope binds or the queries' pool does, which another holder's load
/// decides; a reader of every graph, the control, is told the join's diagnostic.
#[test]
fn a_join_refusal_is_told_alike_whichever_of_request_and_pool_binds() {
    let runtime = runtime();
    let store = store_on(&runtime, 40);
    let told = |load: usize| {
        let _other = held_of(runtime.query_pool().expect("pool").clone(), load);
        assert!(full(
            &read_refusal(&store, &join(), ReadScope::All, Some(OWN)),
            true
        ));
        read_refusal(&store, &join(), restricted().read, Some(OWN))
    };
    let (envelope, pool) = (told(0), told(POOL - 16 * 1024));
    assert!(
        matches!(
            envelope,
            StoreError::MemoryLimitWithoutAmounts {
                limit: Some(OWN),
                shared: false
            }
        ),
        "{envelope:?}"
    );
    assert_eq!(format!("{pool:?}"), format!("{envelope:?}"));
}

/// Parent failure: with no limit of its own, a restricted reader's join is told the
/// queries' pool whether the pool binds or the process does, which maintenance's load
/// decides: two shared levels, two configured limits, one refusal class.
#[test]
fn a_join_refusal_is_told_alike_whichever_shared_level_binds() {
    let runtime = runtime();
    let store = store_on(&runtime, 40);
    let told = |load: usize| {
        let _maintenance = held_of(runtime.memory().expect("process"), load);
        read_refusal(&store, &join(), restricted().read, None)
    };
    let (pool, process) = (told(0), told(PROCESS - 16 * 1024));
    assert!(
        matches!(
            pool,
            StoreError::MemoryLimitWithoutAmounts {
                limit: Some(POOL),
                shared: true
            }
        ),
        "{pool:?}"
    );
    assert_eq!(format!("{process:?}"), format!("{pool:?}"));
}

/// Parent failure: an ordinary charge's refusal, a scan's columns past the room left, with
/// no limit of its own, is told a restricted reader alike whether the queries' pool
/// refuses it or the process does, which other holders' loads decide (all of a level's
/// room held); a reader of every graph, the control, is told the charge's amounts, the
/// refusing level's limit among them.
#[test]
fn an_ordinary_refusal_is_told_alike_whichever_level_refuses() {
    let runtime = runtime();
    let store = store_on(&runtime, 400);
    let scan = format!("SELECT * WHERE {{ GRAPH <{EX}g> {{ ?s ?p ?o }} }}");
    let told = |level: Arc<nrese_exec::SharedBudget>, limit: usize| {
        let _other = held_of(Arc::clone(&level), limit - level.used());
        let amounts = match read_refusal(&store, &scan, ReadScope::All, None) {
            StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(
                amounts,
            )) if amounts.rows.is_none() => amounts,
            other => panic!("{other:?}"),
        };
        (
            amounts.limit,
            read_refusal(&store, &scan, restricted().read, None),
        )
    };
    let pool = told(runtime.query_pool().expect("pool").clone(), POOL);
    let ((pool_limit, pool), (process_limit, process)) =
        (pool, told(runtime.memory().expect("process"), PROCESS));
    assert_eq!((pool_limit, process_limit), (POOL, PROCESS));
    assert!(
        matches!(
            pool,
            StoreError::MemoryLimitWithoutAmounts {
                limit: Some(POOL),
                shared: true
            }
        ),
        "{pool:?}"
    );
    assert_eq!(format!("{process:?}"), format!("{pool:?}"));
}

/// Parent failure: a query whose parse outgrows its own limit is refused at its
/// preparation, before any run: a restricted reader is told that limit and the class, no
/// bytes held or asked for; a reader of every graph, the control, is told them.
#[test]
fn a_refused_parse_is_told_to_a_restricted_reader_without_amounts() {
    let runtime = runtime();
    let store = store_on(&runtime, 1);
    // The parse charges the IRIs it builds from prefixed names.
    let values: String = (0..5_000).map(|i| format!(" e:u{i}")).collect();
    let query =
        format!("PREFIX e: <http://e/> SELECT * WHERE {{ VALUES ?u {{{values} }} ?u ?p ?o }}");
    let full = read_refusal(&store, &query, ReadScope::All, Some(1024));
    assert!(
        matches!(
            &full,
            StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(_))
        ),
        "{full:?}"
    );
    let restricted = read_refusal(&store, &query, restricted().read, Some(1024));
    assert!(
        matches!(
            restricted,
            StoreError::MemoryLimitWithoutAmounts {
                limit: Some(1024),
                shared: false
            }
        ),
        "{restricted:?}"
    );
}

/// Parent failure: a read on pending operations whose update's parse outgrows the
/// update's own limit is refused before the read runs: a restricted reader is told the
/// update's limit and the class, no bytes held or asked for; a reader of every graph, the
/// control, is told them.
#[test]
fn a_refused_pending_parse_is_told_to_a_restricted_reader_without_amounts() {
    let runtime = runtime();
    let store = store_on(&runtime, 1);
    // The parse charges the IRIs it builds from prefixed names.
    let data: String = (0..2_000)
        .map(|i| format!("e:s{i} e:p e:o{i} . "))
        .collect();
    let mut update = SparqlUpdateRequest::new(format!(
        "PREFIX e: <http://e/> INSERT DATA {{ GRAPH <{EX}g> {{ {data}}} }}"
    ));
    update.memory_limit = Some(1024);
    let pending = crate::StatementsRequest::new(vec![crate::StatementOp::Update(update)]);
    let read = |scope: ReadScope| {
        let request = crate::SparqlQueryRequest::new(
            format!("ASK {{ GRAPH <{EX}g> {{ ?s ?p ?o }} }}"),
            scope,
        );
        let prepared = store.prepare_query(&request).expect("prepared");
        store
            .run_query_pending(
                &pending,
                &prepared,
                &crate::CancellationToken::new(),
                std::io::sink(),
            )
            .expect_err("refused")
    };
    let full = read(ReadScope::All);
    assert!(
        matches!(
            &full,
            StoreError::SparqlEvaluation(nrese_sparql::QueryEvaluationError::MemoryLimit(_))
        ),
        "{full:?}"
    );
    let restricted = read(restricted().read);
    assert!(
        matches!(
            restricted,
            StoreError::MemoryLimitWithoutAmounts {
                limit: Some(1024),
                shared: false
            }
        ),
        "{restricted:?}"
    );
}
