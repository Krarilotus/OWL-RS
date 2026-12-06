//! Triple-term nesting is bounded ([`nrese_rdf::MAX_TRIPLE_TERM_DEPTH`], `B` here) where the
//! engine stores a term: a term `B` deep is stored; one past `B` is refused by the fallible
//! routes, with nothing of it interned and nothing applied, and is a caller's error (a panic
//! before anything is held or interned) on the infallible ones, whose callers hand in terms
//! within the bound. A replica refuses a log whose terms nest past its own bound.

use nrese_engine::{
    BulkMode, Dictionary, DurabilityConfig, Engine, EngineConfig, QuadPattern, ReadModel,
    SyncPolicy,
};
use nrese_rdf::MAX_TRIPLE_TERM_DEPTH as B;
use nrese_rdf::{GraphName, NamedNode, Quad, Term, TermRef, Triple};

/// What a depth refusal says.
const TOO_DEEP: &str = "deeper than the limit";

fn iri(local: &str) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

/// A term `depth` levels deep around the leaf `leaf`, built without recursion.
fn deep(depth: usize, leaf: &str) -> Term {
    let mut term: Term = iri(leaf).into();
    for _ in 0..depth {
        term = Triple::new(iri("s"), iri("p"), term).into();
    }
    term
}

fn quad(object: Term) -> Quad {
    Quad::new(iri("r"), iri("q"), object, GraphName::DefaultGraph)
}

fn engine() -> Engine {
    Engine::new(EngineConfig::default()).expect("engine")
}

/// The statements `engine` holds.
fn statements(engine: &Engine) -> usize {
    engine
        .snapshot()
        .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
        .count()
}

#[test]
fn a_transaction_stores_the_bound_and_refuses_past_it_interning_nothing() {
    let engine = engine();
    let mut tx = engine.transaction();
    let past = deep(B + 1, "leaf-past");
    match tx.try_insert(quad(past.clone()).as_ref()) {
        Ok(_) => panic!("a term B + 1 deep was inserted"),
        Err(error) => assert!(error.to_string().contains(TOO_DEEP), "{error}"),
    }
    // Neither the term nor any of its levels, down to its leaf, was interned.
    assert_eq!(tx.lookup(iri("leaf-past").as_ref().into()), None);
    assert_eq!(tx.lookup(deep(1, "leaf-past").as_ref()), None);
    assert_eq!(tx.lookup(past.as_ref()), None);
    let at = deep(B, "leaf-at");
    assert!(
        tx.try_insert(quad(at.clone()).as_ref())
            .expect("a term B deep")
    );
    tx.commit().expect("commit");
    assert_eq!(statements(&engine), 1);
    let snapshot = engine.snapshot();
    let id = snapshot.lookup(at.as_ref()).expect("stored");
    assert_eq!(snapshot.decode(id), Some(at));
}

#[test]
fn a_private_transaction_refuses_past_the_bound_interning_nothing() {
    let engine = engine();
    let budget = std::sync::Arc::new(nrese_exec::Budget::unlimited());
    let mut tx = engine.speculative(budget);
    let past = deep(B + 1, "leaf-past");
    for outcome in [
        tx.try_insert(quad(past.clone()).as_ref()).map(|_| ()),
        tx.try_intern(past.as_ref()).map(|_| ()),
    ] {
        match outcome {
            Ok(()) => panic!("a term B + 1 deep was taken"),
            Err(error) => assert!(error.to_string().contains(TOO_DEEP), "{error}"),
        }
    }
    assert_eq!(tx.lookup(iri("leaf-past").as_ref().into()), None);
    assert!(
        tx.try_insert(quad(deep(B, "leaf-at")).as_ref())
            .expect("a term B deep")
    );
}

#[test]
#[should_panic(expected = "deeper than the limit")]
fn an_infallible_insert_past_the_bound_is_a_callers_error() {
    let engine = engine();
    let mut tx = engine.transaction();
    tx.insert(quad(deep(B + 1, "leaf")).as_ref());
}

