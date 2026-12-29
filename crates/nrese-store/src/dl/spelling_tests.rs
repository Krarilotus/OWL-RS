#![allow(clippy::disallowed_methods)] // the tests' own texts

use nrese_engine::{EncodedQuad, EncodedTriple, Engine, EngineConfig};
use nrese_rdf::{Literal, vocab::xsd};
use nrese_sparql::{GraphAccess, GraphPatterns};

use super::*;
use crate::{ReadScope, SparqlQueryRequest};

fn id(tx: &nrese_engine::Transaction<'_>, iri: &str) -> TermId {
    tx.intern(NamedNodeRef::new_unchecked(iri).into())
}

fn query(text: &str, access: Option<GraphAccess>) -> PreparedQuery {
    PreparedQuery::parse(&SparqlQueryRequest::new(
        text,
        ReadScope::of(access.map(Arc::new)),
    ))
    .unwrap()
}

/// `prepared`'s reader's graphs in `snapshot`, their list held in `memory`; `None` for a reader of
/// every graph.
fn own<'a>(
    prepared: &'a PreparedQuery,
    snapshot: &'a Snapshot,
    memory: &nrese_exec::Envelope,
) -> Option<Own<'a>> {
    let resources = nrese_sparql::Resources {
        memory: memory.clone(),
        ..Default::default()
    };
    (prepared.access()).map(|access| Own {
        graphs: ReadableGraphs::new(snapshot, access, resources),
        facts: Arc::default(),
    })
}

const OBJECTS: &str = "SELECT DISTINCT ?o WHERE { <urn:s> <urn:p> ?o }";

/// The spelling lookup reads a renamed predicate's representative in the default graph.
/// The same predicate in another graph is not an equality copy.
#[test]
fn spelling_evidence_follows_aliases_in_the_default_graph_only() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let representative = id(&tx, "urn:rep");
    let alias = id(&tx, "urn:p");
    let subject = id(&tx, "urn:s");
    let same_as = id(&tx, "http://www.w3.org/2002/07/owl#sameAs");
    let graph = id(&tx, "urn:g");
    let literal = Literal::new_typed_literal("7", xsd::INTEGER);
    let literal = tx.intern(literal.as_ref().into());
    tx.insert_inferred(EncodedTriple {
        subject: alias,
        predicate: same_as,
        object: representative,
    });
    tx.insert_encoded(EncodedQuad::new(subject, representative, literal, graph));
    tx.read_equality_as(Some(same_as));
    tx.commit().unwrap();

    let prepared = query(OBJECTS, None);
    let (query, reads) = prepared.reads();
    let named_only = engine.snapshot();
    assert!(spelling_reason(query, reads, Some(&named_only), false, None).is_none());

    let mut tx = engine.transaction();
    tx.insert_encoded(EncodedQuad::new(
        subject,
        representative,
        literal,
        TermId::DEFAULT_GRAPH,
    ));
    tx.commit().unwrap();
    let default = engine.snapshot();
    assert!(
        spelling_reason(query, reads, Some(&default), false, None)
            .unwrap()
            .contains("two spellings of one value")
    );
    assert!(spelling_reason(query, reads, Some(&named_only), false, None).is_none());
}

/// A reader of some graphs gets the same structural, unchecked reason whether or not
/// its snapshot holds a literal under the compared predicate.
#[test]
fn a_restricted_spelling_reason_does_not_inspect_hidden_data() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let subject = id(&tx, "urn:s");
    let predicate = id(&tx, "urn:p");
    let iri = id(&tx, "urn:o");
    let public = id(&tx, "urn:public");
    tx.insert_encoded(EncodedQuad::new(subject, predicate, iri, public));
    tx.commit().unwrap();
    let visible = engine.snapshot();
    let mut tx = engine.transaction();
    let graph = id(&tx, "urn:hidden");
    let literal = Literal::new_typed_literal("7", xsd::INTEGER);
    let literal = tx.intern(literal.as_ref().into());
    tx.insert_encoded(EncodedQuad::new(subject, predicate, literal, graph));
    tx.commit().unwrap();

    let prepared = query(
        OBJECTS,
        Some(GraphAccess {
            patterns: GraphPatterns {
                graphs: vec!["urn:public".into()],
                ..GraphPatterns::default()
            },
            inferred: true,
            ..GraphAccess::default()
        }),
    );
    let (query, reads) = prepared.reads();
    let claim = |snapshot: &Snapshot| {
        let own = own(&prepared, snapshot, &Default::default());
        spelling_reason(query, reads, Some(snapshot), false, own.as_ref())
    };
    #[cfg(debug_assertions)]
    let witnesses = || {
        use nrese_engine::witness::{Site, get};
        [get(Site::ScanSteps), get(Site::RunProbes)]
    };
    #[cfg(debug_assertions)]
    let before = witnesses();
    let reason = claim(&visible);
    assert!(
        reason
            .as_ref()
            .is_some_and(|r| r.contains("literal evidence could not be checked")),
        "the restricted comparison needs the generic reason: {reason:?}"
    );
    assert_eq!(
        claim(&engine.snapshot()),
        reason,
        "hidden literals changed the spelling reason"
    );
    #[cfg(debug_assertions)]
    assert_eq!(witnesses(), before, "restricted spelling did index work");
}

