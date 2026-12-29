//! Every read of the store takes a `ReadScope`, every write a `Requester` (the audit of
//! 2 October, §2.3): a restricted scope sees and changes its graphs only, whatever the
//! caller forgets, and the operations over the whole dataset refuse it. The rest of a read
//! (inferred statements, a session's pending changes, cancellation) comes with it in a
//! `ReadContext`.

use crate::support::Writes;
use std::sync::Arc;

use crate::support::in_memory_store_config;
use nrese_rdf::GraphName;
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    DatasetBackupFormat, DatasetRestoreRequest, GraphReadRequest, GraphResultFormat, GraphTarget,
    GraphWriteRequest, MutationCommand, MutationPipeline, ReadContext, ReadScope, Refusal,
    Requester, SparqlQueryRequest, SparqlUpdateRequest, StatementOp, StatementPattern,
    StatementsRequest, StoreService, TellRequest, WriteScope,
};

fn store() -> StoreService {
    let store = StoreService::new(in_memory_store_config()).unwrap();
    store
        .execute_update(&SparqlUpdateRequest::new(
            "INSERT DATA { <urn:a> <urn:p> 1 .
               GRAPH <urn:g:public> { <urn:b> <urn:p> 2 }
               GRAPH <urn:g:secret> { <urn:c> <urn:p> 3 } }",
        ))
        .unwrap();
    store
}

fn public() -> ReadScope {
    ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["urn:g:public".to_owned()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        ..GraphAccess::default()
    }))
}

#[test]
fn a_restricted_scope_reads_its_graphs_only() {
    let store = store();
    let scope = public();
    let quads = store
        .statements(
            &ReadContext::new(scope.clone()).infer(false),
            &StatementPattern::default(),
        )
        .unwrap();
    let graphs: Vec<GraphName> = quads.iter().map(|q| q.graph_name.clone()).collect();
    assert_eq!(quads.len(), 2, "{quads:?}");
    assert!(!graphs.iter().any(|g| g.to_string().contains("secret")));
    assert_eq!(
        store
            .count(
                &ReadContext::new(scope.clone()).infer(false),
                &StatementPattern::default()
            )
            .unwrap(),
        2
    );
    assert_eq!(
        store
            .count(
                &ReadContext::all().infer(false),
                &StatementPattern::default()
            )
            .unwrap(),
        3
    );
    let contexts: Vec<String> = store
        .contexts(&scope)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(contexts, ["<urn:g:public>"]);
    assert_eq!(store.graph_sizes(&scope).len(), 2);
    // A query: the dataset is restricted before anything is evaluated.
    let result = store
        .execute_query(&SparqlQueryRequest::new(
            "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }",
            scope.clone(),
        ))
        .unwrap();
    let text = String::from_utf8(result.payload).unwrap();
    assert!(text.contains("\"1\""), "{text}");
    // A graph the scope doesn't read doesn't exist for it.
    let read = |scope: &ReadScope| {
        store
            .execute_graph_read(
                &ReadContext::new(scope.clone()),
                &GraphReadRequest {
                    target: GraphTarget::NamedGraph("urn:g:secret".to_owned()),
                    format: GraphResultFormat::NTriples,
                },
            )
            .unwrap()
    };
    assert!(!read(&scope).exists);
    assert!(read(&ReadScope::All).exists);
}

#[test]
fn operations_over_the_whole_dataset_refuse_a_restricted_scope() {
    let store = store();
    let scope = public();
    assert!(store.autocomplete(&scope, "a", 5, true).is_err());
    assert!(store.autocomplete(&ReadScope::All, "a", 5, true).is_ok());
    assert!(
        store
            .export_dataset(&scope, DatasetBackupFormat::NQuads)
            .is_err()
    );
    assert!(store.classify(&scope).is_err());
    assert!(store.classify(&ReadScope::All).is_ok());
}

/// The objects of `<urn:x> <urn:p> ?o` as `read` sees them.
fn objects(store: &StoreService, read: &ReadContext<'_>) -> Vec<String> {
    let pattern = StatementPattern {
        subject: Some(nrese_rdf::NamedNode::new_unchecked("urn:x").into()),
        ..StatementPattern::default()
    };
    let mut objects: Vec<String> = store
        .statements(read, &pattern)
        .unwrap()
        .into_iter()
        .map(|quad| quad.object.to_string())
        .collect();
    objects.sort();
    objects
}

