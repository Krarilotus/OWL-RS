//! E3 gate: snapshot isolation, transaction overlay semantics, abort, readers under a
//! concurrent writer, and a differential model test over real RDF terms.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_engine::{Engine, EngineConfig, GraphSelector, QuadPattern};
use nrese_rdf::vocab::xsd;
use nrese_rdf::{BlankNode, GraphName, Literal, NamedNode, Quad, Term};

fn iri(n: u64) -> NamedNode {
    NamedNode::new_unchecked(format!("http://example.com/{n}"))
}

fn quad(s: u64, p: u64, o: u64) -> Quad {
    Quad::new(iri(s), iri(p), iri(o), GraphName::DefaultGraph)
}

fn inline_engine() -> Engine {
    Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .expect("engine")
}

fn all_quads(engine: &Engine) -> HashSet<Quad> {
    let snapshot = engine.snapshot();
    snapshot
        .quads_for_pattern(&QuadPattern::all())
        .map(|q| snapshot.decode_quad(q).expect("decodable"))
        .collect()
}

#[test]
fn snapshots_are_isolated_from_later_commits() {
    let engine = inline_engine();
    let before = engine.snapshot();
    let mut tx = engine.transaction();
    assert!(tx.insert(quad(1, 2, 3).as_ref()));
    let summary = tx.commit().expect("commit");
    assert_eq!((summary.revision, summary.inserted), (1, 1));

    assert!(before.is_empty());
    assert_eq!(before.revision(), 0);
    assert!(
        before.lookup(iri(1).as_ref().into()).is_none(),
        "term newer than snapshot"
    );
    let after = engine.snapshot();
    assert_eq!(after.len(), 1);
    assert!(after.lookup_quad(quad(1, 2, 3).as_ref()).is_some());
}

#[test]
fn transaction_reads_see_pending_changes() {
    let engine = inline_engine();
    let mut tx = engine.transaction();
    tx.insert(quad(1, 2, 3).as_ref());
    tx.insert(quad(1, 2, 4).as_ref());
    tx.commit().expect("commit");

    let mut tx = engine.transaction();
    assert!(tx.remove(quad(1, 2, 3).as_ref()));
    assert!(!tx.remove(quad(1, 2, 3).as_ref()), "already removed");
    assert!(tx.insert(quad(1, 2, 5).as_ref()));
    assert!(!tx.insert(quad(1, 2, 4).as_ref()), "already present");
    let subject = tx.lookup(iri(1).as_ref().into()).unwrap();
    let pattern = QuadPattern {
        subject: Some(subject),
        ..QuadPattern::all()
    };
    let objects: HashSet<Term> = tx
        .quads_for_pattern(&pattern)
        .map(|q| tx.decode(q.object).unwrap())
        .collect();
    assert_eq!(objects, HashSet::from([iri(4).into(), iri(5).into()]));
    assert_eq!(tx.len(), 2);

    // Re-inserting a deleted quad and deleting a fresh insert both cancel out.
    assert!(tx.insert(quad(1, 2, 3).as_ref()));
    assert!(tx.remove(quad(1, 2, 5).as_ref()));
    assert_eq!(tx.pending(), (0, 0));
    let summary = tx.commit().expect("commit");
    assert_eq!(summary.revision, 1, "no net change, no new revision");
}

#[test]
fn dropping_a_transaction_aborts_it() {
    let engine = inline_engine();
    {
        let mut tx = engine.transaction();
        tx.insert(quad(1, 2, 3).as_ref());
    }
    assert!(engine.snapshot().is_empty());
    assert_eq!(engine.stats().revision, 0);
}

#[test]
fn remove_matching_clears_one_graph() {
    let engine = inline_engine();
    let graph = iri(100);
    let mut tx = engine.transaction();
    tx.insert(quad(1, 2, 3).as_ref());
    for n in 0..5 {
        tx.insert(Quad::new(iri(n), iri(2), iri(3), graph.clone()).as_ref());
    }
    tx.commit().expect("commit");

    let mut tx = engine.transaction();
    let graph_id = tx.lookup(graph.as_ref().into()).unwrap();
    assert_eq!(
        tx.remove_matching(&QuadPattern::in_graph(graph_id))
            .unwrap(),
        5
    );
    tx.commit().expect("commit");
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot.named_graphs().count(), 0);
}

