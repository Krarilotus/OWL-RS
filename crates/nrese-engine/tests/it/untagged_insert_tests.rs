//! `"x"^^rdf:langString` and `"x"^^rdf:dirLangString` are no literals: those datatypes need a
//! language tag (RDF 1.2 Concepts §3.3). A store that earlier versions filled may hold one; no
//! insert takes a new one, whatever made the term: a fallible one refuses it, and for an
//! infallible one it is the caller's error, a panic.
#![allow(clippy::disallowed_methods)] // the unchecked constructor is what is tested

use std::sync::Arc;

use nrese_engine::{
    BulkMode, EncodedQuad, Engine, EngineConfig, EngineError, EngineResult, QuadPattern, ReadModel,
    TermId,
};
use nrese_exec::Budget;
use nrese_rdf::vocab::{rdf, xsd};
use nrese_rdf::{
    Datatype, GraphName, Literal, MAX_TRIPLE_TERM_DEPTH, NamedNode, Quad, QuadRef, Term, Triple,
};

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

/// A statement whose object is `literal` inside `depth` triple terms, every other term of it
/// new to an empty engine.
fn quad(literal: &Literal, depth: usize) -> Quad {
    let object = (0..depth).fold(Term::from(literal.clone()), |object, _| {
        Triple::new(iri("s"), iri("p"), object).into()
    });
    Quad::new(iri("r"), iri("q"), object, GraphName::DefaultGraph)
}

fn typed(datatype: Datatype) -> Literal {
    Literal::new_typed_literal("x", datatype)
}

const DEPTHS: [usize; 4] = [0, 1, 2, MAX_TRIPLE_TERM_DEPTH];

/// The two literals without their tag, and ones every transaction takes.
fn literals() -> ([Literal; 2], [Literal; 4]) {
    let untagged = [rdf::LANG_STRING, rdf::DIR_LANG_STRING]
        .map(|datatype| typed(Datatype::stored(datatype.into_owned())));
    let others = [
        Literal::new_simple_literal("x"),
        typed(xsd::TOKEN.into()),
        typed(Datatype::new(iri("langString")).expect("a datatype")),
        Literal::new_language_tagged_literal("x", "en").expect("a tag"),
    ];
    (untagged, others)
}

/// `insert` takes no quad with an untagged literal, at any depth, with an error that names the
/// datatype; `untouched` holds after each refusal. It takes the others.
fn refuses_untagged_only(
    mut insert: impl FnMut(QuadRef<'_>) -> EngineResult<bool>,
    mut untouched: impl FnMut(&Quad),
) {
    let (untagged, others) = literals();
    for literal in &untagged {
        for depth in DEPTHS {
            let quad = quad(literal, depth);
            match insert(quad.as_ref()) {
                Err(error @ EngineError::UntaggedLanguageString(_)) => {
                    let text = error.to_string();
                    // At the deepest, the text is cut before the literal in the middle.
                    let named = text.contains(literal.datatype().as_str());
                    assert!(named || depth > 2, "{depth}: {text}");
                    assert!(text.len() < 1000, "{depth}: {text}");
                }
                other => panic!("{literal}, {depth}: {other:?}"),
            }
            untouched(&quad);
        }
    }
    for literal in &others {
        for depth in DEPTHS {
            let taken = insert(quad(literal, depth).as_ref());
            assert!(matches!(taken, Ok(true)), "{literal}, {depth}: {taken:?}");
        }
    }
}

/// Spec: a writer's transaction refuses one before anything of it is interned or charged, and
/// goes on.
#[test]
fn a_transaction_takes_no_untagged_language_string() {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let budget = Arc::new(Budget::unlimited());
    let transaction = std::cell::RefCell::new(engine.transaction());
    let charged = transaction
        .borrow_mut()
        .charge_pending_to(Arc::clone(&budget));
    charged.expect("a budget");
    let used = budget.used();
    refuses_untagged_only(
        |quad| transaction.borrow_mut().try_insert(quad),
        |quad| {
            let tx = transaction.borrow();
            assert_eq!(budget.used(), used, "charged: {quad}");
            assert_eq!(tx.lookup(iri("r").as_ref().into()), None, "{quad}");
            assert_eq!(tx.lookup(quad.object.as_ref()), None, "{quad}");
        },
    );
    transaction.into_inner().commit().expect("commit");
    let held = engine.snapshot();
    let held = held.quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all());
    assert_eq!(held.count(), literals().1.len() * DEPTHS.len());
}