#[test]
fn reads_in_a_session_keep_its_data_until_the_session_or_the_store_changes() {
    let store = store();
    let sessions = store.sessions();
    let id = sessions.begin(None).unwrap();
    // A fresh value on every replay: a kept view shows the same one.
    let fresh = || {
        StatementOp::Update(SparqlUpdateRequest::new(
            "INSERT { <urn:x> <urn:p> ?u } WHERE { BIND(STRUUID() AS ?u) }",
        ))
    };
    assert!(sessions.add(&id, None, vec![fresh()]).unwrap());
    let pending = |session: Option<&str>| StatementsRequest {
        ops: sessions.pending(&id, None).unwrap(),
        session: session.map(str::to_owned),
    };
    let in_session = pending(Some(&id));
    let read = ReadContext::all().on(Some(&in_session));
    let first = objects(&store, &read);
    assert_eq!(first.len(), 1);
    assert_eq!(objects(&store, &read), first, "kept for the next read");
    // Without a session, every read replays the operations.
    let outside = pending(None);
    assert_ne!(
        objects(&store, &ReadContext::all().on(Some(&outside))),
        first
    );
    // Another reader's view is its own.
    let scoped = ReadContext::new(public()).on(Some(&in_session));
    assert_ne!(objects(&store, &scoped), first);
    // A commit by another client: the operations are replayed on the new data.
    store
        .execute_update(&SparqlUpdateRequest::new(
            "INSERT DATA { <urn:x> <urn:p> 0 }",
        ))
        .unwrap();
    let after_commit = objects(&store, &read);
    assert_eq!(after_commit.len(), 2, "{after_commit:?}");
    assert!(!after_commit.contains(&first[0]));
    // More operations: replayed too.
    assert!(sessions.add(&id, None, vec![fresh()]).unwrap());
    let longer = pending(Some(&id));
    assert_eq!(
        objects(&store, &ReadContext::all().on(Some(&longer))).len(),
        3
    );
}

#[test]
fn statements_are_written_as_they_are_read() {
    let store = store();
    let mut out = Vec::new();
    let written = store
        .write_statements(
            &ReadContext::new(public()).infer(false),
            &StatementPattern::default(),
            GraphResultFormat::NQuads,
            &mut out,
        )
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(written, 2);
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.contains("<urn:g:public>") && !text.contains("secret"));
    // Triples formats drop the graphs.
    let mut out = Vec::new();
    store
        .write_statements(
            &ReadContext::all().infer(false),
            &StatementPattern::default(),
            GraphResultFormat::NTriples,
            &mut out,
        )
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text.lines().count(), 3);
    assert!(!text.contains("urn:g:"), "{text}");
    // A cancelled read stops.
    let cancel = nrese_store::CancellationToken::new();
    cancel.cancel();
    assert!(
        store
            .write_statements(
                &ReadContext::all().cancelled_by(cancel),
                &StatementPattern::default(),
                GraphResultFormat::NQuads,
                std::io::sink(),
            )
            .is_err()
    );
}

/// Reads the public graphs, writes `urn:g:public` only.
fn public_writer() -> Requester {
    Requester::new(
        public(),
        WriteScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec!["urn:g:public".to_owned()],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        })),
    )
}

fn forbidden(
    result: Result<nrese_store::MutationCommitReport, nrese_store::MutationError>,
) -> bool {
    matches!(
        result,
        Err(nrese_store::MutationError::Store {
            source: nrese_store::StoreError::Forbidden(_),
            ..
        })
    )
}

#[test]
fn every_write_is_checked_against_its_requesters_scope() {
    let store = store();
    let writer = public_writer();
    let graph_write = |graph: &str| {
        MutationCommand::GraphWrite(GraphWriteRequest {
            target: GraphTarget::NamedGraph(graph.to_owned()),
            format: GraphResultFormat::NTriples,
            base_iri: None,
            payload: b"<urn:n> <urn:p> \"4\" .".to_vec().into(),
            replace: true,
        })
    };
    // Graph Store writes, deletes and TELL: the store checks them, whatever the handler did.
    assert!(forbidden(
        store.apply(&graph_write("urn:g:secret"), &writer)
    ));
    assert!(store.apply(&graph_write("urn:g:public"), &writer).is_ok());
    let delete = MutationCommand::GraphDelete(GraphTarget::DefaultGraph);
    // Refusals name what they refuse.
    let refusal = |result: Result<_, nrese_store::MutationError>| match result {
        Err(nrese_store::MutationError::Store {
            source: nrese_store::StoreError::Forbidden(refusal),
            ..
        }) => refusal,
        other => panic!("not refused: {other:?}"),
    };
    assert_eq!(
        refusal(store.apply(&delete, &writer)),
        Refusal::Write(GraphName::DefaultGraph)
    );
    let tell = MutationCommand::Tell(TellRequest {
        target: GraphTarget::NamedGraph("urn:g:secret".to_owned()),
        format: GraphResultFormat::NTriples,
        base_iri: None,
        payload: b"<urn:n> <urn:p> \"5\" .".to_vec(),
    });
    assert_eq!(
        refusal(store.apply(&tell, &writer)),
        Refusal::Write(GraphName::NamedNode(nrese_rdf::NamedNode::new_unchecked(
            "urn:g:secret"
        )))
    );
    // A write that would change nothing is refused all the same: it succeeding where a new
    // statement fails would tell what the graph holds (the review of 3 October 2026, A3).
    let existing = |command: fn(GraphWriteRequest) -> MutationCommand| {
        command(GraphWriteRequest {
            target: GraphTarget::NamedGraph("urn:g:secret".to_owned()),
            format: GraphResultFormat::NTriples,
            base_iri: None,
            payload: b"<urn:c> <urn:p> \"3\"^^<http://www.w3.org/2001/XMLSchema#integer> ."
                .to_vec()
                .into(),
            replace: false,
        })
    };
    assert!(forbidden(
        store.apply(&existing(MutationCommand::GraphWrite), &writer)
    ));
    let tell = MutationCommand::Tell(TellRequest {
        target: GraphTarget::NamedGraph("urn:g:secret".to_owned()),
        format: GraphResultFormat::NTriples,
        base_iri: None,
        payload: b"<urn:c> <urn:p> \"3\"^^<http://www.w3.org/2001/XMLSchema#integer> .".to_vec(),
    });
    assert!(forbidden(store.apply(&tell, &writer)));
    // Deleting a graph that is empty, or absent, likewise.
    let absent = MutationCommand::GraphDelete(GraphTarget::NamedGraph("urn:g:other".to_owned()));
    assert!(forbidden(store.apply(&absent, &writer)));
    // A restore changes every graph.
    let restore = MutationCommand::Restore(DatasetRestoreRequest {
        format: DatasetBackupFormat::NQuads,
        payload: Vec::new(),
    });
    assert_eq!(
        refusal(store.apply(&restore, &writer)),
        Refusal::WriteAll("a restore".to_owned())
    );
    // Updates: the WHERE clause reads the readable graphs; changes elsewhere are refused.
    let update = |text: &str| MutationCommand::Update(SparqlUpdateRequest::new(text));
    assert!(forbidden(store.apply(
        &update("INSERT DATA { GRAPH <urn:g:secret> { <urn:x> <urn:p> 6 } }"),
        &writer
    )));
    store
        .apply(
            &update(
                "INSERT { GRAPH <urn:g:public> { ?s <urn:copied> ?o } }
                 WHERE { GRAPH ?g { ?s <urn:p> ?o } }",
            ),
            &writer,
        )
        .unwrap();
    let copied = store
        .statements(
            &ReadContext::all().infer(false),
            &StatementPattern {
                predicate: Some(nrese_rdf::NamedNode::new_unchecked("urn:copied")),
                ..StatementPattern::default()
            },
        )
        .unwrap();
    // The public graph holds one statement since the graph write replaced it; the secret
    // graph's isn't read.
    assert_eq!(copied.len(), 1, "{copied:?}");
    // Statement operations: a removal matches in the readable graphs only, so removing
    // everything leaves the secret graph, and the default graph isn't writable.
    let remove_all =
        MutationCommand::Statements(StatementsRequest::new(vec![StatementOp::RemoveMatching(
            StatementPattern::default(),
        )]));
    assert!(forbidden(store.apply(&remove_all, &writer)));
    let remove_public =
        MutationCommand::Statements(StatementsRequest::new(vec![StatementOp::RemoveMatching(
            StatementPattern {
                contexts: vec![GraphName::NamedNode(nrese_rdf::NamedNode::new_unchecked(
                    "urn:g:public",
                ))],
                ..StatementPattern::default()
            },
        )]));
    store.apply(&remove_public, &writer).unwrap();
    assert_eq!(
        store
            .count(
                &ReadContext::all().infer(false),
                &StatementPattern::default()
            )
            .unwrap(),
        2,
        "the default and the secret graph's statements stay"
    );
}