/// A charged insert that grows nothing needs no room: one that
/// undoes the transaction's removal of a statement, or of a statement asserted already,
/// succeeds within a budget that the removal alone fills at its peak.
#[test]
fn a_charged_insert_that_grows_nothing_needs_no_room() {
    use std::sync::Arc;
    let engine = inline_engine();
    let statement = quad(1, 2, 3);
    let mut tx = engine.transaction();
    tx.insert(statement.as_ref());
    tx.commit().expect("commit");
    // What the removal alone holds at its peak.
    let alone = Arc::new(nrese_exec::Budget::unlimited());
    let mut tx = engine.transaction();
    tx.charge_pending_to(Arc::clone(&alone)).unwrap();
    assert!(tx.try_remove(statement.as_ref()).unwrap());
    drop(tx);
    let budget = Arc::new(nrese_exec::Budget::new(alone.peak()));
    let mut tx = engine.transaction();
    tx.charge_pending_to(Arc::clone(&budget)).unwrap();
    assert!(
        tx.try_remove(statement.as_ref()).unwrap(),
        "the removal fits"
    );
    assert!(
        tx.try_insert(statement.as_ref()).unwrap(),
        "undoing it needs no room"
    );
    assert!(
        !tx.try_insert(statement.as_ref()).unwrap(),
        "nor does a statement asserted already"
    );
    assert_eq!(tx.pending(), (0, 0));
}

#[test]
fn named_graphs_lists_non_empty_graphs() {
    let engine = inline_engine();
    let mut tx = engine.transaction();
    let graphs = [
        GraphName::from(iri(10)),
        BlankNode::new_unchecked("g").into(),
        iri(11).into(),
    ];
    for graph in &graphs {
        tx.insert(Quad::new(iri(1), iri(2), iri(3), graph.clone()).as_ref());
    }
    tx.insert(quad(1, 2, 3).as_ref());
    tx.commit().expect("commit");

    let snapshot = engine.snapshot();
    let listed: HashSet<_> = snapshot
        .named_graphs()
        .map(|g| snapshot.decode(g).unwrap())
        .collect();
    let expected: HashSet<Term> = HashSet::from([
        iri(10).into(),
        iri(11).into(),
        BlankNode::new_unchecked("g").into(),
    ]);
    assert_eq!(listed, expected);
    let named = QuadPattern {
        graph: GraphSelector::AnyNamed,
        ..QuadPattern::all()
    };
    assert_eq!(snapshot.quads_for_pattern(&named).count(), 3);
}

#[test]
fn readers_are_not_blocked_by_an_open_transaction() {
    let engine = inline_engine();
    let tx = engine.transaction();
    // Would deadlock if snapshots needed the writer slot.
    let snapshot = std::thread::scope(|scope| scope.spawn(|| engine.snapshot()).join().unwrap());
    assert!(snapshot.is_empty());
    drop(tx);
}

#[test]
fn concurrent_readers_only_see_whole_commits() {
    const BATCH: u64 = 7;
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let done = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let engine = engine.clone();
            let done = Arc::clone(&done);
            scope.spawn(move || {
                let mut last_revision = 0;
                while !done.load(Ordering::Acquire) {
                    let snapshot = engine.snapshot();
                    let counted = snapshot.quads_for_pattern(&QuadPattern::all()).count() as u64;
                    assert_eq!(counted, snapshot.len());
                    assert_eq!(counted % BATCH, 0, "saw a partial commit");
                    assert_eq!(counted, snapshot.revision() * BATCH);
                    assert!(
                        snapshot.revision() >= last_revision,
                        "revisions go backwards"
                    );
                    last_revision = snapshot.revision();
                }
            });
        }
        for commit in 0..300 {
            let mut tx = engine.transaction();
            for n in 0..BATCH {
                tx.insert(quad(commit, 0, n).as_ref());
            }
            tx.commit().expect("commit");
        }
        done.store(true, Ordering::Release);
    });
    engine.compact();
    assert_eq!(engine.snapshot().len(), 300 * BATCH);
    let stats = engine.stats();
    assert!(
        stats.runs <= 8,
        "compaction keeps the run count logarithmic: {stats:?}"
    );
}

