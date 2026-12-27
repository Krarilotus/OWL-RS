//! Spec: a reading request whose stop fires while it checks whether its pending operations keep
//! their base's record ends stopped, and leaves its session nothing of that check: the
//! session's next read of the same operations, never stopped, takes the record as a read that
//! was never stopped does.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{CancellationToken, QueryEvaluationError};

use crate::dl::bounds::seam::{self, Point};
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, ReadScope, Requester, SparqlUpdateRequest,
    StatementOp, StatementsRequest, StoreService,
};

const PREFIXES: &str = "PREFIX : <urn:case:> PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

#[test]
fn a_read_stopped_in_its_record_check_keeps_nothing_for_its_session() {
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let base = format!("{PREFIXES}INSERT DATA {{ :Pet a owl:Class . :rex a :Pet . }}");
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(base)),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .unwrap();
    let open = || {
        let id = store.sessions().begin(None).unwrap();
        let op = format!("{PREFIXES}INSERT DATA {{ :fido a :Pet . }}");
        let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(op))];
        assert!(store.sessions().add(&id, None, ops).unwrap());
        id
    };
    let scope = ReadScope::of(None);
    let memory = nrese_exec::Envelope::unlimited();
    let read = |id: &str, cancel: &CancellationToken| {
        let request = StatementsRequest {
            ops: store.sessions().pending(id, None).unwrap(),
            session: Some(id.to_owned()),
        };
        let latest = store.engine().snapshot();
        store.with_pending(latest, &request, &scope, &memory, cancel, |view| {
            Ok(crate::dl::query::PendingAnswers::plain(view))
        })
    };
    assert!(
        read(&open(), &CancellationToken::new()).unwrap(),
        "setup: a read never stopped keeps the record"
    );

    let id = open();
    let cancel = CancellationToken::new();
    let fired = cancel.clone();
    seam::set(&store.dl().bounds, Point::Record, move || fired.cancel());
    let mut wrong = Vec::new();
    match read(&id, &cancel) {
        Err(crate::StoreError::SparqlEvaluation(QueryEvaluationError::Cancelled)) => {}
        stopped => wrong.push(format!("the stopped read ended {stopped:?}")),
    }
    match read(&id, &CancellationToken::new()) {
        Ok(true) => {}
        next => wrong.push(format!("the session's next read: {next:?}")),
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: whether pending changes keep their base's record matters to a status under `owl2-dl`
/// alone, so a read inside a transaction asks it there and under no other mode; and not for a
/// reader of some graphs, who is told no such status and would learn from the time it takes
/// what a graph it can't read says.
#[test]
fn only_a_read_under_owl2_dl_asks_whether_its_changes_keep_the_record() {
    let some = ReadScope::Graphs(Arc::new(nrese_sparql::GraphAccess {
        patterns: nrese_sparql::GraphPatterns {
            default_graph: true,
            ..nrese_sparql::GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..nrese_sparql::GraphAccess::default()
    }));
    let reads = [
        (ReasoningMode::Owl2Dl, ReadScope::All),
        (ReasoningMode::Owl2Rl, ReadScope::All),
        (ReasoningMode::Owl2Dl, some),
    ];
    let asked = reads.map(|(mode, scope)| {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
        let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        let update = |text: &str| SparqlUpdateRequest::new(format!("{PREFIXES}{text}"));
        pipeline
            .apply(
                MutationCommand::Update(update("INSERT DATA { :rex a :Pet . }")),
                &Requester::all(),
                &MutationTicket::new(),
            )
            .unwrap();
        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&asked);
        seam::set(&store.dl().bounds, Point::Record, move || {
            seen.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        let text = format!("{PREFIXES}ASK {{ :fido a :Pet }}");
        let request = crate::SparqlQueryRequest::new(text, scope);
        let prepared = store.prepare_query(&request).unwrap();
        let ops = vec![StatementOp::Update(update(
            "INSERT DATA { :fido a :Pet . }",
        ))];
        let mut out = Vec::new();
        store
            .run_query_pending(
                &StatementsRequest::new(ops),
                &prepared,
                &CancellationToken::new(),
                &mut out,
            )
            .unwrap();
        assert!(!out.is_empty(), "{mode:?}: no answer");
        // An unfired hook would fire for a later store at this one's place.
        seam::set(&store.dl().bounds, Point::Record, || {});
        asked.load(std::sync::atomic::Ordering::SeqCst)
    });
    assert_eq!(
        asked,
        [true, false, false],
        "under owl2-dl, under owl2-rl, under owl2-dl for a reader of some graphs"
    );
}
