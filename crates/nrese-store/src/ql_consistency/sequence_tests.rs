//! Compare the maintained assessment with a fresh read of every generated batch.

mod generate;

use super::*;
use nrese_rdf::NamedNodeRef;

#[test]
fn product_matches_fresh_over_generated_sequences() {
    replay(32, 2, 40);
}

#[test]
#[ignore = "full 102,000-batch differential"]
fn product_matches_fresh_over_full_generated_sequences() {
    replay(5000, 100, 1000);
}

fn replay(mixed: usize, deletions: usize, shortcut_floor: usize) {
    let (mut batches, mut local_writes, mut shortcuts, mut fresh_reads) = (0, 0, 0, 0);
    let budget = Budget::unlimited();
    for (stream, count, deletion_only) in [(3, mixed, false), (4, deletions, true)] {
        for index in 0..count {
            let seed = generate::seed(stream, index);
            let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
            let mut previous: Option<QlAssessment> = None;
            for (batch, change) in generate::sequence(seed, deletion_only)
                .into_iter()
                .enumerate()
            {
                let mut tx = engine.transaction();
                let unresolved = change
                    .missing_import
                    .then(|| {
                        tx.intern(NamedNodeRef::new_unchecked("http://example.com/imported").into())
                    })
                    .into_iter()
                    .collect::<BTreeSet<_>>();
                for (add, quad) in change.changes {
                    if add {
                        tx.insert(quad.as_ref());
                    } else {
                        tx.remove(quad.as_ref());
                    }
                }
                let binding = || Binding {
                    budget: &budget,
                    unresolved: &unresolved,
                    custom_rules: false,
                };
                let pending = tx.pending_snapshot();
                let fresh = decide(&pending, binding(), &|| false).unwrap();
                let next = match previous {
                    Some(base) if unresolved == base.unresolved => {
                        if base.unchanged(&tx, &|| false).unwrap() {
                            base
                        } else if let Some(next) = base.maintain(&tx, &|| false).unwrap() {
                            local_writes += 1;
                            shortcuts += usize::from(
                                base.verdict == Verdict::Consistent
                                    && tx.inserted().next().is_none()
                                    && tx.deleted().next().is_some(),
                            );
                            next
                        } else if let Some(invalid) = base.invalid_after(&tx, &|| false).unwrap() {
                            fresh_reads += 1;
                            decide_from_witness(&pending, binding(), &|| false, invalid).unwrap()
                        } else {
                            decide(&pending, binding(), &|| false).unwrap()
                        }
                    }
                    _ => decide(&pending, binding(), &|| false).unwrap(),
                };
                let same = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    next.assert_fresh(&fresh);
                }));
                assert!(same.is_ok(), "seed {seed}, batch {batch}");
                previous = Some(next);
                tx.commit().unwrap();
                batches += usize::from(batch != 0);
            }
        }
    }
    println!(
        "sequences={} batches={batches} fact_local={local_writes} fresh_with_witness={fresh_reads} shortcuts={shortcuts}",
        mixed + deletions
    );
    assert_eq!(batches, (mixed + deletions) * 20);
    assert!(
        local_writes > shortcuts && fresh_reads > 0,
        "replay must exercise local inserts and fresh reads"
    );
    assert!(
        shortcuts >= shortcut_floor,
        "replay must exercise the deletion shortcut"
    );
}