/// `SERVICE` is a privilege of its own: a restricted requester calls other endpoints only
/// if its access says so, in queries and in updates' `WHERE` clauses alike.
#[test]
fn service_is_a_privilege_of_its_own() {
    let store = store();
    let restricted = |service: bool| {
        ReadScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                ..GraphPatterns::default()
            },
            service,
            ..GraphAccess::default()
        }))
    };
    let query = "SELECT * WHERE { SERVICE <http://elsewhere.example/sparql> { ?s ?p ?o } }";
    // No endpoint was asked: the request's fault, not another server's.
    let error = |scope: ReadScope| {
        let error = store
            .execute_query(&SparqlQueryRequest::new(query, scope))
            .expect_err("no endpoint is reachable here");
        assert!(error.is_request_error(), "{error}");
        error.to_string()
    };
    let refused = error(restricted(false));
    assert!(
        refused.contains("may not call other endpoints"),
        "{refused}"
    );
    // Granted: past the privilege (no federation is set up in this store).
    let granted = error(restricted(true));
    assert!(granted.contains("not enabled"), "{granted}");
    assert!(error(ReadScope::All).contains("not enabled"));
    let update = MutationCommand::Update(SparqlUpdateRequest::new(
        "INSERT { ?s ?p ?o } WHERE { SERVICE <http://elsewhere.example/sparql> { ?s ?p ?o } }",
    ));
    let requester = Requester::new(restricted(false), WriteScope::All);
    let refused = store
        .apply(&update, &requester)
        .expect_err("refused")
        .to_string();
    assert!(
        refused.contains("may not call other endpoints"),
        "{refused}"
    );
}

/// EXPLAIN and EXPLAIN ANALYZE tell a restricted reader nothing of the graphs it may not
/// read: two stores that differ only in a secret graph answer its plan and its run alike
/// (times aside). The planner's estimates, the order they choose and the operators' rows
/// read every graph, so a restricted reader gets no operators; a reader
/// of every graph still gets them all.
#[test]
fn explain_tells_a_restricted_reader_nothing_of_hidden_graphs() {
    let with_secret = |secret: usize| {
        let store = store();
        let quads: String = (0..secret)
            .map(|i| format!("<urn:s{i}> <urn:p> {i} . <urn:s{i}> <urn:q> <urn:o{i}> . "))
            .collect();
        store
            .execute_update(&SparqlUpdateRequest::new(format!(
                "INSERT DATA {{ GRAPH <urn:g:secret> {{ {quads} }} }}"
            )))
            .unwrap();
        store
    };
    let query = "SELECT * WHERE { GRAPH ?g { ?s <urn:p> ?v . ?s <urn:q> ?o } }";
    let explain = |store: &StoreService, scope: ReadScope| {
        let prepared = store
            .prepare_query(&SparqlQueryRequest::new(query, scope))
            .unwrap();
        let token = nrese_store::CancellationToken::new();
        let plan = store.plan_query(&prepared, &token).unwrap();
        store.clear_query_cache();
        let mut run = store.explain_query(&prepared, &token).unwrap();
        run.micros = 0;
        for step in &mut run.steps {
            step.micros = 0;
        }
        (plan, run)
    };
    let (small, large) = (with_secret(1), with_secret(2_000));
    assert_eq!(explain(&small, public()), explain(&large, public()));
    let (plan, run) = explain(&large, ReadScope::All);
    assert!(!plan.steps.is_empty() && !run.steps.is_empty());
}