/// Spec: a private transaction refuses one the same way.
#[test]
fn a_private_transaction_takes_no_untagged_language_string() {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let budget = Arc::new(Budget::unlimited());
    let transaction = std::cell::RefCell::new(engine.speculative(Arc::clone(&budget)));
    let used = budget.used();
    refuses_untagged_only(
        |quad| transaction.borrow_mut().try_insert(quad),
        |quad| {
            let tx = transaction.borrow();
            assert_eq!(budget.used(), used, "charged: {quad}");
            assert_eq!(tx.lookup(iri("r").as_ref().into()), None, "{quad}");
            assert_eq!(tx.lookup(quad.object.as_ref()), None, "{quad}");
        },
    );
}

/// Spec: a statement with one that the store holds already can still be removed.
#[test]
fn a_stored_untagged_language_string_can_be_removed() {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let ([literal, _], _) = literals();
    let stored = quad(&literal, 1);
    let mut tx = engine.transaction();
    let by_id = EncodedQuad {
        subject: tx.intern(stored.subject.as_ref().into()),
        predicate: tx.intern(stored.predicate.as_ref().into()),
        object: tx.intern(stored.object.as_ref()),
        graph: TermId::DEFAULT_GRAPH,
    };
    assert!(tx.insert_encoded(by_id));
    tx.commit().expect("commit");
    let mut tx = engine.transaction();
    assert!(tx.try_remove(stored.as_ref()).expect("removed"));
    tx.commit().expect("commit");
    assert_eq!(engine.snapshot().len_in(ReadModel::Asserted), 0);
}

/// Spec: `insert`, `add` and `add_at` panic on one, naming the rule, before anything of its
/// statement, or of its batch, is interned.
#[test]
fn an_infallible_insert_of_an_untagged_language_string_is_a_callers_error() {
    type Insert = fn(&Engine, &Quad);
    let inserts: [(&str, Insert); 3] = [
        ("insert", |engine, quad| {
            engine.transaction().insert(quad.as_ref());
        }),
        ("add", |engine, quad| {
            engine.bulk_load(BulkMode::Append).add(&batch(quad));
        }),
        ("add_at", |engine, quad| {
            engine
                .bulk_load(BulkMode::Append)
                .add_at(1, 0, &batch(quad));
        }),
    ];
    let (untagged, others) = literals();
    for (name, insert) in inserts {
        for depth in DEPTHS {
            for literal in &untagged {
                let engine = Engine::new(EngineConfig::default()).expect("engine");
                let quad = quad(literal, depth);
                let run = std::panic::AssertUnwindSafe(|| insert(&engine, &quad));
                let panic = std::panic::catch_unwind(run).expect_err(name);
                let text = panic.downcast_ref::<String>().expect("a message");
                assert!(text.contains("needs a language tag"), "{name}: {text}");
                let snapshot = engine.snapshot();
                for term in ["first", "r"] {
                    let known = snapshot.lookup(iri(term).as_ref().into());
                    assert_eq!(known, None, "{name}, {depth}: {term}");
                }
            }
            let engine = Engine::new(EngineConfig::default()).expect("engine");
            for literal in &others {
                insert(&engine, &quad(literal, depth));
            }
        }
    }
}

/// `quad` after another of its batch.
fn batch(quad: &Quad) -> [Quad; 2] {
    let first = Quad::new(iri("first"), iri("q"), iri("o"), GraphName::DefaultGraph);
    [first, quad.clone()]
}
