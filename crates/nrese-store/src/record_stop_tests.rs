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
            memory_limit: None,
        };
        let latest = store.engine().snapshot();
        store.with_pending_record(latest, &request, &scope, &memory, cancel, |_, keeps| {
            Ok(keeps)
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
