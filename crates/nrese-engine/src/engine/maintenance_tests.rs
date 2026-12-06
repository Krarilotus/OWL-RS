use std::sync::mpsc;
use std::time::{Duration, Instant};

use nrese_rdf::{GraphName, Literal, NamedNode, Quad};

use super::{CompactionPolicy, DurabilityConfig, Engine, EngineConfig};
use crate::EngineResult;
use crate::fault_points::MaintenancePanic;

const DEADLINE: Duration = Duration::from_secs(10);

fn config(checkpoint_after_wal_bytes: u64) -> EngineConfig {
    EngineConfig {
        compaction: CompactionPolicy {
            inline_entry_limit: 0,
            ..CompactionPolicy::default()
        },
        durability: DurabilityConfig {
            checkpoint_after_wal_bytes,
            ..DurabilityConfig::default()
        },
        ..EngineConfig::default()
    }
}

fn commit(engine: &Engine, n: u32) {
    let mut tx = engine.transaction();
    let quad = Quad::new(
        NamedNode::new_unchecked(format!("http://example.org/s{n}")),
        NamedNode::new_unchecked("http://example.org/p"),
        Literal::new_simple_literal("value"),
        GraphName::DefaultGraph,
    );
    tx.insert(quad.as_ref());
    tx.commit().expect("commit");
}

fn bounded_settle(engine: &Engine) -> EngineResult<()> {
    let (answer, answered) = mpsc::sync_channel(1);
    let engine = engine.clone();
    std::thread::spawn(move || {
        let _ = answer.send(engine.settle());
    });
    answered
        .recv_timeout(DEADLINE)
        .expect("settle gave no answer after maintenance ended")
}

fn stops_after_panic(step: &'static str, checkpoint_threshold: u64, commits: u32) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config(checkpoint_threshold)).unwrap();
    let fault = MaintenancePanic::arm(dir.path(), step);
    for n in 0..commits {
        commit(&engine, n);
    }
    fault.wait(DEADLINE);

    let answer = bounded_settle(&engine).expect_err("settle reported success");
    assert_eq!(answer.to_string(), format!("maintenance ended: {step}"));
    let worker = engine
        .inner
        .worker
        .as_ref()
        .unwrap()
        .thread
        .as_ref()
        .unwrap();
    let deadline = Instant::now() + DEADLINE;
    while !worker.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(worker.is_finished(), "the worker survived the panic");

    commit(&engine, commits);
    assert_eq!(
        bounded_settle(&engine).unwrap_err().to_string(),
        answer.to_string()
    );
    assert_eq!(
        engine.maintenance_error().unwrap().to_string(),
        answer.to_string()
    );
    assert_eq!(engine.stats().checkpoints, 0);
    assert_eq!(engine.stats().compactions, 0);
}

/// Spec: the maintenance worker contract says a checkpoint panic ends the worker and
/// settle reports that checkpoint, including after another commit.
#[test]
fn maintenance_checkpoint_panic_is_reported_and_the_worker_stops() {
    stops_after_panic("checkpoint", 1, 1);
}

/// Spec: the maintenance worker contract says a compaction panic ends the worker and
/// settle reports that compaction, including after another commit.
#[test]
fn maintenance_compaction_panic_is_reported_and_the_worker_stops() {
    stops_after_panic("compaction", u64::MAX, 2);
}

/// A mapped checkpoint of a store holding one statement `(s, s, s)` in the default graph,
/// asserted where `asserted`, else inferred (no asserted run), during whose writing a
/// statement is committed into a named graph. Then the store holds both statements: the
/// named one in its graph, and `asserted` ones in all.
fn named_commit_while_a_checkpoint_is_written(asserted: bool) {
    use crate::durability::fault::{CHECKPOINT_CUT, CheckpointCut};
    use crate::quad::{EncodedTriple, GraphSelector, QuadPattern};

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(
        dir.path(),
        EngineConfig {
            background_maintenance: false,
            ..config(u64::MAX)
        },
    )
    .unwrap();
    let mut tx = engine.transaction();
    let s = tx.intern(
        NamedNode::new_unchecked("http://example.org/s")
            .as_ref()
            .into(),
    );
    let statement = EncodedTriple::new(s, s, s);
    match asserted {
        true => assert!(tx.insert_encoded(statement.in_default_graph())),
        false => assert!(tx.insert_inferred(statement)),
    }
    tx.commit().expect("commit");
    let graph = NamedNode::new_unchecked("http://example.org/g");
    let writer = engine.clone();
    let named = graph.clone();
    let mut written = false;
    CHECKPOINT_CUT.set(Some(Box::new(move |at| {
        if at == CheckpointCut::BeforeRename && !written {
            written = true;
            let mut tx = writer.transaction();
            let quad = Quad::new(
                NamedNode::new_unchecked("http://example.org/s"),
                NamedNode::new_unchecked("http://example.org/p"),
                Literal::new_simple_literal("value"),
                GraphName::NamedNode(named.clone()),
            );
            assert!(tx.insert(quad.as_ref()));
            tx.commit().expect("the named commit");
        }
        Ok(())
    })));
    let checkpointed = engine.checkpoint();
    CHECKPOINT_CUT.set(None);
    assert_eq!(checkpointed.expect("checkpoint"), 1);

    let snapshot = engine.snapshot();
    let g = snapshot
        .lookup(graph.as_ref().into())
        .expect("the graph's id");
    let in_graph = QuadPattern {
        graph: GraphSelector::Exact(g),
        ..QuadPattern::all()
    };
    assert_eq!(snapshot.quads_for_pattern(&in_graph).count(), 1);
    assert_eq!(
        snapshot.len_in(super::ReadModel::Asserted),
        1 + u64::from(asserted),
        "the named statement, and the default one if asserted"
    );
}

/// Spec: a checkpoint served from its mapped file replaces only the runs it covers, and
/// a checkpoint of an asserted index without runs covers none (`serve_mapped`). So a
/// statement committed into a named graph while that checkpoint is written stays the
/// store's only asserted statement once the checkpoint is served.
#[test]
fn a_checkpoint_of_no_asserted_runs_keeps_a_named_statement_committed_meanwhile() {
    named_commit_while_a_checkpoint_is_written(false);
}

/// Spec: as above, where the checkpoint holds asserted runs of the default graph: a
/// checkpoint replaces only a captured prefix still present in its recorded layout, and
/// here both statements stay visible.
#[test]
fn a_checkpoint_of_default_runs_keeps_a_named_statement_committed_meanwhile() {
    named_commit_while_a_checkpoint_is_written(true);
}

/// Spec: settle waits for requested maintenance, so a successful background checkpoint
/// is written before settle returns.
#[test]
fn maintenance_settle_waits_for_a_successful_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), config(1)).unwrap();
    commit(&engine, 0);
    bounded_settle(&engine).unwrap();
    assert_eq!(engine.stats().checkpoints, 1);
}
