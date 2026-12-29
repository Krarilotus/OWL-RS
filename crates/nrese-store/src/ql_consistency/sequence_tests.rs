//! Compare the maintained assessment with a fresh read of every generated batch.

#[path = "denial_sequences_tests.rs"]
mod denial_sequences;
#[path = "sequence_tests/generate_tests.rs"]
mod generate;

use super::*;
use nrese_rdf::NamedNodeRef;

#[test]
fn product_matches_fresh_over_generated_sequences() {
    replay(32, 2, 40, crate::config::DEFAULT_QL_HUB_DEGREE);
}

#[test]
#[ignore = "full 102,000-batch differential"]
fn product_matches_fresh_over_full_generated_sequences() {
    replay(5000, 100, 1000, crate::config::DEFAULT_QL_HUB_DEGREE);
}

#[test]
#[ignore = "full differential with a low hub bound"]
fn product_matches_fresh_over_full_generated_sequences_with_small_hubs() {
    replay(5000, 100, 1000, 4);
}

fn replay(mixed: usize, deletions: usize, shortcut_floor: usize, hub_degree: usize) {
    let config = crate::StoreConfig {
        ql_hub_degree: hub_degree,
        ..crate::StoreConfig::in_memory()
    };
    let (mut batches, mut local_writes, mut shortcuts) = (0, 0, 0);
    let (mut fresh_reads, mut fresh_with_witness) = (0, 0);
    let mut declined_local = BTreeMap::<_, usize>::new();
    let budget = Budget::unlimited();
    let questions = tests::raw_quads(":x a :A, :C, :D ; :p :y ; :d 1 .")
        .into_iter()
        .map(nrese_rdf::Triple::from)
        .collect::<Vec<_>>();
    for (stream, count, deletion_only) in [(3, mixed, false), (4, deletions, true)] {
        for index in 0..count {
            let seed = generate::seed(stream, index);
            let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
            let mut previous: Option<Arc<QlAssessment>> = None;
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
                let publication = tx.asserted_identity_after();
                let prepare = |mut next: QlAssessment| {
                    next.bind(publication);
                    Arc::new(next)
                };
                let fresh =
                    prepare(decide_with_config(&pending, binding(), &config, None).unwrap());
                let reference =
                    prepare(stored::reference(&pending, binding(), &config, None).unwrap());
                let next = match previous {
                    Some(base) if unresolved == base.unresolved => {
                        if base.unchanged(&tx, &|| false, None).unwrap() {
                            base.for_publication(publication).unwrap()
                        } else if let Some(next) =
                            base.maintain(&tx, publication, &|| false, None).unwrap()
                        {
                            local_writes += 1;
                            if let Decision::Undecided(UndecidedBasis::NoCheckedModel(decline)) =
                                &base.decision
                            {
                                use singleton::Decline;
                                let has_model = base
                                    .state
                                    .as_ref()
                                    .is_some_and(|state| state.model.is_some());
                                let kind = match decline {
                                    Decline::Schema => "schema",
                                    Decline::Assertion if has_model => "individual_difference",
                                    Decline::Assertion => "assertion",
                                    Decline::UnreadableData => "unreadable_data",
                                    Decline::Ineligible => "ineligible",
                                    Decline::Identity => "identity",
                                    Decline::Values => "values",
                                };
                                *declined_local.entry(kind).or_default() += 1;
                            }
                            shortcuts += usize::from(
                                base.supports.is_empty()
                                    && tx.inserted().next().is_none()
                                    && tx.deleted().next().is_some(),
                            );
                            prepare(next)
                        } else if let Some(invalid) =
                            base.invalid_after(&tx, &|| false, None).unwrap()
                        {
                            fresh_with_witness += 1;
                            prepare(
                                decide_with_config(&pending, binding(), &config, Some(invalid))
                                    .unwrap(),
                            )
                        } else {
                            fresh_reads += 1;
                            Arc::clone(&fresh)
                        }
                    }
                    _ => {
                        fresh_reads += usize::from(batch != 0);
                        Arc::clone(&fresh)
                    }
                };
                let same = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fresh.assert_reference(&reference, &pending);
                    next.assert_reference(&reference, &pending);
                    fresh.assert_questions(&reference, &pending, &questions);
                    next.assert_questions(&reference, &pending, &questions);
                    assert_oracle(&next, &pending, binding());
                }));
                assert!(same.is_ok(), "seed {seed}, batch {batch}");
                tx.commit().unwrap();
                if let Decision::Singleton(model) = &next.decision {
                    let at = engine.snapshot();
                    assert!(
                        model.is_at(at.asserted_identity()),
                        "seed {seed}, batch {batch}"
                    );
                    assert!(
                        singleton::replay::verifies(&at, model),
                        "seed {seed}, batch {batch}"
                    );
                }
                previous = Some(next);
                batches += usize::from(batch != 0);
            }
        }
    }
    println!(
        "sequences={} batches={batches} fact_local={local_writes} declined_local={declined_local:?} fresh={fresh_reads} fresh_with_witness={fresh_with_witness} shortcuts={shortcuts}",
        mixed + deletions
    );
    assert_eq!(batches, (mixed + deletions) * 20);
    assert!(
        local_writes > shortcuts && fresh_with_witness > 0,
        "replay must exercise local inserts and fresh reads"
    );
    assert!(
        shortcuts >= shortcut_floor,
        "replay must exercise the deletion shortcut"
    );
}