/// Nor do the rewrites: eager aggregation is chosen by an estimate, and a restricted reader's
/// merged default graph is estimated over every graph. Hidden
/// prices make it pay in one store and not in the other; the answer, the plan and the run the
/// reader is told are the same.
#[test]
fn restricted_rewrites_tell_nothing_of_hidden_statistics() {
    let with_hidden_prices = |hidden: usize| {
        let mut config = in_memory_store_config();
        config.union_default_graph = true;
        let store = StoreService::new(config).unwrap();
        let visible: String = (0..10)
            .map(|i| {
                format!("<urn:product{i}> <urn:team> <urn:t> . <urn:offer{i}> <urn:product> <urn:product{i}> . ")
            })
            .collect();
        let secret: String = (0..hidden)
            .map(|i| format!("<urn:hidden{i}> <urn:price> {} . ", i + 2))
            .collect();
        store
            .execute_update(&SparqlUpdateRequest::new(format!(
                "INSERT DATA {{ {visible} <urn:visible-price> <urn:price> 1 .
                   GRAPH <urn:g:public> {{ <urn:marker> <urn:present> 1 }}
                   GRAPH <urn:g:secret> {{ <urn:hidden-marker> <urn:present> 1 . {secret} }} }}"
            )))
            .unwrap();
        store
    };
    let query = "SELECT ?team (SUM(?price) AS ?total) WHERE { ?product <urn:team> ?team .
                 ?offer <urn:product> ?product . ?x <urn:price> ?price } GROUP BY ?team";
    let observe = |store: &StoreService| {
        let request = SparqlQueryRequest::new(query, public());
        let payload = store.execute_query(&request).unwrap().payload;
        let prepared = store.prepare_query(&request).unwrap();
        let token = nrese_store::CancellationToken::new();
        let plan = store.plan_query(&prepared, &token).unwrap();
        store.clear_query_cache();
        let run = store.explain_query(&prepared, &token).unwrap();
        (payload, plan.rewrites, run.rewrites)
    };
    assert_eq!(
        observe(&with_hidden_prices(0)),
        observe(&with_hidden_prices(20))
    );
}