/// Random terms of every shape, including inline integers and non-canonical lexical forms.
fn random_term(state: &mut u64) -> Term {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let r = *state >> 33;
    match r % 6 {
        0 | 1 => iri(r % 7).into(),
        2 => BlankNode::new_unchecked(format!("b{}", r % 3)).into(),
        3 => Literal::new_typed_literal(format!("{}", r % 4), xsd::INTEGER).into(),
        4 => Literal::new_typed_literal(format!("0{}", r % 2), xsd::INTEGER).into(),
        _ => Literal::new_language_tagged_literal_unchecked(format!("t{}", r % 3), "en").into(),
    }
}

#[test]
fn random_transactions_match_a_model() {
    let engine = Engine::new(EngineConfig::default()).expect("engine");
    let mut model = HashSet::new();
    let mut state = 42u64;
    for _ in 0..200 {
        let mut tx = engine.transaction();
        let mut pending = model.clone();
        let ops = 1 + (random_term(&mut state).to_string().len() % 8);
        for _ in 0..ops {
            let subject: nrese_rdf::NamedOrBlankNode = match random_term(&mut state) {
                Term::Literal(_) | Term::Triple(_) => iri(0).into(),
                Term::NamedNode(n) => n.into(),
                Term::BlankNode(b) => b.into(),
            };
            let graph = if state.is_multiple_of(3) {
                GraphName::DefaultGraph
            } else {
                iri(20 + state % 2).into()
            };
            let q = Quad::new(subject, iri(state % 3), random_term(&mut state), graph);
            if state.is_multiple_of(4) {
                assert_eq!(tx.remove(q.as_ref()), pending.remove(&q));
            } else {
                assert_eq!(tx.insert(q.as_ref()), pending.insert(q));
            }
        }
        assert_eq!(tx.len(), pending.len() as u64);
        if state.is_multiple_of(5) {
            drop(tx); // abort
        } else {
            tx.commit().expect("commit");
            model = pending;
        }
        assert_eq!(all_quads(&engine), model);
    }
}

/// Distinct counts (planner statistics) equal the distinct values among the matches, and
/// the cached estimate follows the data once it drifts.
#[test]
fn distinct_counts_match_the_data() {
    use nrese_engine::ReadModel;
    use nrese_engine::quad::Permutation;

    let engine = inline_engine();
    let mut state = 7u64;
    let mut next = |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) % n
    };
    for round in 0..6 {
        let mut tx = engine.transaction();
        for _ in 0..300 {
            tx.insert(quad(next(200), 1000 + next(3), next(50)).as_ref());
        }
        if round % 2 == 1 {
            for _ in 0..100 {
                tx.remove(quad(next(200), 1000 + next(3), next(50)).as_ref());
            }
        }
        tx.commit().expect("commit");
    }
    let snapshot = engine.snapshot();
    let default = GraphSelector::Exact(nrese_engine::TermId::DEFAULT_GRAPH);
    for p in 1000..1003 {
        let predicate = snapshot.lookup(iri(p).as_ref().into());
        let pattern = QuadPattern {
            subject: None,
            predicate,
            object: None,
            graph: default,
        };
        let matches: Vec<_> = snapshot.quads_for_pattern(&pattern).collect();
        let subjects: HashSet<_> = matches.iter().map(|q| q.subject).collect();
        let objects: HashSet<_> = matches.iter().map(|q| q.object).collect();
        for (permutation, expected) in [
            (Permutation::Gpso, subjects.len()),
            (Permutation::Gpos, objects.len()),
        ] {
            let model = ReadModel::Materialised;
            assert_eq!(
                snapshot.distinct_in(model, &pattern, permutation, &|_| true),
                Ok(Some(expected as u64))
            );
            assert_eq!(
                snapshot.distinct_estimate_in(model, &pattern, permutation, &|_| true),
                Ok(Some(expected as u64))
            );
        }
    }
    let all = QuadPattern {
        subject: None,
        predicate: None,
        object: None,
        graph: default,
    };
    let predicates = |snapshot: &nrese_engine::Snapshot| {
        snapshot
            .distinct_estimate_in(ReadModel::Materialised, &all, Permutation::Gpso, &|_| true)
            .unwrap()
    };
    assert_eq!(predicates(&snapshot), Some(3));
    // More than a quarter more matches: the estimate is recomputed.
    let mut tx = engine.transaction();
    for s in 0..2000 {
        tx.insert(quad(s, 2000 + s % 4, 0).as_ref());
    }
    tx.commit().expect("commit");
    assert_eq!(predicates(&engine.snapshot()), Some(7));
}