/// A shared subject has no spelling hazard until equality can bind it to a literal.
#[test]
fn spelling_evidence_for_a_subject_join_depends_on_literal_aliases() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let subject = id(&tx, "urn:s");
    let alias = id(&tx, "urn:alias");
    let predicate = id(&tx, "urn:p");
    let other = id(&tx, "urn:q");
    let same_as = tx.intern(nrese_rdf::vocab::owl::SAME_AS.into());
    let literal = Literal::new_typed_literal("7", xsd::INTEGER);
    let literal = tx.intern(literal.as_ref().into());
    for p in [predicate, other] {
        tx.insert_encoded(EncodedQuad::new(subject, p, literal, TermId::DEFAULT_GRAPH));
    }
    tx.insert_inferred(EncodedTriple {
        subject: alias,
        predicate: same_as,
        object: subject,
    });
    tx.read_equality_as(Some(same_as));
    tx.commit().unwrap();
    let before_alias = engine.snapshot();

    let mut tx = engine.transaction();
    tx.insert_inferred(EncodedTriple {
        subject,
        predicate: same_as,
        object: literal,
    });
    tx.commit().unwrap();
    let after_alias = engine.snapshot();

    let join = "SELECT ?s { ?s <urn:p> ?o ; <urn:q> ?v }";
    let prepared = query(join, None);
    let (query_ast, reads) = prepared.reads();
    assert!(spelling_reason(query_ast, reads, Some(&before_alias), false, None).is_none());
    assert!(
        spelling_reason(query_ast, reads, Some(&after_alias), false, None)
            .is_some_and(|reason| reason.contains("literal evidence could not be checked")),
        "a literal alias must mark the subject join"
    );
    let restricted = query(
        join,
        Some(GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            ..GraphAccess::default()
        }),
    );
    let (query_ast, reads) = restricted.reads();
    let claim = |snapshot: &Snapshot| {
        let own = own(&restricted, snapshot, &Default::default());
        spelling_reason(query_ast, reads, Some(snapshot), false, own.as_ref())
    };
    assert!(claim(&before_alias).is_none());
    assert!(
        claim(&after_alias)
            .is_some_and(|reason| reason.contains("literal evidence could not be checked")),
        "a literal alias a restricted reader sees must mark their subject join"
    );
}

/// Spec (docs/ops/config-reference.md: `budgets.query_memory` bounds what one query holds): where the
/// comparison names no property to ask, the list of the reader's graphs is held in the request's
/// envelope. Where it has no room there, the reason is the same.
#[test]
fn a_restricted_spelling_reason_holds_its_graph_list_in_the_requests_memory() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let subject = id(&tx, "urn:s");
    let hidden = id(&tx, "urn:hidden");
    let same_as = tx.intern(nrese_rdf::vocab::owl::SAME_AS.into());
    for i in 0..100 {
        let mine = id(&tx, &format!("urn:mine:{i}"));
        tx.insert_encoded(EncodedQuad::new(subject, subject, subject, mine));
    }
    // More than are passed before the reader's graphs are listed and sought in.
    for i in 0..1_000 {
        let alias = tx.intern(Literal::new_simple_literal(i.to_string()).as_ref().into());
        tx.insert_encoded(EncodedQuad::new(subject, same_as, alias, hidden));
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let prepared = query(
        "SELECT ?s { ?s <urn:p> ?o ; <urn:q> ?v }",
        Some(GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec!["urn:mine:".into()],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        }),
    );
    let (query, reads) = prepared.reads();
    let list = 100 * size_of::<TermId>();
    for limit in [None, Some(list - 1)] {
        let memory = nrese_exec::Envelope::new(limit, None);
        let own = own(&prepared, &snapshot, &memory);
        let reason = spelling_reason(query, reads, Some(&snapshot), false, own.as_ref());
        assert_eq!(reason, None, "limit {limit:?}");
        let held = memory.peak();
        assert_eq!(
            held >= list,
            limit.is_none(),
            "limit {limit:?}: {held} bytes"
        );
    }
}