/// Nor does a memory refusal, at any entry point that reads: a scan or a view sized by a
/// graph the requester may not read runs out of the query memory, and the refusal it is told
/// keeps its kind and limit, not the bytes held and asked for; a view's keeps its kind alone.
/// A requester of every graph is
/// told the bytes where it is refused (it makes no view). One row per entry point of the
/// boundary (`EntryPoint`, `ReadScope::told`), chosen by a match over them, so that a new one
/// without a row doesn't compile. The rows: an EXPLAIN's, a run's and an update's WHERE;
/// PR #39: a run with operations pending, and the
/// Graph Store's and RDF4J's reads; PR #45: EXPLAIN without running, and each
/// row's kind and limit; PR #50: an update's WHERE reads a supported reader's
/// view, refused while it is made.
/// By default it scans secret graphs of 10,000 and 20,000 statements and checks the live
/// channel at 2 MiB with 20,000 against 200,000; with `NRESE_CHECK_TIER=nightly` it scans
/// 100,000 and 200,000 and checks it at 4 MiB with 20,000 against 400,000.
#[test]
fn memory_refusals_tell_a_restricted_requester_nothing_of_hidden_sizes() {
    use nrese_reasoner::rulesets::Ruleset;
    use nrese_sparql::QueryEvaluationError;
    use nrese_store::{EntryPoint, StoreError, StoreResult};
    let query = "SELECT * WHERE { GRAPH ?g { ?s <urn:p> ?o } }";
    let prepare = |pipeline: &MutationPipeline, scope: &ReadScope| {
        pipeline
            .store()
            .prepare_query(&SparqlQueryRequest::new(query, scope.clone()))
            .unwrap()
    };
    let token = nrese_store::CancellationToken::new;
    let run = |pipeline: &MutationPipeline, scope: &ReadScope| {
        let prepared = prepare(pipeline, scope);
        pipeline
            .store()
            .run_query(&prepared, &token(), std::io::sink())
            .map(|_| ())
    };
    let pending_run = |pipeline: &MutationPipeline, scope: &ReadScope| {
        let prepared = prepare(pipeline, scope);
        let add = StatementOp::Add {
            data: nrese_store::RdfPayload {
                payload: b"<urn:pending> <urn:p> \"2\" .".to_vec().into(),
                format: GraphResultFormat::NTriples,
                base_iri: None,
            },
            contexts: Vec::new(),
        };
        let pending = StatementsRequest::new(vec![add]);
        pipeline
            .store()
            .run_query_pending(&pending, &prepared, &token(), std::io::sink())
            .map(|_| ())
    };
    let explain = |pipeline: &MutationPipeline, scope: &ReadScope| {
        let prepared = prepare(pipeline, scope);
        pipeline
            .store()
            .explain_query(&prepared, &token())
            .map(|_| ())
    };
    let plan = |pipeline: &MutationPipeline, scope: &ReadScope| {
        let prepared = prepare(pipeline, scope);
        pipeline.store().plan_query(&prepared, &token()).map(|_| ())
    };
    // A reader of what its graphs support asks for a statement they derive: its WHERE reads
    // its view of them, which the secret graph sizes (PR #50). Another copies
    // what it scans.
    let update_where = |pipeline: &MutationPipeline, scope: &ReadScope| {
        let scan = "INSERT { GRAPH <urn:g:public> { ?s <urn:copy> ?o } }
                    WHERE { GRAPH ?g { ?s <urn:p> ?o } }";
        let derived = "INSERT { GRAPH <urn:g:public> { <urn:visible> <urn:marked> true } }
                       WHERE { <urn:visible> <urn:q> <urn:o> }";
        let (requester, update) = match scope {
            ReadScope::All => (Requester::all(), scan),
            ReadScope::Graphs(access) => (
                Requester::new(scope.clone(), public_writer().write),
                if access.inferred_by_support {
                    derived
                } else {
                    scan
                },
            ),
        };
        let update = SparqlUpdateRequest::new(update);
        let ticket = nrese_store::MutationTicket::new();
        match pipeline.apply(MutationCommand::Update(update), &requester, &ticket) {
            Ok(_) => Ok(()),
            Err(nrese_store::MutationError::Store { source, .. }) => Err(source),
            Err(other) => panic!("a store error, not {other}"),
        }
    };
    let public_graph = || GraphTarget::NamedGraph("urn:g:public".to_owned());
    let graph_read = |pipeline: &MutationPipeline, scope: &ReadScope| {
        let request = GraphReadRequest {
            target: public_graph(),
            format: GraphResultFormat::NTriples,
        };
        pipeline
            .store()
            .execute_graph_read(&ReadContext::new(scope.clone()), &request)
            .map(|_| ())
    };
    let graph_exists = |pipeline: &MutationPipeline, scope: &ReadScope| {
        pipeline
            .store()
            .graph_exists(&ReadContext::new(scope.clone()), &public_graph())
            .map(|_| ())
    };
    let statements = |pipeline: &MutationPipeline, scope: &ReadScope| {
        pipeline
            .store()
            .write_statements(
                &ReadContext::new(scope.clone()),
                &StatementPattern::default(),
                GraphResultFormat::NQuads,
                std::io::sink(),
            )
            .map(|_| ())
    };
    let size = |pipeline: &MutationPipeline, scope: &ReadScope| {
        pipeline
            .store()
            .count(
                &ReadContext::new(scope.clone()),
                &StatementPattern::default(),
            )
            .map(|_| ())
    };
    // Two stores each that differ only in how many statements the secret graph holds, with
    // `memory` bytes of query memory.
    let store_with = |memory: usize, hidden: usize, public: &str| {
        let mut config = in_memory_store_config();
        config.process_memory_bytes = nrese_store::ProcessMemory::Bytes(0);
        config.total_query_memory_bytes = memory;
        let pipeline = MutationPipeline::new(
            Arc::new(StoreService::new(config).unwrap()),
            Arc::new(nrese_reasoner::ReasonerService::new(
                nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Disabled),
            )),
        );
        let secret: String = (0..hidden)
            .map(|i| format!("<urn:hidden{i}> <urn:p> {i} . "))
            .collect();
        // Loaded past the pipeline: a write's pending changes draw on the same 64 KiB
        // (D16-039), and the data is the refusals', not what this tests.
        crate::support::load_past_the_pipeline(
            pipeline.store(),
            &format!("<urn:g:public> {{ {public} }} <urn:g:secret> {{ {secret} }}"),
        );
        pipeline
    };
    let store = |hidden: usize, public: &str| store_with(64 << 10, hidden, public);
    // Scanned: a query of `?s <urn:p> ?o` in every graph reads the secret graph's. Both sizes
    // are well past the 64 KiB (three ids of 8 bytes a statement).
    let nightly = crate::support::nightly();
    let scanned = if nightly {
        [100_000, 200_000]
    } else {
        [10_000, 20_000]
    };
    let scans = scanned.map(|hidden| store(hidden, "<urn:visible> <urn:p> 1"));
    // Viewed: the rules derive `?s <urn:q> ?o` from each with the public graph's
    // `<urn:p> rdfs:subPropertyOf <urn:q>`, and a view of what the public graph supports hides
    // them.
    let views = [2_000, 4_000].map(|hidden| {
        let pipeline = store(
            hidden,
            "<urn:visible> <urn:p> <urn:o> .
             <urn:p> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <urn:q>",
        );
        pipeline.store().rematerialise(Ruleset::Owl2Rl).unwrap();
        pipeline
            .store()
            .use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
        pipeline
    });
    let supported = ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["urn:g:public".to_owned()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }));
    // A refusal's kind and limit (`None`: none told), told with its bytes or without.
    let kind_and_limit = |error: &StoreError| match error {
        StoreError::MemoryLimitWithoutAmounts { limit, shared } => Some((*shared, *limit)),
        StoreError::SparqlEvaluation(QueryEvaluationError::MemoryLimit(exceeded))
        | StoreError::SparqlUpdate(nrese_sparql::UpdateError::Evaluation(
            QueryEvaluationError::MemoryLimit(exceeded),
        )) => Some((exceeded.shared, Some(exceeded.limit))),
        _ => None,
    };
    // The server's query memory (no request here has a limit of its own): 64 KiB. A view's
    // refusal is told its kind alone: which budget refused it, and so its limit, may depend
    // on the graphs the reader can't read
    // (`a_reader_of_some_graphs_is_told_the_same_whichever_budget_refused_its_view`).
    let server_memory = Some((true, Some(64 << 10)));
    let server_class = Some((true, None));
    // What the secret graph sizes in a row: the scan of a reader of the public graphs, or the
    // view of one that sees the inferred statements they support (`inferred = "supported"`),
    // which a reader of every graph doesn't make. An update's WHERE has both.
    #[derive(Debug)]
    enum By {
        Scan,
        View,
    }
    type Entry<'a> = &'a dyn Fn(&MutationPipeline, &ReadScope) -> StoreResult<()>;
    let mut told = Vec::new();
    for &entry in EntryPoint::ALL {
        let (bys, read): (&[By], Entry<'_>) = match entry {
            // A view row each as well: a scan's refusal no longer tells the hidden size to
            // anyone (D16-039), so only a view's still would, if this entry point told it.
            EntryPoint::Run => (&[By::Scan, By::View], &run),
            EntryPoint::RunPending => (&[By::Scan, By::View], &pending_run),
            EntryPoint::Explain => (&[By::Scan, By::View], &explain),
            EntryPoint::Plan => (&[By::View], &plan),
            EntryPoint::UpdateWhere => (&[By::Scan, By::View], &update_where),
            EntryPoint::GraphRead => (&[By::View], &graph_read),
            EntryPoint::GraphExists => (&[By::View], &graph_exists),
            EntryPoint::Statements => (&[By::View], &statements),
            EntryPoint::Size => (&[By::View], &size),
        };
        for by in bys {
            let (stores, restricted, told_as) = match by {
                By::Scan => (&scans, public(), server_memory),
                By::View => (&views, supported.clone(), server_class),
            };
            let refused = |scope: &ReadScope| {
                stores
                    .each_ref()
                    .map(|pipeline| match read(pipeline, scope) {
                        Err(error) => {
                            assert_eq!(
                                kind_and_limit(&error),
                                told_as,
                                "{entry:?} by {by:?}: {error}"
                            );
                            error
                        }
                        Ok(()) => panic!("{entry:?} by {by:?}: not refused"),
                    })
            };
            // Told alike in every field, the bytes held and asked for included.
            let [small, large] = refused(&restricted);
            if format!("{small:?}") != format!("{large:?}") {
                told.push(format!("{entry:?} by {by:?}: {small:?} against {large:?}"));
            }
            if matches!(by, By::Scan) {
                // A reader of every graph is refused there too, with the server's limit.
                refused(&ReadScope::All);
            }
        }
    }
    assert!(told.is_empty(), "told the hidden sizes: {told:#?}");
    // The channel is live: a reader of every graph tells two such stores apart, so that the
    // rows above telling a restricted requester nothing mean something. A scan's columns are
    // charged before they grow, so they are refused at their first growth past the limit, with
    // the same amounts whatever the secret graph holds (D16-039: before, the whole table was
    // charged at once, and the amounts asked for told its size). An answer from one store
    // against a refusal from the other still tells it, under a limit between what the two
    // scans need: 20,000 secret rows of three ids fit 4 MiB, 400,000 (9.6 MB) don't; at half
    // the limit, 20,000 fit 2 MiB and 200,000 (4.8 MB) don't. The smaller store is 20,000
    // either way, past the 16,384 rows a capped scan would refuse at.
    let (between, sizes) = if nightly {
        (4 << 20, [20_000, 400_000])
    } else {
        (2 << 20, [20_000, 200_000])
    };
    let [fits, outgrows] =
        sizes.map(|hidden| store_with(between, hidden, "<urn:visible> <urn:p> 1"));
    assert_eq!(
        run(&fits, &ReadScope::All).map_err(|e| e.to_string()),
        Ok(()),
        "every graph: the smaller store answers"
    );
    let refusal = run(&outgrows, &ReadScope::All).expect_err("every graph: the larger is refused");
    assert_eq!(
        kind_and_limit(&refusal),
        Some((true, Some(between))),
        "every graph: the larger is refused by the server's limit: {refusal}"
    );
}