#[test]
#[should_panic(expected = "deeper than the limit")]
fn an_infallible_transaction_intern_past_the_bound_is_a_callers_error() {
    let engine = engine();
    let tx = engine.transaction();
    tx.intern(deep(B + 1, "leaf").as_ref());
}

#[test]
#[should_panic(expected = "deeper than the limit")]
fn the_dictionarys_intern_past_the_bound_is_a_callers_error() {
    let dictionary = Dictionary::default();
    let at = dictionary.intern(deep(B, "at").as_ref());
    assert_eq!(dictionary.decode(at), Some(deep(B, "at")));
    dictionary.intern(deep(B + 1, "past").as_ref());
}

#[test]
#[should_panic(expected = "deeper than the limit")]
fn the_dictionarys_intern_all_past_the_bound_is_a_callers_error() {
    let dictionary = Dictionary::default();
    let terms = [deep(1, "a"), deep(B + 1, "past")];
    dictionary.intern_all(terms.iter().map(Term::as_ref));
}

#[test]
#[should_panic(expected = "deeper than the limit")]
fn a_bulk_loads_intern_past_the_bound_is_a_callers_error() {
    let engine = engine();
    let load = engine.bulk_load(BulkMode::Append);
    load.intern(deep(B + 1, "leaf").as_ref());
}

#[test]
#[should_panic(expected = "deeper than the limit")]
fn a_bulk_loads_batch_past_the_bound_is_a_callers_error() {
    let engine = engine();
    let load = engine.bulk_load(BulkMode::Append);
    load.add(&[quad(deep(B + 1, "leaf"))]);
}

/// A batch handed in as checked reads none of its quads for the bound: a triple term past
/// it that the caller didn't check is still refused as a caller's error, as it is interned,
/// and nothing of that term reaches the shared dictionary: neither it, nor any of its levels,
/// nor its components.
#[test]
fn a_checked_batch_holding_a_term_past_the_bound_is_a_callers_error() {
    let engine = engine();
    let load = engine.bulk_load(BulkMode::Append);
    let past = deep(B + 1, "leaf-unchecked");
    let batch = [quad(iri("flat").into()), quad(past.clone())];
    let added = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        load.add_checked_at(1, 0, &batch);
    }));
    let panic = added.expect_err("an unchecked term past the bound was interned");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default();
    assert!(message.contains(TOO_DEEP), "{message}");
    drop(load);
    let tx = engine.transaction();
    for component in ["leaf-unchecked", "s", "p"] {
        assert_eq!(
            tx.lookup(iri(component).as_ref().into()),
            None,
            "{component}"
        );
    }
    assert_eq!(tx.lookup(deep(1, "leaf-unchecked").as_ref()), None);
    assert_eq!(tx.lookup(past.as_ref()), None);
}

fn durable() -> EngineConfig {
    EngineConfig {
        background_maintenance: false,
        durability: DurabilityConfig {
            sync: SyncPolicy::EveryCommit,
            ..DurabilityConfig::default()
        },
        ..EngineConfig::default()
    }
}