/// A comparison through an alias can read the representative's inferred literals.
#[test]
fn spelling_evidence_seeks_an_inferred_predicates_representative() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let representative = id(&tx, "urn:rep");
    let alias = id(&tx, "urn:p");
    let subject = id(&tx, "urn:s");
    let same_as = tx.intern(nrese_rdf::vocab::owl::SAME_AS.into());
    let literal = tx.intern(
        Literal::new_typed_literal("7", xsd::INTEGER)
            .as_ref()
            .into(),
    );
    tx.insert_inferred(EncodedTriple {
        subject: alias,
        predicate: same_as,
        object: representative,
    });
    tx.insert_inferred(EncodedTriple {
        subject,
        predicate: representative,
        object: literal,
    });
    tx.read_equality_as(Some(same_as));
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    for model in [ReadModel::Inferred, ReadModel::Materialised] {
        let mut request = SparqlQueryRequest::all(OBJECTS);
        request.read_model = Some(model);
        let prepared = PreparedQuery::parse(&request).unwrap();
        let (query, reads) = prepared.reads();
        assert!(
            spelling_reason(query, reads, Some(&snapshot), false, None)
                .is_some_and(|reason| reason.contains("two spellings of one value")),
            "{model:?} must check the representative in the inferred stack"
        );
    }
}

/// A comparison whose predicate has no value literals need only seek its own ranges,
/// even if other predicates contain many typed values.
#[cfg(debug_assertions)]
#[test]
fn spelling_evidence_seeks_the_compared_predicate() {
    use nrese_engine::witness::{Site, get};
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let subject = id(&tx, "urn:s");
    let compared = id(&tx, "urn:p");
    let other = id(&tx, "urn:other");
    let iri = id(&tx, "urn:o");
    tx.insert_encoded(EncodedQuad::new(
        subject,
        compared,
        iri,
        TermId::DEFAULT_GRAPH,
    ));
    for value in 0..2048 {
        let literal = Literal::new_typed_literal(value.to_string(), xsd::INTEGER);
        let literal = tx.intern(literal.as_ref().into());
        tx.insert_encoded(EncodedQuad::new(
            subject,
            other,
            literal,
            TermId::DEFAULT_GRAPH,
        ));
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let prepared = query(OBJECTS, None);
    let (query, reads) = prepared.reads();
    let before = get(Site::ScanSteps);
    assert!(spelling_reason(query, reads, Some(&snapshot), false, None).is_none());
    let steps = get(Site::ScanSteps) - before;
    assert!(
        steps <= 3,
        "the spelling check scanned {steps} keys outside its ranges"
    );
}

/// A store whose publications keep what a read's status asks of them, holding `<urn:s> <urn:p>`
/// an IRI.
fn published() -> (Arc<StoreService>, crate::MutationPipeline) {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(StoreService::new(crate::StoreConfig::in_memory()).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Ql));
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    super::cancellation_tests::commit(&pipeline, "INSERT DATA { <urn:s> <urn:p> <urn:o> }");
    (store, pipeline)
}

/// Whether `snapshot` is told to hold a literal under `<urn:p>` that may have a second spelling.
fn told(prepared: &PreparedQuery, snapshot: &Snapshot) -> bool {
    let (query, reads) = prepared.reads();
    spelling_reason(query, reads, Some(snapshot), false, None).is_some()
}

/// Spec: a status pays per read only for what depends on that read. A
/// version's evidence is sought once for each question, and the next version's anew.
#[cfg(debug_assertions)]
#[test]
fn spelling_evidence_is_sought_once_a_version() {
    use nrese_engine::witness::{Site, get};
    let (store, pipeline) = published();
    let sought = |prepared: &PreparedQuery, snapshot: &Snapshot| {
        let before = get(Site::RunProbes);
        (told(prepared, snapshot), get(Site::RunProbes) > before)
    };
    let objects = query(OBJECTS, None);
    let any = query("SELECT DISTINCT ?o WHERE { <urn:s> ?p ?o }", None);
    let first = store.engine().snapshot();
    for prepared in [&objects, &any] {
        assert_eq!(sought(prepared, &first), (false, true));
        assert_eq!(sought(prepared, &first), (false, false));
    }
    super::cancellation_tests::commit(&pipeline, "INSERT DATA { <urn:t> <urn:p> 7 }");
    let second = store.engine().snapshot();
    for prepared in [&objects, &any] {
        assert_eq!(sought(prepared, &second), (true, true));
        assert_eq!(sought(prepared, &second), (true, false));
        assert_eq!(sought(prepared, &first), (false, false));
    }
}

