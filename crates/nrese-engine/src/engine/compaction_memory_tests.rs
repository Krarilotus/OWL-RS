//! `budgets.compaction_memory` through the engine ([`EngineConfig::compaction_memory`]).
//! Below its floor (1 byte) merges still happen and build the same runs: the answers, and
//! under a serial schedule the merges and run counts, are an engine's without it. The merges
//! of a commit, of the background and asked for ([`Engine::compact`]) are counted below the
//! floor; those of the open's replay write a warning line each instead.

use std::collections::BTreeSet;
use std::time::Duration;

use nrese_rdf::{GraphName, NamedNode, Quad};

use super::{CompactionPolicy, Engine, EngineConfig};
use crate::fault_points::{MaintenancePanic, below_floor_warnings};
use crate::quad::{EncodedQuad, QuadPattern};

fn statement(n: u32) -> Quad {
    let node = |name: String| NamedNode::new_unchecked(name);
    let graph = match n % 3 {
        0 => GraphName::DefaultGraph,
        g => GraphName::NamedNode(node(format!("http://example.org/g{g}"))),
    };
    Quad::new(
        node(format!("http://example.org/s{n}")),
        node("http://example.org/p".to_owned()),
        node(format!("http://example.org/o{}", n % 7)),
        graph,
    )
}

/// 30 commits, alternating: one inserts 64 statements, the next deletes every third of them.
fn alternate(engine: &Engine) {
    for round in 0..30u32 {
        let first = round / 2 * 64;
        let mut tx = engine.transaction();
        for n in first..first + 64 {
            match round % 2 {
                0 => tx.insert(statement(n).as_ref()),
                _ if n.is_multiple_of(3) => tx.remove(statement(n).as_ref()),
                _ => false,
            };
        }
        tx.commit().unwrap();
    }
}

fn answers(engine: &Engine) -> BTreeSet<EncodedQuad> {
    engine
        .snapshot()
        .quads_for_pattern(&QuadPattern::all())
        .collect()
}

fn config(memory: Option<u64>) -> EngineConfig {
    EngineConfig {
        background_maintenance: false,
        compaction_memory: memory,
        ..EngineConfig::default()
    }
}

/// With the worker off every commit merges inline. Below the floor, an engine's commits
/// answer, merge and keep their runs as an engine's without the setting, and each merge is
/// counted below the floor, with its floor. Reopened, both replay their logs to the same
/// answers and runs, and a point-in-time restore of the log reaches the same revision and
/// answers. In both, each of the replay's merges below the floor (more than one) writes
/// exactly one warning line, and none is counted.
#[test]
fn below_the_floor_commits_merge_and_replay_as_without_the_setting() {
    if !nrese_exec::measure::alone() {
        return;
    }
    let (below, unset) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (merges, revision) = {
        let (set, plain) = (
            Engine::open(below.path(), config(Some(1))).unwrap(),
            Engine::open(unset.path(), config(None)).unwrap(),
        );
        alternate(&set);
        alternate(&plain);
        assert_eq!(answers(&set), answers(&plain));
        let (stats, plain) = (set.stats(), plain.stats());
        assert!(plain.compactions > 0, "no merge");
        assert_eq!(
            (stats.compactions, stats.runs, stats.revision),
            (plain.compactions, plain.runs, plain.revision),
            "merges, runs and revision"
        );
        assert_eq!(stats.compaction_memory, Some(1));
        assert_eq!(
            stats.compactions_below_floor, stats.compactions,
            "every merge is below a floor of more than a byte"
        );
        assert!(stats.compaction_floor_bytes > 1);
        assert_eq!(
            (plain.compaction_memory, plain.compactions_below_floor),
            (None, 0)
        );
        (stats.compactions_below_floor, stats.revision)
    };
    assert!(merges > 1, "the replay needs more than one merge: {merges}");
    // No checkpoint was written (the worker is off and the log is small), so a replay of the
    // log starts from nothing and merges as the commits did, one commit at a time.
    let restored = tempfile::tempdir().unwrap();
    let wal = restored.path().join("wal");
    std::fs::create_dir_all(&wal).unwrap();
    for segment in std::fs::read_dir(below.path().join("wal")).unwrap() {
        let segment = segment.unwrap().path();
        if segment
            .extension()
            .is_some_and(|extension| extension == "wal")
        {
            std::fs::copy(&segment, wal.join(segment.file_name().unwrap())).unwrap();
        }
    }
    let ((lock, at, _), restore_warnings) = below_floor_warnings(|| {
        crate::StoreLock::acquire(restored.path())
            .unwrap()
            .recover_restore(crate::DurabilityConfig::default(), Some(1))
            .unwrap()
    });
    drop(lock);
    let (set, reopen_warnings) =
        below_floor_warnings(|| Engine::open(below.path(), config(Some(1))).unwrap());
    let (plain, unset_warnings) =
        below_floor_warnings(|| Engine::open(unset.path(), config(None)).unwrap());
    assert_eq!(
        (set.stats().revision, plain.stats().revision),
        (revision, revision),
        "the reopened revisions"
    );
    assert_eq!(answers(&set), answers(&plain));
    assert_eq!(
        set.stats().runs,
        plain.stats().runs,
        "runs after the replay"
    );
    assert_eq!(
        set.stats().compactions_below_floor,
        0,
        "the replay's merges were counted"
    );
    assert_eq!(at, revision, "the restore's revision");
    let restored = Engine::open(restored.path(), config(None)).unwrap();
    assert_eq!(answers(&restored), answers(&plain), "the restore's answers");
    assert_eq!(
        unset_warnings,
        Vec::<String>::new(),
        "the unset reopen wrote a warning line"
    );
    for (recovery, warnings) in [("reopen", reopen_warnings), ("restore", restore_warnings)] {
        assert_eq!(
            warnings.len() as u64,
            merges,
            "{recovery}: one warning line per merge of the replay: {warnings:#?}"
        );
        for warning in &warnings {
            assert!(
                warning.contains("budgets.compaction_memory is 1 bytes"),
                "{recovery}: {warning}"
            );
        }
    }
}

/// With the worker on, below the floor the answers are an engine's without the setting. A
/// merge asked for ([`Engine::compact`]), where the worker stopped before its own, is
/// counted below the floor.
#[test]
fn below_the_floor_an_asked_merge_counts_and_the_answers_are_alike() {
    let (below, unset) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let config = |memory| EngineConfig {
        background_maintenance: true,
        compaction: CompactionPolicy {
            inline_entry_limit: 0,
            ..CompactionPolicy::default()
        },
        compaction_memory: memory,
        ..EngineConfig::default()
    };
    let set = Engine::open(below.path(), config(Some(1))).unwrap();
    let plain = Engine::open(unset.path(), config(None)).unwrap();
    let stopped = MaintenancePanic::arm(below.path(), "compaction");
    alternate(&set);
    alternate(&plain);
    stopped.wait(Duration::from_secs(10));
    assert_eq!(set.stats().compactions, 0, "the worker merged");
    set.compact();
    plain.compact();
    let stats = set.stats();
    assert!(stats.compactions > 0, "the asked merge merged nothing");
    assert_eq!(stats.compactions_below_floor, stats.compactions);
    assert_eq!(answers(&set), answers(&plain));
}
