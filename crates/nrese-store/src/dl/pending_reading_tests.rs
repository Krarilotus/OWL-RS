//! What a transaction's reads ask of the whole ontology of its pending state: once for each
//! state, however many reads ask, and told as the first is.

use super::cancellation_tests::{MARK_PREFIXES, OFF_ROUTE, commit};
use super::*;
use crate::{SparqlUpdateRequest, StatementOp, StatementsRequest};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use std::cell::Cell;

thread_local! {
    /// How often this thread read a whole ontology ([`read_ontology`]).
    pub(super) static ONTOLOGY_READS: Cell<usize> = const { Cell::new(0) };
}

/// A store under `owl2-dl` with [`OFF_ROUTE`] and `data` committed, and a transaction open on it.
struct Open {
    store: Arc<StoreService>,
    session: String,
}

impl Open {
    fn on(data: &str) -> Self {
        let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
        let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        commit(&pipeline, &format!("INSERT DATA {{ {OFF_ROUTE}{data} }}"));
        let session = store.sessions().begin(None).unwrap();
        Self { store, session }
    }

    /// Adds the insertion of `data` to the transaction.
    fn insert(&self, data: &str) {
        let update = format!("{MARK_PREFIXES}INSERT DATA {{ {data} }}");
        let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(update))];
        assert!(self.store.sessions().add(&self.session, None, ops).unwrap());
    }

    /// The reasons a read of `query` inside the transaction is told, and the whole ontologies
    /// read for it.
    fn read(&self, query: &str) -> (Vec<String>, usize) {
        let request = crate::SparqlQueryRequest::all(format!("{MARK_PREFIXES}{query}"));
        let prepared = self.store.prepare_query(&request).unwrap();
        let pending = StatementsRequest {
            ops: self.store.sessions().pending(&self.session, None).unwrap(),
            session: Some(self.session.clone()),
        };
        ONTOLOGY_READS.set(0);
        let (mut told, cancel) = (None, CancellationToken::new());
        let out = Vec::<u8>::new();
        let read = |status: Option<crate::Claim>, _| {
            told = status;
            None
        };
        (self.store)
            .run_query_pending_reporting(&pending, &prepared, &cancel, out, read)
            .unwrap();
        let reasons = told.expect("a status").reasons.clone();
        let texts = reasons.into_iter().map(|r| r.text).collect();
        (texts, ONTOLOGY_READS.get())
    }
}

/// Of what no key reaches: the individual is named in the data.
const NAMED: &str = "ASK { :tib a :Pet }";
/// Of an individual the data doesn't name.
const UNNAMED: &str = "ASK { :nobody a :Pet }";
const KEYS: &str = "the ontology has keys";

