//! A store's directory is its process's until the store is closed (`docs/ops/server-setup.md`,
//! "locked by another process": the hold is released when it closes the store), and it is closed
//! with its last handle. What still reads a snapshot of it keeps neither the directory nor its
//! data from being used.

use std::path::Path;

use nrese_store::{ReadModel, StoreConfig, StoreService};

use crate::support::Writes as _;

fn open(dir: &Path) -> StoreService {
    StoreService::new(StoreConfig {
        // A checkpoint is due after every commit: the last one may still be written, by the
        // store's own thread, when its last handle goes.
        checkpoint_after_wal_bytes: 1,
        ..StoreConfig::on_disk(dir)
    })
    .expect("the directory is free")
}

/// The statements `snapshot` reads, in N-Quads, sorted.
fn statements(snapshot: &nrese_engine::Snapshot) -> Vec<String> {
    let mut quads: Vec<String> = snapshot
        .quads_for_pattern_in(ReadModel::Asserted, &nrese_engine::QuadPattern::all())
        .map(|quad| snapshot.decode_quad(quad).expect("a statement").to_string())
        .collect();
    quads.sort_unstable();
    quads
}

/// Spec: in one process, twenty times: a store is written, a snapshot of it is kept, every handle
/// is dropped, and the directory opens again at once with everything written. The kept
/// snapshots, whose checkpoint files are mapped and since replaced, still read what they did.
#[test]
fn a_store_opens_again_while_a_snapshot_of_it_is_read() {
    let dir = tempfile::tempdir().expect("dir");
    let mut kept = Vec::new();
    let mut written: Vec<String> = Vec::new();
    for round in 0..20 {
        let store = open(dir.path());
        assert_eq!(
            statements(&store.read_snapshot(None).expect("a snapshot")),
            written,
            "round {round}"
        );
        let another = store.clone();
        for part in 0..2 {
            let statement = format!("<urn:s{round:02}> <urn:p{part}> \"value {round}\"");
            another
                .execute_update_str(&format!("INSERT DATA {{ {statement} }}"))
                .expect("written");
            written.push(statement);
            if part == 0 {
                let snapshot = store.read_snapshot(None).expect("a snapshot");
                kept.push((snapshot, written.clone()));
            }
        }
    }
    for (snapshot, then) in &kept {
        assert_eq!(&statements(snapshot), then);
    }
}
