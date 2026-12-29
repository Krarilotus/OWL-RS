//! Spec: a reading request whose stop fires while it checks whether its pending operations keep
//! their base's record ends stopped, and leaves nothing of that check: the session's next read of
//! the same operations, never stopped, takes the record as a read that was never stopped does.

use std::sync::Arc;

use nrese_engine::ReadModel;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{CancellationToken, QueryEvaluationError};

use crate::dl::bounds::seam::{self, Point};
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, ReadScope, Requester, SparqlUpdateRequest,
    StatementOp, StatementsRequest, StoreService,
};

const PREFIXES: &str = "PREFIX : <urn:case:> PREFIX owl: <http://www.w3.org/2002/07/owl#> ";

#[test]
fn after_a_read_stopped_in_its_record_check_the_sessions_next_read_takes_the_record() {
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
    let text = format!("{PREFIXES}ASK {{ :fido a :Pet }}");
    let prepared = (store.prepare_query(&crate::SparqlQueryRequest::all(text))).unwrap();
    let pending = |id: &str| StatementsRequest {
        ops: store.sessions().pending(id, None).unwrap(),
        session: Some(id.to_owned()),
    };
    let read = |id: &str, cancel: &CancellationToken| {
        store.run_query_pending(&pending(id), &prepared, cancel, Vec::new())
    };
    // Whether the session's state, kept by a read, takes its base's record.
    let takes = |id: &str| {
        let (latest, scope) = (store.engine().snapshot(), ReadScope::of(None));
        let (memory, cancel) = (nrese_exec::Envelope::unlimited(), CancellationToken::new());
        let base = latest.clone();
        store.with_pending(
            latest,
            &pending(id),
            &scope,
            &memory,
            &cancel,
            |(snapshot, _)| {
                let at = crate::dl::query::Revision::Pending {
                    base: &base,
                    snapshot,
                    deletes: false,
                    cancel: &cancel,
                    facts: None,
                    memory: None,
                };
                Ok(crate::dl::query::PendingAnswers::plain(&store, at))
            },
        )
    };
    let never_stopped = open();
    read(&never_stopped, &CancellationToken::new()).unwrap();
    assert!(
        takes(&never_stopped).unwrap(),
        "setup: a read never stopped takes the record"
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
    if let Err(next) = read(&id, &CancellationToken::new()) {
        wrong.push(format!("the session's next read ended {next:?}"));
    }
    match takes(&id) {
        Ok(true) => {}
        next => wrong.push(format!(
            "the session's next read takes the record: {next:?}"
        )),
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: whether pending changes keep their base's record matters to a status under `owl2-dl`
/// alone, so a read inside a transaction asks it there and under no other mode; not for a
/// reader of some graphs, who is told no such status; not for a read of the asserted statements,
/// which has none; and not beside an equality, where the ontology alone decides that status.
#[test]
fn only_a_read_told_a_status_under_owl2_dl_asks_whether_its_changes_keep_the_record() {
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
        (ReasoningMode::Owl2Dl, ReadScope::All, "", true),
        (ReasoningMode::Owl2Rl, ReadScope::All, "", true),
        (ReasoningMode::Owl2Dl, some, "", true),
        (ReasoningMode::Owl2Dl, ReadScope::All, "", false),
        (
            ReasoningMode::Owl2Dl,
            ReadScope::All,
            ":a owl:sameAs :b .",
            true,
        ),
    ];
    let asked = reads.map(|(mode, scope, beside, inferences)| {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(mode));
        let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        let update = |text: &str| SparqlUpdateRequest::new(format!("{PREFIXES}{text}"));
        pipeline
            .apply(
                MutationCommand::Update(update(&format!(
                    "INSERT DATA {{ :rex a :Pet . {beside} }}"
                ))),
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
        let mut request = crate::SparqlQueryRequest::new(text, scope);
        request.read_model = Some(match inferences {
            true => ReadModel::Materialised,
            false => ReadModel::Asserted,
        });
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
        [true, false, false, false, false],
        "under owl2-dl, under owl2-rl, under owl2-dl for a reader of some graphs, without \
         inferences and beside an equality"
    );
}
