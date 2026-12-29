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
    /// How often a status was asked what OWL 2 DL reads otherwise ([`mark`]).
    pub(super) static MARKS: Cell<usize> = const { Cell::new(0) };
    /// Whether this thread's reads take and keep nothing of a pending state ([`alone`]).
    pub(super) static ALONE: Cell<bool> = const { Cell::new(false) };
}

/// `read` as a first read of a pending state whose changes nobody asked about: by its own
/// ontology, with nothing kept for it or by it.
pub(super) fn alone<T>(read: impl FnOnce() -> T) -> T {
    ALONE.set(true);
    let told = read();
    ALONE.set(false);
    told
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

    /// The same with the consistency of a commit checked as `consistency` says; `None` where the
    /// commit is refused.
    fn checked(consistency: crate::DlConsistency, data: &str) -> Option<Self> {
        let store = Arc::new(
            StoreService::new(crate::StoreConfig {
                dl: crate::DlConfig {
                    consistency,
                    ..crate::DlConfig::default()
                },
                ..crate::StoreConfig::in_memory()
            })
            .unwrap(),
        );
        let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
        let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
        let insert = format!("{MARK_PREFIXES}INSERT DATA {{ {OFF_ROUTE}{data} }}");
        let command = crate::MutationCommand::Update(SparqlUpdateRequest::new(insert));
        let requester = crate::Requester::all();
        let ticket = crate::MutationTicket::new();
        pipeline.apply(command, &requester, &ticket).ok()?;
        let session = store.sessions().begin(None).unwrap();
        Some(Self { store, session })
    }

    /// Adds the insertion of `data` to the transaction.
    fn insert(&self, data: &str) {
        self.update(&format!("INSERT DATA {{ {data} }}"));
    }

    fn update(&self, text: &str) {
        let update = format!("{MARK_PREFIXES}{text}");
        let ops = vec![StatementOp::Update(SparqlUpdateRequest::new(update))];
        assert!(self.store.sessions().add(&self.session, None, ops).unwrap());
    }

    /// The reasons a read of `query` inside the transaction is told, and the whole ontologies
    /// read for it.
    fn read(&self, query: &str) -> (Vec<String>, usize) {
        let request = crate::SparqlQueryRequest::all(format!("{MARK_PREFIXES}{query}"));
        let (told, reads) = self.ask(&request);
        (told.expect("a status"), reads)
    }

    /// [`Self::read`] of a request; no reasons where it is told no status.
    fn ask(&self, request: &crate::SparqlQueryRequest) -> (Option<Vec<String>>, usize) {
        let prepared = self.store.prepare_query(request).unwrap();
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
        let texts = |claim: crate::Claim| claim.reasons.iter().map(|r| r.text.clone()).collect();
        (told.map(texts), ONTOLOGY_READS.get())
    }
}

/// Of what no key reaches: the individual is named in the data.
const NAMED: &str = "ASK { :tib a :Pet }";
/// Of an individual the data doesn't name.
const UNNAMED: &str = "ASK { :nobody a :Pet }";
const KEYS: &str = "the ontology has keys";

/// Spec (what a version's ontology tells is asked once for that version): the reads of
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

/// Spec (the same: a state's answer is its own, whichever of its reads needs it first): a read of
/// the asserted statements, told no status, comes first; the next read of the state is told what a
/// first read is told, without the ontology; and a write that makes the changes not plain is told
/// by the read after it, which never takes the earlier state's answer.
#[test]
fn a_state_first_read_without_a_status_answers_the_next_read_and_no_later_state() {
    let open = Open::on(":owner rdfs:domain :Pet . :tib :owner :ann . ");
    open.insert(":rex :likes :tib .");
    let mut request = crate::SparqlQueryRequest::all(format!("{MARK_PREFIXES}{NAMED}"));
    request.read_model = Some(ReadModel::Asserted);
    let (stated, reads) = open.ask(&request);
    assert_eq!((stated.is_none(), reads), (true, 0), "the asserted read");
    let first = Open::on(":owner rdfs:domain :Pet . :tib :owner :ann . ");
    first.insert(":rex :likes :tib .");
    let due = first.read(NAMED);
    assert_eq!(due.1, 0, "setup: a plain change");
    assert_eq!(open.read(NAMED), due, "the same state's next read");
    open.insert(":rex :owner \"Rex\" .");
    let (told, reads) = open.read(NAMED);
    assert!(
        told.iter().any(|reason| reason.contains("two kinds")) && reads == 1,
        "after a second kind: {told:?}, {reads} whole ontologies read"
    );
}