/// `exists_in` agrees with `count_in > 0` on random patterns, with and without deletes.
#[test]
fn exists_agrees_with_count() {
    use nrese_engine::ReadModel;

    let engine = inline_engine();
    let mut state = 3u64;
    let mut next = |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) % n
    };
    for round in 0..8 {
        let mut tx = engine.transaction();
        for _ in 0..200 {
            tx.insert(quad(next(60), 1000 + next(4), next(60)).as_ref());
        }
        if round % 3 == 2 {
            for _ in 0..150 {
                tx.remove(quad(next(60), 1000 + next(4), next(60)).as_ref());
            }
        }
        tx.commit().expect("commit");
        let snapshot = engine.snapshot();
        for _ in 0..300 {
            let term = |n: u64, next: &mut dyn FnMut(u64) -> u64| {
                (next(3) > 0)
                    .then(|| snapshot.lookup(iri(n).as_ref().into()))
                    .flatten()
            };
            let pattern = QuadPattern {
                subject: term(next(60), &mut next),
                predicate: term(1000 + next(4), &mut next),
                object: term(next(60), &mut next),
                graph: GraphSelector::Exact(nrese_engine::TermId::DEFAULT_GRAPH),
            };
            let model = ReadModel::Materialised;
            assert_eq!(
                snapshot.exists_in(model, &pattern),
                snapshot.count_in(model, &pattern).at_least() > 0,
                "{pattern:?}"
            );
        }
    }
}

/// An ordinary write shares the version's equality across canonical snapshots even when
/// the aliased assertion in a named graph gives each version its own canonical view.
#[test]
fn canonical_snapshots_share_equality_after_an_ordinary_write() {
    let engine = inline_engine();
    let mut tx = engine.transaction();
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let same_as_id = tx.intern(same_as.as_ref().into());
    tx.read_equality_as(Some(same_as_id));
    tx.insert(quad(1, 2, 3).as_ref());
    tx.insert(Quad::new(iri(4), same_as, iri(1), GraphName::DefaultGraph).as_ref());
    tx.insert(Quad::new(iri(4), iri(2), iri(3), iri(5)).as_ref());
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    tx.insert(quad(6, 2, 3).as_ref());
    let before = tx.base().with_canonical_equality();
    let after = tx.pending_snapshot().with_canonical_equality();
    assert!(before.shares_equality(&after));
    assert!(!tx.base().shares_equality(&before));
}

/// Without an equality reading, neither the version nor the answer mode changes expansion.
#[test]
fn snapshots_without_an_equality_reading_share_the_same_expansion() {
    let before = inline_engine().snapshot();
    let after = inline_engine().snapshot().with_canonical_equality();
    assert!(before.shares_equality(&after));
}

/// A commit gate can compare the pending snapshot with the base only at a stable reading.
#[cfg(debug_assertions)]
#[test]
fn a_validation_snapshot_requires_the_base_equality_reading() {
    let engine = inline_engine();
    let mut tx = engine.transaction();
    let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let same_as_id = tx.intern(same_as.as_ref().into());
    tx.read_equality_as(Some(same_as_id));
    tx.insert(Quad::new(iri(1), same_as, iri(2), GraphName::DefaultGraph).as_ref());
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    assert!(
        tx.base()
            .shares_equality(&tx.pending_snapshot_for_validation())
    );
    tx.read_equality_as(None);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tx.pending_snapshot_for_validation();
        }))
        .is_err(),
        "changing the transaction reading must trip the gate's debug assertion"
    );
}