/// A store whose public graph says `<urn:p> rdfs:subPropertyOf <urn:q>` and holds one `<urn:p>`
/// statement, and whose secret graph holds `hidden` more, from which the rules derive
/// `<urn:q>` statements; `pool` bytes of memory for all queries together (0: no such budget),
/// and no process limit. Loaded past the pipeline (a write's pending changes draw on the shared
/// budget too, D16-039), its inferences made and the rules registered.
fn store_with_hidden(hidden: usize, pool: usize) -> StoreService {
    use nrese_reasoner::rulesets::Ruleset;
    let mut config = in_memory_store_config();
    config.process_memory_bytes = nrese_store::ProcessMemory::Bytes(0);
    config.total_query_memory_bytes = pool;
    let store = StoreService::new(config).unwrap();
    let secret: String = (0..hidden)
        .map(|i| format!("<urn:hidden{i}> <urn:p> {i} . "))
        .collect();
    crate::support::load_past_the_pipeline(
        &store,
        &format!(
            "<urn:g:public> {{ <urn:visible> <urn:p> <urn:o> .
               <urn:p> <http://www.w3.org/2000/01/rdf-schema#subPropertyOf> <urn:q> }}
             <urn:g:secret> {{ {secret} }}"
        ),
    );
    store.rematerialise(Ruleset::Owl2Rl).unwrap();
    store.use_reasoning_rules(Some(Ruleset::Owl2Rl.into()));
    store
}