/// Spec (design record "one owner for what a reader's status rests on", loss 3): the reads of
/// one state of a transaction read its whole ontology at most once between them, and each is
/// told what a first read of that state is told, whichever of the two questions (does OWL 2 DL
/// read the data otherwise than the rules, does the ontology have keys) it or an earlier read
/// asked. A plain change (`nrese_owl::all_plain`) reads none for the first question.
#[test]
fn the_reads_of_one_pending_state_read_its_ontology_once() {
    let key = ":id a owl:DatatypeProperty . :Pet a owl:Class ; owl:hasKey ( :id ) . ";
    // (the case, the base, the pending insertion, the queries read in turn, a word of a reason
    // each is told, where one is due, the whole ontologies read for them)
    let cases = [
        (
            "a link by an undeclared property",
            "",
            ":rex :likes :tib .",
            [(NAMED, None), (NAMED, None)],
            0,
        ),
        (
            "a second link by an undeclared property",
            ":tib :likes :ann . ",
            ":rex :likes :tib .",
            [(NAMED, None), (NAMED, None)],
            0,
        ),
        (
            "a name of two kinds",
            ":owner rdfs:domain :Pet . :tib :owner :ann . ",
            ":rex :owner \"Rex\" .",
            [(NAMED, Some("two kinds")), (NAMED, Some("two kinds"))],
            1,
        ),
        (
            "beside an equality",
            ":Pet a owl:Class . :a owl:sameAs :b . ",
            ":rex a :Pet .",
            [(NAMED, None), (NAMED, None)],
            1,
        ),
        (
            "keys, each read naming an unknown individual",
            key,
            ":rex :likes :tib .",
            [(UNNAMED, Some(KEYS)), (UNNAMED, Some(KEYS))],
            1,
        ),
        (
            "keys, asked by the second read alone",
            key,
            ":rex :likes :tib .",
            [(NAMED, None), (UNNAMED, Some(KEYS))],
            1,
        ),
        (
            "no key, each read naming an unknown individual",
            "",
            ":rex :likes :tib .",
            [(UNNAMED, None), (UNNAMED, None)],
            1,
        ),
    ];
    let mut wrong = Vec::new();
    for (case, base, change, queries, due_reads) in cases {
        let open = Open::on(base);
        open.insert(change);
        let mut reads = 0;
        for (at, (query, due)) in queries.into_iter().enumerate() {
            let (told, made) = open.read(query);
            reads += made;
            // A read alone in a transaction of its own: nothing is kept for it.
            let alone = Open::on(base);
            alone.insert(change);
            let (first, _) = alone.read(query);
            if told != first {
                wrong.push(format!(
                    "{case}, read {at}: {told:?}, a first read {first:?}"
                ));
            }
            for word in ["two kinds", KEYS] {
                if told.iter().any(|r| r.contains(word)) != (due == Some(word)) {
                    wrong.push(format!("{case}, read {at}: {due:?} is due: {told:?}"));
                }
            }
        }
        if reads != due_reads {
            wrong.push(format!(
                "{case}: {reads} whole ontologies read, {due_reads} due"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the same): an operation added to the transaction makes another state, whose reads are
/// told what that state tells: a second kind given after a first read is told by the next, and
/// taken away again it is told no more.
#[test]
fn an_operation_added_after_a_read_is_seen_by_the_next() {
    let two_kinds = |told: &[String]| told.iter().any(|r| r.contains("two kinds"));
    let open = Open::on(":owner rdfs:domain :Pet . :tib :owner :ann . ");
    open.insert(":rex :likes :tib .");
    let (before, _) = open.read(NAMED);
    open.insert(":rex :owner \"Rex\" .");
    let (after, _) = open.read(NAMED);
    let update = format!("{MARK_PREFIXES}DELETE DATA {{ :rex :owner \"Rex\" }}");
    let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(update))];
    assert!(open.store.sessions().add(&open.session, None, ops).unwrap());
    let (undone, _) = open.read(NAMED);
    assert_eq!(
        [&before, &after, &undone].map(|told| two_kinds(told)),
        [false, true, false],
        "before {before:?}\nafter {after:?}\nundone {undone:?}"
    );
}

/// Spec (the same: nothing unknown is kept): a read whose ontology didn't fit the bounds'
/// memory is told that it isn't known, and the transaction's next read, with the memory back,
/// is told what the ontology tells.
#[test]
fn an_ontology_a_read_had_no_memory_for_is_asked_again() {
    let store_config = crate::StoreConfig {
        total_query_memory_bytes: 64 << 20,
        ..crate::StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::new(store_config).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let base = ":owner rdfs:domain :Pet . :tib :owner :ann . ";
    commit(&pipeline, &format!("INSERT DATA {{ {OFF_ROUTE}{base} }}"));
    let snapshot = store.engine().snapshot();
    let mut tx = store
        .engine()
        .speculative(Arc::new(nrese_exec::Budget::unlimited()));
    let named = |local: &str| nrese_rdf::NamedNode::new_unchecked(format!("urn:test:{local}"));
    let second_kind = nrese_rdf::Quad::new(
        named("rex"),
        named("owner"),
        nrese_rdf::Literal::new_simple_literal("Rex"),
        nrese_rdf::GraphName::DefaultGraph,
    );
    tx.try_insert(second_kind.as_ref()).unwrap();
    let pending = tx.pending_snapshot().unwrap();
    let at = Revision::Pending {
        base: &snapshot,
        snapshot: &pending,
        deletes: false,
        keeps_record: false,
    };
    let kept = Arc::clone(store.dl().bounds.kept());
    let rest = kept.remaining();
    kept.charge(rest).unwrap();
    let refused = reads_differently(&store, at);
    kept.release(rest);
    let told = reads_differently(&store, at);
    let has = |why: &Option<String>, word: &str| why.as_ref().is_some_and(|w| w.contains(word));
    assert!(has(&refused, "isn't known"), "without memory: {refused:?}");
    assert!(has(&told, "two kinds"), "with the memory back: {told:?}");
}