/// A transaction's pending snapshot is exactly what its commit then publishes, in every
/// read model: asserted and inferred inserts and deletes, a statement asserted that was
/// inferred, terms interned by the transaction.
#[test]
fn a_pending_snapshot_is_what_the_commit_publishes() {
    use nrese_engine::{EncodedTriple, ReadModel};
    let mut state: u64 = 7;
    let mut next = |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) % n
    };
    for _ in 0..40 {
        let engine = Engine::new(EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for _ in 0..30 {
            tx.insert(quad(next(6), next(3), next(6)).as_ref());
        }
        for _ in 0..10 {
            let q = quad(next(6), next(3), next(6));
            let t = EncodedTriple::new(
                tx.intern(q.subject.as_ref().into()),
                tx.intern(q.predicate.as_ref().into()),
                tx.intern(q.object.as_ref()),
            );
            tx.insert_inferred(t);
        }
        tx.commit().unwrap();
        let mut tx = engine.transaction();
        for _ in 0..15 {
            let q = quad(next(8), next(3), next(8));
            match next(4) {
                0 => {
                    tx.remove(q.as_ref());
                }
                1 => {
                    let t = EncodedTriple::new(
                        tx.intern(q.subject.as_ref().into()),
                        tx.intern(q.predicate.as_ref().into()),
                        tx.intern(q.object.as_ref()),
                    );
                    if next(2) == 0 {
                        tx.insert_inferred(t);
                    } else {
                        tx.remove_inferred(t);
                    }
                }
                _ => {
                    tx.insert(q.as_ref());
                }
            }
        }
        let quads = |snapshot: &nrese_engine::Snapshot, model: ReadModel| -> Vec<String> {
            let mut out: Vec<String> = snapshot
                .quads_for_pattern_in(model, &QuadPattern::all())
                .map(|q| format!("{:?}", snapshot.decode_quad(q)))
                .collect();
            out.sort();
            out
        };
        let pending = tx.pending_snapshot();
        let before: Vec<Vec<String>> = [
            ReadModel::Asserted,
            ReadModel::Inferred,
            ReadModel::Materialised,
        ]
        .map(|m| quads(&pending, m))
        .into();
        let counts: Vec<u64> = [
            ReadModel::Asserted,
            ReadModel::Inferred,
            ReadModel::Materialised,
        ]
        .map(|m| pending.len_in(m))
        .into();
        tx.commit().unwrap();
        let committed = engine.snapshot();
        let after: Vec<Vec<String>> = [
            ReadModel::Asserted,
            ReadModel::Inferred,
            ReadModel::Materialised,
        ]
        .map(|m| quads(&committed, m))
        .into();
        assert_eq!(before, after);
        let committed_counts: Vec<u64> = [
            ReadModel::Asserted,
            ReadModel::Inferred,
            ReadModel::Materialised,
        ]
        .map(|m| committed.len_in(m))
        .into();
        assert_eq!(counts, committed_counts);
    }
}

/// A speculative transaction reads its own pending changes without the writer slot: a
/// writer commits while it is open (with the slot held this would wait for ever), it
/// never sees that commit's data in its own base, and it can't commit (the audit of
/// 2 October: client-transaction reads stalled every writer).
#[test]
fn speculative_transactions_leave_the_writer_slot_free() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut speculative = engine.speculative(Arc::new(nrese_exec::Budget::unlimited()));
    speculative.try_insert(quad(1, 2, 3).as_ref()).unwrap();
    let pending = speculative.pending_snapshot().unwrap();
    let mut writer = engine.transaction();
    writer.insert(quad(4, 5, 6).as_ref());
    writer
        .commit()
        .expect("a writer commits while a speculative transaction is open");
    let latest = all_quads(&engine);
    assert!(latest.contains(&quad(4, 5, 6)));
    assert!(
        !latest.contains(&quad(1, 2, 3)),
        "speculative changes stay in it"
    );
    let seen: HashSet<Quad> = pending
        .quads_for_pattern(&QuadPattern::all())
        .map(|q| pending.decode_quad(q).unwrap())
        .collect();
    assert!(seen.contains(&quad(1, 2, 3)));
    assert!(
        !seen.contains(&quad(4, 5, 6)),
        "its base is the snapshot it started from"
    );
    // It can't commit: a private transaction has no commit, by type (its doc test).
    drop(speculative);
}