/// Spec (what a read keeps with a pending state is charged): the statements the operations change
/// are charged while the state's answer is due, and let go once it is known. A request that has
/// ended is given no answer, and leaves it due. Without room for them the changes aren't taken for
/// plain, which is kept nowhere, and the request isn't marked as refused.
#[test]
fn the_changed_statements_are_charged_until_the_answer_is_known() {
    const STATEMENTS: usize = 10_000;
    let quads = STATEMENTS * std::mem::size_of::<nrese_engine::EncodedQuad>();
    let open = Open::on(":tib :likes :ann . ");
    let memory = nrese_exec::Envelope::new(Some(1 << 28), None);
    let budget = Arc::new(memory.part());
    let base = open.store.engine().snapshot();
    let engine = open.store.engine();
    let mut tx = engine.speculative_over(&base, Arc::clone(&budget)).unwrap();
    let node = |name: &str| nrese_rdf::NamedNode::new_unchecked(format!("urn:test:{name}"));
    for i in 0..STATEMENTS {
        let quad = nrese_rdf::Quad::new(
            node(&format!("m{i}")),
            node("likes"),
            node("ann"),
            nrese_rdf::GraphName::DefaultGraph,
        );
        assert!(tx.try_insert(quad.as_ref()).unwrap());
    }
    let pending = tx.pending_snapshot_within(&budget).unwrap();
    let before = memory.used();
    eprintln!(
        "CHARGED: {before} bytes for {STATEMENTS} pending statements, {quads} for their list"
    );
    let plain_for = |cancel: &CancellationToken| {
        let at = Revision::Pending {
            base: &base,
            snapshot: &pending,
            deletes: false,
            cancel,
            facts: None,
            memory: None,
        };
        PendingAnswers::plain(&open.store, at)
    };
    let request = CancellationToken::new();
    let mut others = nrese_exec::Reservation::new(Arc::new(memory.part()));
    others.charge(memory.remaining() - quads + 1).unwrap();
    PendingAnswers::keep_changes(&pending, &tx, &memory);
    assert_eq!(
        (plain_for(&request), memory.refused()),
        (false, false),
        "no room"
    );
    drop(others);
    PendingAnswers::keep_changes(&pending, &tx, &memory);
    assert_eq!(memory.used() - before, quads, "charged");
    let ended = CancellationToken::new();
    ended.cancel();
    assert!(!plain_for(&ended), "an ended request");
    assert_eq!(memory.used() - before, quads, "still due");
    assert!(plain_for(&request), "plain links");
    assert_eq!(memory.used(), before, "let go");
    assert!(plain_for(&request), "asked again");
}