pub(super) fn assert_oracle(assessment: &QlAssessment, at: &Snapshot, binding: Binding<'_>) {
    let (ontology, statements) =
        source::read_ql_premise(at, binding.budget, &Treatments::default(), &|| false).unwrap();
    let decode = |id| at.decode(id);
    let name = |term| match decode(TermId::from_raw(term)).unwrap() {
        RdfTerm::NamedNode(iri) => iri.into_string(),
        term => term.to_string(),
    };
    let admit = admission::Admit {
        scratch: binding.budget,
        room: None,
    };
    let (reading, _) = admission::read(&ontology, &name, &|| false, &OwlValues, admit).unwrap();
    let guard =
        maintenance::Guard::new(&ontology, &statements, reading.unstable, &decode, |name| {
            at.lookup(name.into())
        });
    let clauses: Vec<_> = reading.premises.iter().flat_map(|p| &p.clauses).collect();
    let compiled =
        kernel::Compiled::with_declarations(&clauses, guard.declared_properties(), &|| false)
            .unwrap();
    let mut oracle = kernel::Oracle::default();
    for clause in clauses {
        oracle.add(clause);
    }
    let mut expected = KeySupports::new();
    let mut countdown = kernel::Countdown::new(&|| false).unwrap();
    compiled.schema_keys(&mut expected, &mut countdown).unwrap();
    oracle
        .all_keys(&compiled, &mut expected, &|| false, |_, _| {})
        .unwrap();
    assert_eq!(assessment.supports, expected);
}

/// Every generated spelling denotes 1. Class and annotation edits cannot
/// change that row, and removing copies cannot make the functional row larger.
#[test]
fn positive_sequences_keep_the_singleton() {
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    for seed in 0..8 {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut previous: Option<Arc<QlAssessment>> = None;
        for (batch, change) in generate::positive_sequence(seed).into_iter().enumerate() {
            let mut tx = engine.transaction();
            for (insert, quad) in change.changes {
                if insert {
                    tx.insert(quad.as_ref());
                } else {
                    tx.remove(quad.as_ref());
                }
            }
            let publication = tx.asserted_identity_after();
            let mut fresh = decide(&tx.pending_snapshot(), binding(), &|| false).unwrap();
            fresh.bind(publication);
            let fresh = Arc::new(fresh);
            let next = match previous {
                Some(base) if base.unchanged(&tx, &|| false, None).unwrap() => {
                    base.for_publication(publication).unwrap()
                }
                Some(base) => Arc::new(
                    base.maintain(&tx, publication, &|| false, None)
                        .unwrap()
                        .expect("the fixed-schema batch uses the maintained model"),
                ),
                None => Arc::clone(&fresh),
            };
            next.assert_fresh(&fresh);
            tx.commit().unwrap();
            let Decision::Singleton(model) = &next.decision else {
                panic!("expected the singleton at seed {seed}, batch {batch}");
            };
            assert!(
                singleton::replay::verifies(&engine.snapshot(), model),
                "seed {seed}, batch {batch}"
            );
            previous = Some(next);
        }
    }
}