/// Spec (`SnapshotIdentity`: a transaction's pending state has one of its own): a pending state
/// that adds a typed literal is told of it, and its publication isn't, whichever is asked first.
#[test]
fn a_pending_state_neither_keeps_nor_takes_its_publications_spelling_evidence() {
    use nrese_rdf::{GraphName, NamedNode, Quad};
    let iri = NamedNode::new_unchecked;
    let seven = Literal::new_typed_literal("7", xsd::INTEGER);
    let added = Quad::new(iri("urn:t"), iri("urn:p"), seven, GraphName::DefaultGraph);
    let prepared = query(OBJECTS, None);
    for published_first in [true, false] {
        for private in [true, false] {
            let (store, _pipeline) = published();
            let version = store.engine().snapshot();
            if published_first {
                assert!(!told(&prepared, &version));
            }
            let pending = if private {
                let budget = Arc::new(nrese_exec::Budget::unlimited());
                let mut tx = store.engine().speculative(budget);
                tx.try_insert(added.as_ref()).unwrap();
                tx.pending_snapshot().unwrap()
            } else {
                let mut tx = store.engine().transaction();
                tx.try_insert(added.as_ref()).unwrap();
                tx.pending_snapshot()
            };
            for _ in 0..2 {
                assert!(told(&prepared, &pending), "private: {private}");
                assert!(!told(&prepared, &version), "private: {private}");
            }
        }
    }
}

/// Spec: a question that couldn't be checked is asked again, and so is one past the places a
/// version has; each other keeps its own first answer, the model and the representative told apart.
#[test]
fn only_an_answer_is_kept_and_only_for_its_own_question() {
    let kept = Spelled::default();
    let p = |n: u64| Some(TermId::from_raw(n));
    let one = (ReadModel::Materialised, p(1), p(1));
    assert_eq!(kept.or_ask(one, || None), None);
    assert_eq!(kept.or_ask(one, || Some(true)), Some(true));
    assert_eq!(kept.or_ask(one, || panic!("kept")), Some(true));
    for other in [
        (ReadModel::Inferred, p(1), p(1)),
        (ReadModel::Materialised, p(1), p(2)),
        (ReadModel::Materialised, None, None),
    ] {
        assert_eq!(kept.or_ask(other, || Some(false)), Some(false));
    }
    for n in 0..1_000 {
        let question = (ReadModel::Asserted, p(n), p(n));
        assert_eq!(kept.or_ask(question, || Some(n % 2 == 0)), Some(n % 2 == 0));
    }
    let last = (ReadModel::Asserted, p(999), p(999));
    assert_eq!(kept.or_ask(last, || Some(true)), Some(true));
    assert_eq!(kept.or_ask(last, || None), None);
    assert_eq!(kept.or_ask(one, || panic!("kept")), Some(true));
}

/// Spec ([`Spelled::or_ask`]: the answer to *this* question): two readers who ask different
/// questions of the same empty record at the same moment are each given their own answer.
#[test]
fn two_questions_asked_at_once_each_get_their_own_answer() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let records: Vec<(Spelled, AtomicUsize)> = (0..10_000).map(|_| Default::default()).collect();
    let wrong = |predicate: u64, answer: bool| {
        let predicate = Some(TermId::from_raw(predicate));
        let question = (ReadModel::Materialised, predicate, predicate);
        let wrong = |(record, arrived): &&(Spelled, AtomicUsize)| {
            arrived.fetch_add(1, SeqCst);
            for waited in 0.. {
                match arrived.load(SeqCst) {
                    2 => break,
                    _ if waited < 10_000 => std::hint::spin_loop(),
                    _ => std::thread::yield_now(),
                }
            }
            record.or_ask(question, || Some(answer)) != Some(answer)
        };
        records.iter().filter(wrong).count()
    };
    let wrong = std::thread::scope(|scope| {
        let first = scope.spawn(|| wrong(1, true));
        [wrong(2, false), first.join().unwrap()]
    });
    assert_eq!(wrong, [0, 0], "of {} records", records.len());
}