/// Spec (a query that names an individual the data doesn't is told where the ontology has a key;
/// *Mapping to RDF*: a restriction on itself needs an object property, and the reader types a
/// property without a logical declaration by its uses, an annotation property too): the class
/// that has the key is a restriction on `:p`'s self, which is one only once `:p` has a name as a
/// value. Inserting the first such value gives the ontology its key, and deleting the last takes
/// it, and the read inside the transaction is told so. Where the commit's consistency check
/// refuses the base, that is said.
#[test]
fn a_key_an_annotations_value_gives_or_takes_is_told_inside_the_transaction() {
    let base = ":p a owl:AnnotationProperty . :x :p \"v\" . [] a owl:Restriction ; \
                owl:onProperty :p ; owl:hasSelf true ; owl:hasKey ( :id ) . ";
    let linked = format!("{base}:y :p :z . ");
    let cases = [
        (
            "the first name as a value",
            base,
            "INSERT DATA { :y :p :z }",
            true,
        ),
        (
            "the last deleted",
            linked.as_str(),
            "DELETE DATA { :y :p :z }",
            false,
        ),
    ];
    let mut wrong = Vec::new();
    for consistency in [crate::DlConsistency::Off, crate::DlConsistency::Inline] {
        for (case, data, update, due) in cases {
            let Some(open) = Open::checked(consistency, data) else {
                eprintln!("REFUSED: {case}, consistency {consistency:?}: the base isn't committed");
                assert_ne!(consistency, crate::DlConsistency::Off, "{case}: the base");
                continue;
            };
            eprintln!("COMMITTED: {case}, consistency {consistency:?}");
            open.update(update);
            let (told, _) = open.read(UNNAMED);
            if told.iter().any(|reason| reason.contains(KEYS)) != due {
                wrong.push(format!(
                    "{case}, consistency {consistency:?}: a key is due: {due}; told {told:#?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (a reader of some graphs is told no status under `owl2-dl`): inside a transaction nothing
/// is asked for such a reader, who sees the inferences their graphs support or every one, and their
/// read reads no ontology, whatever other graphs hold. The control: a reader of every graph, told
/// the status, has it read where the property has two kinds of value.
#[test]
fn a_limited_readers_pending_read_reads_no_ontology() {
    let everyone = crate::ReadScope::All;
    let mine = |inferred_by_support| {
        crate::ReadScope::Graphs(Arc::new(nrese_sparql::GraphAccess {
            patterns: nrese_sparql::GraphPatterns {
                graphs: vec!["urn:test:mine".to_owned()],
                default_graph: true,
                ..nrese_sparql::GraphPatterns::default()
            },
            inferred: true,
            inferred_by_support,
            ..nrese_sparql::GraphAccess::default()
        }))
    };
    let read = |hidden: &str, scope: &crate::ReadScope| {
        let open = Open::on(&format!("GRAPH :theirs {{ {hidden} }} "));
        open.insert(":x :salary \"v\" .");
        let text = format!("{MARK_PREFIXES}{NAMED}");
        let request = crate::SparqlQueryRequest::new(text, scope.clone());
        let prepared = open.store.prepare_query(&request).unwrap();
        let pending = StatementsRequest {
            ops: open.store.sessions().pending(&open.session, None).unwrap(),
            session: Some(open.session.clone()),
        };
        ONTOLOGY_READS.set(0);
        MARKS.set(0);
        let (mut told, cancel) = (None, CancellationToken::new());
        let report = |status: Option<crate::Claim>, _| {
            told = status.map(|status| status.header());
            None
        };
        (open.store)
            .run_query_pending_reporting(&pending, &prepared, &cancel, Vec::new(), report)
            .unwrap();
        (told, [MARKS.get(), ONTOLOGY_READS.get()])
    };
    let (unused, used) = (":y :age 3 .", ":y :salary :z .");
    for by_support in [true, false] {
        let mine = mine(by_support);
        let [without, with] = [unused, used].map(|other| read(other, &mine));
        assert_eq!(
            without, with,
            "same pending-read status and work under this policy"
        );
        let told = with.0.as_deref();
        assert!(
            told.is_some_and(|told| told.starts_with("not-certified")),
            "{told:?}"
        );
        assert_eq!(
            with.1,
            [0, 0],
            "marks and whole ontologies read, {by_support}"
        );
    }
    assert_eq!(read(used, &everyone).1, [1, 1], "setup: the kinds differ");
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
        cancel: &CancellationToken::new(),
        facts: None,
        memory: None,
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