/// A replica whose bound is lower than its primary's refuses a log record holding a term
/// deeper than its bound, applies nothing of that batch, and takes one within it.
#[test]
fn a_replica_refuses_a_log_nesting_past_its_bound() {
    const LOWER: usize = 4;
    let (primary_dir, replica_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let primary = Engine::open(primary_dir.path(), durable()).unwrap();
    let mut tx = primary.transaction();
    assert!(tx.try_insert(quad(iri("start").into()).as_ref()).unwrap());
    tx.commit().unwrap();
    primary.write_image(replica_dir.path()).unwrap();
    let replica = Engine::open(
        replica_dir.path(),
        EngineConfig {
            max_triple_term_depth: LOWER,
            ..durable()
        },
    )
    .unwrap();
    let feed = |replica: &Engine| {
        let at = replica.stats().revision;
        let batch = primary.log_since(at, 1 << 20).unwrap();
        replica.apply_log(
            &batch.frames,
            &batch.expectation(at),
            &nrese_exec::stop::StopSource::none(),
        )
    };
    let mut tx = primary.transaction();
    assert!(tx.try_insert(quad(deep(LOWER, "within")).as_ref()).unwrap());
    tx.commit().unwrap();
    feed(&replica).expect("a term as deep as the replica's bound");
    assert_eq!(statements(&replica), 2);
    let revision = replica.stats().revision;
    let mut tx = primary.transaction();
    assert!(
        tx.try_insert(quad(deep(LOWER + 1, "past")).as_ref())
            .unwrap()
    );
    tx.commit().unwrap();
    match feed(&replica) {
        Ok(_) => panic!("a log record nesting past the replica's bound was applied"),
        Err(error) => assert!(error.to_string().contains(TOO_DEEP), "{error}"),
    }
    assert_eq!(replica.stats().revision, revision);
    assert_eq!(statements(&replica), 2);
    assert_eq!(
        replica
            .snapshot()
            .lookup(TermRef::from(iri("past").as_ref())),
        None
    );
}

/// The limit an engine is reopened with, below a term it holds.
const LOWERED: usize = 4;

/// An engine that stored `held` under the ceiling, reopened with the limit [`LOWERED`], and
/// `held`'s id.
fn reopened_below(dir: &std::path::Path, held: &Term) -> (Engine, nrese_engine::TermId) {
    {
        let engine = Engine::open(dir, durable()).unwrap();
        let mut tx = engine.transaction();
        assert!(tx.try_insert(quad(held.clone()).as_ref()).unwrap());
        tx.commit().unwrap();
    }
    let engine = Engine::open(
        dir,
        EngineConfig {
            max_triple_term_depth: LOWERED,
            ..durable()
        },
    )
    .unwrap();
    let id = engine.snapshot().lookup(held.as_ref()).expect("held");
    (engine, id)
}

/// Lowering the limit refuses only new deeper terms: reopened with a limit below a term it
/// holds, the engine takes that term to its id on every route, and refuses a new term as
/// deep, interning nothing of it.
#[test]
fn a_lowered_limit_takes_a_held_term_and_refuses_a_new_one_as_deep() {
    let dir = tempfile::tempdir().unwrap();
    let held = deep(LOWERED + 1, "held");
    let (engine, id) = reopened_below(dir.path(), &held);
    let new = deep(LOWERED + 1, "new");
    let mut tx = engine.transaction();
    assert_eq!(tx.try_intern(held.as_ref()).expect("the held term"), id);
    assert_eq!(tx.intern(held.as_ref()), id);
    assert!(
        !tx.try_insert(quad(held.clone()).as_ref())
            .expect("the held term's statement, asserted again")
    );
    match tx.try_insert(quad(new.clone()).as_ref()) {
        Ok(_) => panic!("a new term past the lowered limit was inserted"),
        Err(error) => assert!(error.to_string().contains(TOO_DEEP), "{error}"),
    }
    assert_eq!(tx.lookup(iri("new").as_ref().into()), None);
    drop(tx);
    let tx = engine.speculative(std::sync::Arc::new(nrese_exec::Budget::unlimited()));
    assert_eq!(
        tx.try_intern(held.as_ref())
            .expect("the held term, privately"),
        id
    );
    match tx.try_intern(new.as_ref()) {
        Ok(_) => panic!("a new term past the lowered limit was interned privately"),
        Err(error) => assert!(error.to_string().contains(TOO_DEEP), "{error}"),
    }
}

/// On the infallible routes, a new term past a lowered limit is the caller's error.
#[test]
#[should_panic(expected = "deeper than the limit")]
fn a_new_term_past_a_lowered_limit_is_a_callers_error() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = reopened_below(dir.path(), &deep(LOWERED + 1, "held"));
    engine
        .transaction()
        .intern(deep(LOWERED + 1, "new").as_ref());
}