/// `query` read in `scope` from `store`, with `limit` bytes of query memory of its own (`None`:
/// none).
fn read_within(
    store: &StoreService,
    scope: &ReadScope,
    query: &str,
    limit: Option<usize>,
) -> nrese_store::StoreResult<()> {
    let mut request = SparqlQueryRequest::new(query, scope.clone());
    request.memory_limit = limit;
    let prepared = store.prepare_query(&request).unwrap();
    store.run_query(
        &prepared,
        &nrese_store::CancellationToken::new(),
        std::io::sink(),
    )
}

/// A reader of the public graph who sees the inferred statements its graphs support: its read
/// makes its view, built from the support sets of every graph.
fn supported_reader() -> ReadScope {
    ReadScope::Graphs(Arc::new(GraphAccess {
        patterns: GraphPatterns {
            prefixes: vec!["urn:g:public".to_owned()],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    }))
}

/// What a refusal tells its reader: whether it is the server's (503), whether it is for memory,
/// and its text.
fn told_of(refused: &nrese_store::StoreError) -> (bool, bool, String) {
    (
        refused.is_server_memory_limit(),
        refused.is_memory_limit(),
        refused.to_string(),
    )
}

/// What a reader of some graphs is told of its view refused for memory (docs/ops/http-api.md,
/// 503): the server's query memory is in use, and nothing more.
fn the_class_only() -> (bool, bool, String) {
    let text = "the server's query memory is in use \
                (what the query held and asked for is not reported to a reader of some graphs)";
    (true, true, text.to_owned())
}

/// A reader of some graphs whose view is refused for memory is told only that the server's query
/// memory is in use (docs/ops/http-api.md, 503): no limit and no amount ([`the_class_only`]). The
/// view is built from every graph, so which budget refused it, and that budget's limit, may
/// depend on graphs the reader can't read. Here the reader's own limit is 1 byte, past which
/// any view's first charge goes: refused on any host. A reader of every graph makes no view:
/// its own query, past the same limit, is told as before, with its limit and amounts.
#[test]
fn a_view_refused_for_memory_tells_a_reader_of_some_graphs_the_class_only() {
    use nrese_sparql::QueryEvaluationError;
    use nrese_store::StoreError;
    let store = store_with_hidden(1, 0);
    let refused = read_within(&store, &supported_reader(), "ASK { ?s ?p ?o }", Some(1))
        .expect_err("past its limit");
    assert_eq!(
        told_of(&refused),
        the_class_only(),
        "the reader of some graphs is told the class only"
    );
    let every = "SELECT ?s ?o WHERE { GRAPH ?g { ?s ?p ?o } } ORDER BY ?o";
    let refused = read_within(&store, &ReadScope::All, every, Some(1)).expect_err("past its limit");
    match &refused {
        StoreError::SparqlEvaluation(QueryEvaluationError::MemoryLimit(exceeded)) => {
            assert_eq!((exceeded.shared, exceeded.limit), (false, 1), "{refused}")
        }
        other => panic!("every graph: refused for its own memory, not {other:?}"),
    }
    assert!(
        refused.is_memory_limit()
            && !refused.is_server_memory_limit()
            && refused.to_string().contains("MiB in use"),
        "every graph: told as before: {refused}"
    );
    // A reader of some graphs who sees no inferred statement makes no view: its own query, past
    // its own limit, is still the request's to change, told its limit.
    let refused = read_within(&store, &public(), every, Some(1)).expect_err("past its limit");
    assert!(
        refused.is_memory_limit()
            && !refused.is_server_memory_limit()
            && refused
                .to_string()
                .contains("query memory budget exceeded: limit"),
        "no view: {refused}"
    );
}

/// The same, end to end: a reader of some graphs is told the same status and body whichever
/// budget refused its view, its own query memory or the memory all queries share, and whatever
/// the graphs it can't read hold. Each budget is 64 KiB, far below what these views need
/// (`memory_refusals_tell_a_restricted_requester_nothing_of_hidden_sizes` relies on it too), so
/// each refuses on any host. Before, the reader was told 413 with the query's limit by the one
/// and 503 with the shared budget's by the other.
#[test]
fn a_reader_of_some_graphs_is_told_the_same_whichever_budget_refused_its_view() {
    let budget = 64 << 10;
    let ask = "ASK { ?s ?p ?o }";
    let refusals = [
        ("its own limit", store_with_hidden(2_000, 0), Some(budget)),
        ("the shared budget", store_with_hidden(2_000, budget), None),
        (
            "the shared budget, more hidden",
            store_with_hidden(4_000, budget),
            None,
        ),
    ]
    .map(|(by, store, limit)| {
        let refused = read_within(&store, &supported_reader(), ask, limit)
            .err()
            .unwrap_or_else(|| panic!("{by}: not refused"));
        (by, told_of(&refused))
    });
    let class = the_class_only();
    let differ: Vec<_> = refusals.iter().filter(|(_, told)| *told != class).collect();
    assert!(differ.is_empty(), "told apart from {class:?}: {differ:#?}");
}

/// Spec (`ReadScope::told`): a reader of some graphs refused for memory is told the limit
/// that what was refused is configured with, whichever read it was made for.
///
/// - Input: pending changes only the read replays. An update whose `WHERE` scans past 64 KiB,
///   with that limit of its own, for a query with 128 KiB; the same without one; and
///   statements to add past a pool of 64 KiB, for a query without a limit and for a read of
///   the statements.
/// - Expected: the update's own 64 KiB; the query's 128 KiB; the pool's 64 KiB, as shared.
#[test]
fn a_refused_pending_change_tells_a_reader_of_some_graphs_the_limit_it_ran_under() {
    const KIB: usize = 1 << 10;
    let told = |read: nrese_store::StoreResult<()>| match read {
        Err(nrese_store::StoreError::MemoryLimitWithoutAmounts { limit, shared }) => {
            (limit, shared)
        }
        other => panic!("refused without its amounts, not {other:?}"),
    };
    let query = |store: &StoreService, op: StatementOp, limit: Option<usize>| {
        let mut request = SparqlQueryRequest::new("ASK { ?s ?p ?o }", public());
        request.memory_limit = limit;
        let prepared = store.prepare_query(&request).unwrap();
        let token = nrese_store::CancellationToken::new();
        let pending = StatementsRequest::new(vec![op]);
        store
            .run_query_pending(&pending, &prepared, &token, std::io::sink())
            .map(|_| ())
    };
    let update = |limit| {
        let mut update = SparqlUpdateRequest::new(
            "INSERT { GRAPH <urn:g:public> { ?s <urn:copy> ?o } }
             WHERE { GRAPH ?g { ?s <urn:p> ?o } }",
        );
        update.memory_limit = limit;
        StatementOp::Update(update)
    };
    let store = store_with_hidden(10_000, 0);
    let within = Some(128 * KIB);
    let own = query(&store, update(Some(64 * KIB)), within);
    assert_eq!(told(own), (Some(64 * KIB), false), "its own limit");
    let of_the_query = query(&store, update(None), within);
    assert_eq!(told(of_the_query), (within, false), "the query's limit");

    let store = store_with_hidden(1, 64 * KIB);
    let add = || {
        let statements = (0..5_000).map(|i| format!("<urn:s{i}> <urn:p> <urn:o{i}> .\n"));
        StatementOp::Add {
            data: nrese_store::RdfPayload {
                payload: statements.collect::<String>().into_bytes().into(),
                format: GraphResultFormat::NTriples,
                base_iri: None,
            },
            contexts: vec![GraphName::NamedNode(nrese_rdf::NamedNode::new_unchecked(
                "urn:g:public",
            ))],
        }
    };
    let pool = (Some(64 * KIB), true);
    assert_eq!(told(query(&store, add(), None)), pool, "a query, the pool");
    let pending = StatementsRequest::new(vec![add()]);
    let read = store.write_statements(
        &ReadContext::new(public()).on(Some(&pending)),
        &StatementPattern::default(),
        GraphResultFormat::NQuads,
        std::io::sink(),
    );
    assert_eq!(told(read.map(|_| ())), pool, "the statements, the pool");
}

/// A dataset's view (`inference-scope=dataset`) refused for memory is told by who reads it, not
/// by the graphs the query selects: a reader of every graph is told as before, 413 with its
/// limit, and a reader of some graphs the class only, as of its own view. The selector is the
/// query's, the restriction the reader's.
#[test]
fn a_dataset_scoped_view_refused_for_memory_is_told_as_its_reader_is() {
    use nrese_sparql::QueryEvaluationError;
    use nrese_store::StoreError;
    let store = store_with_hidden(1, 0);
    let read = |scope: &ReadScope| {
        let mut request =
            SparqlQueryRequest::new("ASK FROM <urn:g:public> { ?s ?p ?o }", scope.clone());
        request.inference_scope_dataset = true;
        request.memory_limit = Some(1);
        let prepared = store.prepare_query(&request).unwrap();
        store
            .run_query(
                &prepared,
                &nrese_store::CancellationToken::new(),
                std::io::sink(),
            )
            .expect_err("past its limit")
    };
    let refused = read(&ReadScope::All);
    match &refused {
        StoreError::SparqlEvaluation(QueryEvaluationError::MemoryLimit(exceeded)) => {
            assert_eq!((exceeded.shared, exceeded.limit), (false, 1), "{refused}")
        }
        other => panic!("every graph: refused for its own memory, not {other:?}"),
    }
    assert!(
        refused.is_memory_limit() && !refused.is_server_memory_limit(),
        "every graph, a dataset's view: told as before, 413: {refused}"
    );
    assert_eq!(
        told_of(&read(&supported_reader())),
        the_class_only(),
        "a reader of some graphs, a dataset's view: the class only"
    );
}
