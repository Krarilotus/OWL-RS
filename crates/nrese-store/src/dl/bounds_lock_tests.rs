//! U1's locks never wait for Rayon work (invariants U1-I, U1-B, U1-S).
//! A lock held across a commit's change or a read's build, which
//! run on the global pool, closes a cycle with every pool worker that waits for it; a read of a
//! built revision never waits for either.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::seam::{self, Point};
use super::*;
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig,
};
use nrese_engine::QuadPattern;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

#[path = "bounds_end_tests.rs"]
mod end_tests;

/// Not OWL 2 RL (an existential on the right), so U1 is compiled; a few classes, so the
/// taxonomy's waves have more than one class; 32 members, so a change has parallel parts.
const SCHEMA: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
     INSERT DATA {
       :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] .
       :B rdfs:subClassOf [ owl:unionOf ( :C :D ) ] .
       :C rdfs:subClassOf :E . :D rdfs:subClassOf :E . :F rdfs:subClassOf :A .
     }";

fn members(n: usize) -> String {
    let mut data = String::from("PREFIX : <urn:test:> INSERT DATA {");
    for i in 0..n {
        data.push_str(&format!(" :a{i} a :A ."));
    }
    data.push('}');
    data
}

fn update(pipeline: &MutationPipeline, text: &str) {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(text)),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .expect("the update commits");
}

/// A store under `owl2-dl` and its pipeline, with the schema and its members committed.
fn pipeline() -> (Arc<StoreService>, MutationPipeline) {
    pipeline_with(StoreConfig::in_memory())
}

fn pipeline_with(config: StoreConfig) -> (Arc<StoreService>, MutationPipeline) {
    let store = Arc::new(StoreService::new(config).unwrap());
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    update(&pipeline, SCHEMA);
    update(&pipeline, &members(32));
    (store, pipeline)
}

/// A store whose data no commit of the pipeline wrote: U1 is built by the first read.
/// `n` members: from 8,192 (about 17,000 facts of U1 and L) a view's runs are built in
/// parallel (`index::run::PARALLEL_BUILD_THRESHOLD`, 16,384 quads).
fn unbuilt(n: usize) -> Arc<StoreService> {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    store.update_str_ungated(SCHEMA).unwrap();
    store.update_str_ungated(&members(n)).unwrap();
    store
}

/// U1's facts with its own terms (Skolem constants, fresh classes) as one name, each kept
/// with its count: their numbering follows the clauses', which a commit's assertions shift
/// (as `tests/it/dl/bounds.rs`'s `canonical` has it), so U1 maintained and U1 afresh name
/// them differently; a lost or extra fact still shows.
fn canonical(facts: &[[String; 3]]) -> Vec<([String; 3], usize)> {
    let mut out = std::collections::BTreeMap::new();
    for fact in facts {
        let own = |t: &str| t.strip_prefix('<').is_some_and(nrese_dl::internal::is_made);
        let key = fact.clone().map(|t| match own(&t) {
            true => "<U1's own>".to_owned(),
            false => t,
        });
        *out.entry(key).or_insert(0) += 1;
    }
    out.into_iter().collect()
}

const DELETE: &str = "PREFIX : <urn:test:> DELETE DATA { :a0 a :A . :a1 a :A . :a2 a :A . }";

/// A maintained read doesn't hold the bounds state across probes of its snapshot.
#[test]
fn a_read_uses_the_published_eligible_program_facts() {
    use std::fmt::Write as _;

    const MEMBERS: usize = 128;
    let (store, pipeline) = pipeline();
    let mut data = String::from(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA { :M a owl:Class .",
    );
    for i in 0..MEMBERS {
        write!(
            data,
            " :m{i} a :M , [ owl:complementOf [ owl:complementOf :M ] ] ."
        )
        .unwrap();
    }
    data.push('}');
    update(&pipeline, &data);
    let before = report(&store);
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :a0 a :F . }");

    let (total, locked) = seam::count_probes(&store, || {
        let after = report(&store);
        assert!(after.revision > before.revision, "{after:?}");
        assert_eq!(after.last, "delta", "{after:?}");
        assert_eq!(after.unavailable, None, "{after:?}");
    });
    eprintln!("{total} snapshot probes, {locked} under the bounds state lock");
    assert_eq!(total, 0, "the read recomputed eligible facts");
    assert_eq!(
        locked, 0,
        "snapshot probes with the bounds state locked, of {total}"
    );
}

/// A held publication reads its own program across a rebuild.
#[test]
fn a_rebuild_after_the_version_is_taken_does_not_mix_revisions() {
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA {
           :Before a owl:Class . :After a owl:Class .
           :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :Before ] ] .
         }",
    );
    let old = store.engine().snapshot();
    seam::set(&store.dl().bounds, Point::Eligible, move || {
        update(
            &pipeline,
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
             DELETE { :x a ?outer . ?outer owl:complementOf ?inner . ?inner owl:complementOf :Before }
             INSERT { :x a [ owl:complementOf [ owl:complementOf :After ] ] }
             WHERE  { :x a ?outer . ?outer owl:complementOf ?inner . ?inner owl:complementOf :Before }",
        );
    });

    let old_read = view_until(&store, &old, None, None)
        .expect("read attempted")
        .expect("held publication has its upper bound");
    let old_upper = old_read
        .upper_snapshot()
        .expect("old U1")
        .expect("old U1 fits");
    assert_eq!(old_read.revision, old.revision());
    let (current, latest) = view(&store);
    assert!(
        current.revision() > old.revision(),
        "the rebuild must advance the revision"
    );
    let upper = latest
        .upper_snapshot()
        .expect("the rebuilt upper bound")
        .expect("the rebuilt upper bound fits");
    let id = |iri| {
        current
            .lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into())
            .unwrap()
            .raw()
    };
    let x = id("urn:test:x");
    let rdf_type = id(RDF_TYPE);
    let before = [x, rdf_type, id("urn:test:Before")];
    let after = [x, rdf_type, id("urn:test:After")];
    let contains_program_fact = |snapshot: &Snapshot, fact| {
        PublicationBasis::upper(snapshot)
            .expect("published bounds")
            .upper
            .expect("published program")
            .program
            .facts
            .iter()
            .any(|(t, _)| *t == fact)
    };
    assert!(contains_program_fact(&old, before));
    assert!(!contains_program_fact(&old, after));
    assert!(!contains_program_fact(&current, before));
    assert!(contains_program_fact(&current, after));
    assert_eq!(
        (
            in_view(&old_upper, [x, rdf_type, id("urn:test:Before")]),
            in_view(&old_upper, [x, rdf_type, id("urn:test:After")]),
            in_view(&upper, [x, rdf_type, id("urn:test:Before")]),
            in_view(&upper, [x, rdf_type, id("urn:test:After")]),
        ),
        (true, false, false, true),
        "each publication uses its own compiled program"
    );
}

/// A fact added and then removed stays visible only
/// to the reader that pinned the intermediate publication.
#[test]
fn installing_a_delta_preserves_the_readers_stack() {
    let (store, pipeline) = pipeline();
    let before = store.engine().snapshot();
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :i0 a :A }");
    let intermediate = store.engine().snapshot();
    update(&pipeline, "PREFIX : <urn:test:> DELETE DATA { :i0 a :A }");
    let after = store.engine().snapshot();
    let term = |iri| intermediate.lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into());
    let pattern = QuadPattern {
        subject: term("urn:test:i0"),
        predicate: term("urn:test:p"),
        ..QuadPattern::all()
    };
    assert!(pattern.subject.is_some() && pattern.predicate.is_some());
    for (snapshot, present) in [(&before, false), (&intermediate, true), (&after, false)] {
        let view = view_until(&store, snapshot, None, None)
            .expect("read attempted")
            .expect("held publication has its upper bound");
        assert_eq!(view.revision, snapshot.revision());
        let upper = view.upper_snapshot().expect("U1").expect("U1 fits");
        let found = upper
            .quads_for_pattern_in(ReadModel::Materialised, &pattern)
            .next();
        assert_eq!(found.is_some(), present, "revision {}", snapshot.revision());
    }
}

/// A SELECT keeps its complete answer when an unrelated
/// commit publishes after it has taken its snapshot.
#[test]
fn an_unrelated_commit_keeps_the_pinned_query_complete() {
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA {
           :i0 a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :A ] ] .
         }",
    );
    seam::set(&store.dl().bounds, Point::Eligible, move || {
        update(
            &pipeline,
            "PREFIX : <urn:test:> INSERT DATA { :unrelated a :F }",
        );
    });
    let request = crate::SparqlQueryRequest::all(
        "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :A . FILTER(sameTerm(?x, :i0)) }",
    );
    let result = store.execute_query(&request).expect("product read");
    let payload: serde_json::Value = serde_json::from_slice(&result.payload).expect("SELECT JSON");
    let claim = result.completeness.expect("DL claim");
    assert_eq!(
        payload["results"]["bindings"],
        serde_json::json!([{"x":{"type":"uri","value":"urn:test:i0"}}]),
        "{}",
        claim.header(),
    );
    assert!(claim.complete, "{}", claim.header());
}

/// Eligibility follows the visible input, across graph
/// duplicates, inferred support, a rebuild and a change in the equality reading.
#[test]
fn eligible_program_facts_follow_the_published_revision() {
    const PREFIX: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>";
    let (store, pipeline) = pipeline_with(StoreConfig {
        equality_compact: true,
        ..StoreConfig::in_memory()
    });
    let apply = |text: &str| update(&pipeline, &format!("{PREFIX} {text}"));
    apply(
        "INSERT DATA {
        :D rdfs:subClassOf :M . :M a owl:Class .
        :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :M ] ] .
    }",
    );
    let first = store.engine().snapshot();
    let id = |iri| {
        first
            .lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into())
            .unwrap()
            .raw()
    };
    let target = [id("urn:test:x"), id(RDF_TYPE), id("urn:test:M")];
    let results = [
        ("INSERT DATA { :x a :M }", true, false),
        ("DELETE DATA { :x a :M }", false, true),
        (
            "INSERT DATA { GRAPH :g1 { :x a :M } GRAPH :g2 { :x a :M } }",
            true,
            false,
        ),
        ("DELETE DATA { GRAPH :g1 { :x a :M } }", true, false),
        ("DELETE DATA { GRAPH :g2 { :x a :M } }", false, true),
        ("INSERT DATA { :x a :D }", true, false),
        ("DELETE DATA { :x a :D }", false, true),
        ("INSERT DATA { :F rdfs:subClassOf :M }", false, true),
        ("INSERT DATA { :x owl:sameAs :a0 }", false, false),
        ("INSERT DATA { :x a :M }", true, false),
        ("DELETE DATA { :x a :M }", false, false),
        ("DELETE DATA { :x owl:sameAs :a0 }", false, true),
    ]
    .map(|(update, materialised, eligible)| {
        apply(update);
        let snapshot = store.engine().snapshot();
        if update == "DELETE DATA { :x a :M }" && !eligible {
            let maintained = PublicationBasis::upper(&snapshot).unwrap().upper.unwrap();
            let rebuilt = afresh(&store, &snapshot).0.unwrap();
            assert_eq!(
                maintained.eligible.scan([None; 3]).collect::<Vec<_>>(),
                rebuilt.eligible.scan([None; 3]).collect::<Vec<_>>(),
                "a sameAs member's retraction must keep the fresh eligible set",
            );
            // Commits with classes rebuild the root. Exercise the eligibility stage on the
            // same retraction directly so it must enforce the build's class exclusion too.
            assert!(rebuilt.classes().class_of(target[0]).is_some());
            assert!(
                rebuilt
                    .program
                    .facts
                    .iter()
                    .any(|(fact, _)| *fact == target)
            );
            let bounds = &store.dl().bounds;
            let (staged, _) = rebuilt
                .stage(
                    Change::default(),
                    [target].into_iter(),
                    &snapshot,
                    bounds.kept(),
                    None,
                    &|| false,
                    bounds,
                )
                .unwrap();
            assert_eq!(
                staged.eligible.scan([None; 3]).collect::<Vec<_>>(),
                rebuilt.eligible.scan([None; 3]).collect::<Vec<_>>(),
                "staging the retraction must also exclude the equality member",
            );
        }
        (snapshot, materialised, eligible)
    });
    for (snapshot, materialised, eligible) in std::iter::once((first, false, true)).chain(results) {
        let published = PublicationBasis::upper(&snapshot).expect("pinned U1 publication");
        let upper = published.upper.expect("its eligible set");
        assert_eq!(
            in_view(&snapshot, target),
            materialised,
            "revision {}",
            snapshot.revision()
        );
        assert_eq!(
            upper.eligible.contains(target),
            eligible,
            "revision {}",
            snapshot.revision()
        );
    }
}

/// A stack insertion can change eligibility even when the fact itself was not
/// in the materialised delta. Compare the staged move with a full evaluation.
#[test]
fn staging_a_program_fact_on_the_stack_removes_its_eligibility() {
    const PREFIX: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>";
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        &format!(
            "{PREFIX} INSERT DATA {{
            :C rdfs:subClassOf :M . :M a owl:Class .
            :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :M ] ] .
        }}"
        ),
    );
    let before = store.engine().snapshot();
    let root = afresh(&store, &before).0.unwrap();
    let id = |iri| {
        before
            .lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into())
            .unwrap()
            .raw()
    };
    let fact = [id("urn:test:x"), id(RDF_TYPE), id("urn:test:M")];
    assert!(root.eligible.contains(fact));

    // Give the fresh evaluation a rule derivation in place of the program fact.
    // The ungated write leaves that derivation for U1 to make beyond L.
    store
        .update_str_ungated(&format!(
            "{PREFIX}
            DELETE {{ :x a ?outer . ?outer owl:complementOf ?inner . ?inner owl:complementOf :M }}
            INSERT {{ :x a :C }}
            WHERE {{ :x a ?outer . ?outer owl:complementOf ?inner . ?inner owl:complementOf :M }}"
        ))
        .unwrap();
    let snapshot = store.engine().snapshot();
    let fresh = afresh(&store, &snapshot).0.unwrap();
    assert!(!in_view(&snapshot, fact));
    assert!(fresh.stack.contains(fact));
    let bounds = &store.dl().bounds;
    let (staged, _) = root
        .stage(
            Change::inserting(fact),
            std::iter::empty(),
            &snapshot,
            bounds.kept(),
            None,
            &|| false,
            bounds,
        )
        .unwrap();
    assert!(staged.stack.contains(fact));
    assert_eq!(
        staged.eligible.scan([None; 3]).collect::<Vec<_>>(),
        fresh.eligible.scan([None; 3]).collect::<Vec<_>>(),
        "a fact staged on the stack must leave the eligible set",
    );
}

/// A publication that has no U1 cannot supply the next delta's root.
#[test]
fn a_commit_rebuilds_after_a_same_revision_reinstall_without_u1() {
    let (store, pipeline) = pipeline();
    let previous = store.engine().snapshot();
    let compiled = PublicationBasis::upper(&previous).unwrap().compiled;
    store.use_dl(true, false);
    let reinstalled = store.engine().snapshot();
    assert_eq!(reinstalled.revision(), previous.revision());
    assert!(!reinstalled.same_version(&previous));
    assert!(PublicationBasis::upper(&reinstalled).is_none());

    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :a0 a :F }");
    let snapshot = store.engine().snapshot();
    let published = PublicationBasis::upper(&snapshot).expect("the new publication carries U1");
    assert!(published.upper.is_ok());
    assert_ne!(
        published.compiled, compiled,
        "the old root cannot supply the delta"
    );
    assert_eq!(published.last, "rebuilt");
}

/// A panicking compaction must hand its ownership back to the next publisher.
#[test]
fn a_compaction_panic_releases_its_owner() {
    let (store, _) = pipeline();
    let mut upper = PublicationBasis::upper(&store.engine().snapshot())
        .unwrap()
        .upper
        .unwrap();
    let budget = Arc::new(nrese_exec::Budget::unlimited());
    upper.stack = TripleVersion::build([[1, 2, 3]], &budget)
        .unwrap()
        .successor(&[[4, 2, 3]], &[])
        .unwrap();
    let compaction = Compaction::default();
    lock(&compaction.0).panic_before_merge = true;
    let (notify, panicked) = std::sync::mpsc::channel();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .panic_handler(move |_| {
            let _ = notify.send(());
        })
        .build()
        .unwrap();
    pool.install(|| compaction.publish(1, 0, Some(&upper)));
    panicked
        .recv_timeout(Duration::from_secs(5))
        .expect("the worker panicked");
    assert!(
        !lock(&compaction.0).active,
        "the next publication must be able to start a compactor"
    );
}

/// The diagnostic's upper fact count and fact list describe the stack, even when
/// the published program also has eligible facts (the BoundsReport API).
#[test]
fn upper_facts_reports_only_the_stack() {
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
        INSERT DATA { :x a owl:NamedIndividual ,
            [ owl:complementOf [ owl:complementOf :A ] ] . }",
    );
    let snapshot = store.engine().snapshot();
    let upper = PublicationBasis::upper(&snapshot).unwrap().upper.unwrap();
    assert!(!upper.eligible.is_empty());
    assert_eq!(
        (
            report(&store).upper_facts,
            upper_facts(&store, false).unwrap().len()
        ),
        (upper.stack.len(), upper.stack.len())
    );
    assert_eq!(
        canonical(&upper_facts(&store, true).unwrap()),
        canonical(&upper_facts(&store, false).unwrap())
    );
}

/// Under the default and named graph semantics, an assertion
/// in any graph suppresses the inferred default-graph statement while present.
#[test]
fn a_named_graph_assertion_suppresses_the_program_fact_in_the_default_graph() {
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
        INSERT DATA { :i0 a owl:NamedIndividual ,
            [ owl:complementOf [ owl:complementOf :A ] ] }",
    );
    let request = crate::SparqlQueryRequest::all(
        "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :A . FILTER(sameTerm(?x, :i0)) }",
    );
    let bindings = || {
        let result = store.execute_query(&request).expect("product read");
        let result: serde_json::Value =
            serde_json::from_slice(&result.payload).expect("SELECT JSON");
        result["results"]["bindings"].as_array().unwrap().clone()
    };
    let expected = [serde_json::json!({"x":{"type":"uri","value":"urn:test:i0"}})];
    assert_eq!(bindings(), expected);
    update(
        &pipeline,
        "PREFIX : <urn:test:> INSERT DATA { GRAPH :g { :i0 a :A } }",
    );
    assert!(bindings().is_empty());
    update(
        &pipeline,
        "PREFIX : <urn:test:> DELETE DATA { GRAPH :g { :i0 a :A } }",
    );
    assert_eq!(bindings(), expected);
}

/// Part B T5. A replacement and its rematerialisation use their own program facts
/// while a reader still holds the previous publication.
#[test]
fn a_bulk_replacement_builds_eligibility_for_its_own_revision() {
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
        INSERT DATA { :i0 a owl:NamedIndividual ,
            [ owl:complementOf [ owl:complementOf :A ] ] }",
    );
    let old = store.engine().snapshot();
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("replacement.ttl");
    std::fs::write(
        &file,
        "@prefix : <urn:test:> . @prefix owl: <http://www.w3.org/2002/07/owl#> .
         :After a owl:Class . :i0 a owl:NamedIndividual ,
              [ owl:complementOf [ owl:complementOf :After ] ] .",
    )
    .unwrap();
    store
        .bulk_load(&crate::BulkLoadRequest {
            files: vec![file],
            replace: true,
            graph: crate::GraphTarget::DefaultGraph,
            invalid: None,
        })
        .unwrap();
    let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl)
        .materialised_program()
        .unwrap();
    store.rematerialise(program).unwrap();
    let (current, latest) = view(&store);
    let old_read = view_until(&store, &old, None, None).unwrap().unwrap();
    let id = |iri: &str| {
        current
            .lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into())
            .or_else(|| old.lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into()))
            .unwrap()
            .raw()
    };
    let fact = |class| [id("urn:test:i0"), id(RDF_TYPE), id(class)];
    let old_upper = old_read
        .upper_snapshot()
        .expect("retained upper bound")
        .expect("retained upper bound fits");
    let latest_upper = latest
        .upper_snapshot()
        .expect("replacement upper bound")
        .expect("replacement upper bound fits");
    assert!(in_view(&old_upper, fact("urn:test:A")));
    assert!(!in_view(&latest_upper, fact("urn:test:A")));
    assert!(in_view(&latest_upper, fact("urn:test:After")));
}

/// Part B T6. Repeated publishers cannot force a diagnostic to restart its pinned read.
#[test]
fn a_writer_cannot_keep_restarting_a_latest_view() {
    let (store, pipeline) = pipeline();
    let before = store.current_revision();
    let writes = Arc::new(AtomicUsize::new(0));
    fn interpose(pipeline: Arc<MutationPipeline>, writes: Arc<AtomicUsize>) {
        let store = Arc::clone(pipeline.store());
        seam::set(&store.dl().bounds, Point::Eligible, move || {
            let index = writes.fetch_add(1, Ordering::Relaxed);
            update(
                &pipeline,
                &format!("PREFIX : <urn:test:> INSERT DATA {{ :a{index} a :F }}"),
            );
            if index < 3 {
                interpose(pipeline, writes);
            }
        });
    }
    interpose(Arc::new(pipeline), Arc::clone(&writes));
    let report = report(&store);
    seam::set(&store.dl().bounds, Point::Eligible, || {});
    seam::at(&store.dl().bounds, Point::Eligible);
    assert_eq!(report.unavailable, None);
    assert_eq!(report.revision, before);
    assert_eq!(store.current_revision(), before + 1);
    assert_eq!(writes.load(Ordering::Relaxed), 1);
}

/// A read of the revision U1 and its view describe gets that view while a commit computes
/// its change of U1: it waits for no lock the change holds.
#[test]
fn a_read_of_a_built_revision_never_waits_for_a_commits_change() {
    let (store, pipeline) = pipeline();
    let (_, before) = view(&store);
    let got: Arc<std::sync::Mutex<Option<(u64, usize)>>> = Arc::default();
    let (reader_store, out) = (Arc::clone(&store), Arc::clone(&got));
    seam::set(&store.dl().bounds, Point::Change, move || {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (_, view) = view(&reader_store);
            let _ = tx.send((view.revision, view.facts));
        });
        // The change is held until the read answers, or for 20 s at most.
        *out.lock().unwrap() = rx.recv_timeout(Duration::from_secs(20)).ok();
    });
    update(&pipeline, DELETE);
    assert_eq!(
        *got.lock().unwrap(),
        Some((before.revision, before.facts)),
        "the read of the built revision during the commit's change"
    );
}

/// A commit's change of U1 leaves U1 as it was until the commit happens (`Upper::change`):
/// the literals it reads by value as well, which it notes as it computes the change. A
/// preparation never installed notes nothing; the commit's install keeps them.
#[test]
fn literals_a_change_reads_by_value_are_kept_only_once_its_commit_happens() {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
         INSERT DATA {
           :A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] .
           :k a owl:DatatypeProperty . :D owl:hasKey ( :k ) .
           :d1 a :D ; :k \"1\"^^xsd:integer .
         }",
    );
    // The key's values are compared (`data_values_are_compared_by_value`); no two are
    // equal, so U1 has no classes and a commit's change is maintained, not rebuilt.
    let before = report(&store);
    assert_eq!(before.unavailable, None, "{before:?}");
    assert_eq!(before.equality_classes, 0, "{before:?}");
    let key_value = |q: &str| {
        nrese_rdf::Quad::new(
            nrese_rdf::NamedNode::new_unchecked(q),
            nrese_rdf::NamedNode::new_unchecked("urn:test:k"),
            nrese_rdf::Literal::new_typed_literal("8", nrese_rdf::vocab::xsd::INTEGER),
            nrese_rdf::GraphName::DefaultGraph,
        )
    };
    // Prepared, never installed: the commit didn't happen.
    let mut tx = store.engine().transaction();
    tx.insert(key_value("urn:test:d2").as_ref());
    let prepared = prepare(&store, &tx, nrese_reasoner::eval::NEVER, false);
    assert!(
        matches!(prepared.prepared, Prepared::Delta(_)),
        "the change's path"
    );
    drop((prepared, tx));
    assert_eq!(report(&store).literals_by_value, before.literals_by_value);
    // Committed: the new value is read by value from now on.
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
         INSERT DATA { :d2 :k \"8\"^^xsd:integer . }",
    );
    let after = report(&store);
    assert_eq!(after.last, "delta", "{after:?}");
    assert_eq!(after.literals_by_value, before.literals_by_value + 1);
}

/// The child's scenario: which work is held, on a global pool of which width.
const CHILD: &str = "NRESE_U1_LOCK_CHILD";

/// Every pool worker calls U1's reads while one thread off the pool holds U1's work (a
/// commit's change, a read's build of U1, of its taxonomy, of its view, of a cached view's
/// lazy upper snapshot) at the start of its parallel part: everyone answers, at global pool
/// widths 1 and 2. Each scenario runs in a process of its own, killed at a deadline: a hang
/// can't take the test binary with it. Every row is reported. `taxonomy` at width 1 is a
/// guard: there the taxonomy runs on one worker, serially, so it never needed the pool.
/// `upper` (F1, `review-sol.md` 1): the pool readers ask the same cached view for its upper
/// snapshot, whose index build has parallel parts.
#[test]
fn pool_readers_never_wait_for_u1_work_that_needs_the_pool() {
    let mut failed = Vec::new();
    for point in ["change", "build", "taxonomy", "view", "upper"] {
        for width in [1, 2] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "dl::bounds::lock_tests::child",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, format!("{point},{width}"))
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(120);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break Some(status);
                }
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            // libtest writes `test child ... ` before the test's own output, on its line.
            let answered = stdout
                .lines()
                .find_map(|l| l.find("u1-child answered").map(|at| &l[at..]));
            match (status, answered) {
                (Some(s), Some(line)) if s.success() => {
                    println!("{point} at width {width}: {line}");
                }
                _ => failed.push(format!(
                    "{point} at width {width}: {} — {}",
                    status.map_or("no answer by the deadline".to_owned(), |s| s.to_string()),
                    String::from_utf8_lossy(&output.stderr)
                        .lines()
                        .rev()
                        .take(5)
                        .collect::<Vec<_>>()
                        .join(" | ")
                )),
            }
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

#[test]
#[ignore = "run by pool_readers_never_wait_for_u1_work_that_needs_the_pool, in a process of its own"]
fn child() {
    let Ok(spec) = std::env::var(CHILD) else {
        return;
    };
    let (point, width) = spec.split_once(',').unwrap();
    let width: usize = width.parse().unwrap();
    rayon::ThreadPoolBuilder::new()
        .num_threads(width)
        .build_global()
        .expect("the child's global pool, before any other use of it");
    let point = match point {
        "change" => Point::Change,
        "build" => Point::Build,
        "taxonomy" => Point::Taxonomy,
        "view" => Point::View,
        "upper" => Point::UpperSnapshot,
        other => panic!("no point {other}"),
    };
    let upper = point == Point::UpperSnapshot;
    let (store, pipeline) = match point {
        Point::Change => {
            let (store, pipeline) = pipeline();
            let _ = view(&store);
            (store, Some(pipeline))
        }
        Point::View => (unbuilt(8192), None),
        // L's memberships and U1's facts beyond L, the upper snapshot's index build, past
        // the parallel threshold.
        Point::UpperSnapshot => {
            let store = unbuilt(12_288);
            let (_, cached) = view(&store);
            assert!(
                cached.lower_facts + cached.facts >= 16_384,
                "premise: {} + {} facts reach the parallel build",
                cached.lower_facts,
                cached.facts
            );
            (store, None)
        }
        _ => (unbuilt(32), None),
    };
    // One read per pool worker, released while the work is held.
    let answers: Arc<std::sync::Mutex<Vec<(u64, usize)>>> = Arc::default();
    let started = Arc::new(AtomicUsize::new(0));
    let unanswered = Arc::new(AtomicUsize::new(0));
    let (readers, out, on, none) = (
        Arc::clone(&store),
        Arc::clone(&answers),
        Arc::clone(&started),
        Arc::clone(&unanswered),
    );
    seam::set(&store.dl().bounds, point, move || {
        for _ in 0..width {
            let (store, out, on, none) = (
                Arc::clone(&readers),
                Arc::clone(&out),
                Arc::clone(&on),
                Arc::clone(&none),
            );
            rayon::spawn(move || {
                on.fetch_add(1, Ordering::SeqCst);
                let (_, view) = view(&store);
                if upper && !matches!(view.upper_snapshot(), Some(Ok(_))) {
                    none.fetch_add(1, Ordering::SeqCst);
                }
                let report = report(&store);
                out.lock().unwrap().push((view.revision, view.facts));
                out.lock()
                    .unwrap()
                    .push((report.revision, report.upper_facts));
            });
        }
        let since = Instant::now();
        while on.load(Ordering::SeqCst) < width {
            assert!(
                since.elapsed() < Duration::from_secs(30),
                "the pool never took the reads"
            );
            std::thread::yield_now();
        }
    });
    // The holder, off the pool.
    let holder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || match pipeline {
            Some(pipeline) => update(&pipeline, DELETE),
            None => {
                let (_, view) = view(&store);
                if upper {
                    assert!(
                        matches!(view.upper_snapshot(), Some(Ok(_))),
                        "the holder's upper snapshot"
                    );
                }
            }
        })
    };
    holder.join().unwrap();
    let since = Instant::now();
    while answers.lock().unwrap().len() < 2 * width {
        assert!(
            since.elapsed() < Duration::from_secs(60),
            "a pool read never answered"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        unanswered.load(Ordering::SeqCst),
        0,
        "pool reads without an upper snapshot"
    );
    // What they answered is U1 as built from scratch at that revision.
    let (snapshot, now) = view(&store);
    assert_eq!(now.revision, snapshot.revision());
    let afresh = upper_facts(&store, true).expect("U1 afresh");
    assert_eq!(
        canonical(&upper_facts(&store, false).expect("U1 kept")),
        canonical(&afresh)
    );
    assert_eq!(now.facts, afresh.len());
    for &(revision, facts) in answers.lock().unwrap().iter() {
        assert!(
            revision <= now.revision,
            "{revision} after {}",
            now.revision
        );
        if revision == now.revision {
            assert_eq!(facts, now.facts, "a pool read of revision {revision}");
        }
    }
    println!(
        "u1-child answered: {} reads, revision {}, {} facts of U1",
        2 * width,
        now.revision,
        afresh.len()
    );
}

/// A read off the rules route: the schema is outside OWL 2 RL, so the answer reads the view.
const QUERY: &str = "PREFIX : <urn:test:> ASK { :a1 a :A }";

/// Holds the caller until `event`; past a 10 s safety limit the test fails.
fn until(event: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(10);
    while !event() {
        assert!(Instant::now() < limit, "the awaited event never came");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether a read is asleep on the view build of `revision` under way (only while one is).
fn asleep(store: &StoreService, revision: u64) -> bool {
    let snapshot = store.engine().snapshot();
    assert_eq!(snapshot.revision(), revision);
    let key = (
        snapshot.identity(),
        PublicationBasis::of(&snapshot).map(|basis| basis.id),
    );
    matches!(store.dl().bounds.views.claim(key, Kind::Opaque, || None),
        Claim::Wait(build) if build.waiting() >= 1)
}

fn cancelled(result: &crate::StoreResult<()>) -> bool {
    matches!(
        result,
        Err(crate::StoreError::SparqlEvaluation(
            crate::QueryEvaluationError::Cancelled
        ))
    )
}

/// A read that joins the revision's view build under way gives up when its own request
/// stops (its policy timeout or a client gone: the client has its 408): it returns
/// `Cancelled` while the build is still held, so it holds no thread, and it builds nothing of
/// its own. The build runs on, its own request stopped too, and is kept: the next read gets
/// that view without building. The joined read is a query's answers or, with `explain`, its
/// EXPLAIN plan. Counted by builds and waiters, not timed: the build is held at
/// `Point::View` until the joined read has returned, or for 20 s, a guard only, and the joined
/// read notes whether the build had ended when it returned.
fn a_joined_read_gives_up(explain: bool) {
    use std::sync::mpsc;
    let (store, _pipeline) = pipeline();
    let revision = store.engine().snapshot().revision();
    let prepared = Arc::new(
        store
            .prepare_query(&crate::SparqlQueryRequest::all(QUERY))
            .unwrap(),
    );
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let ended = Arc::new(AtomicBool::new(false));
    let ends = Arc::clone(&ended);
    seam::set(&store.dl().bounds, Point::View, move || {
        held.send(()).unwrap();
        let _ = released.recv_timeout(Duration::from_secs(20));
        ends.store(true, Ordering::SeqCst);
    });
    // The first read builds the view, held at `Point::View`.
    let first_token = crate::CancellationToken::new();
    let first = {
        let (store, prepared, token) = (
            Arc::clone(&store),
            Arc::clone(&prepared),
            first_token.clone(),
        );
        std::thread::spawn(move || {
            store.run_query_reporting(&prepared, &token, std::io::sink(), |_, _| None)
        })
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the view");
    // Any other build of a view from here on is counted.
    let builds = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&builds);
    seam::set(&store.dl().bounds, Point::View, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let joined_token = crate::CancellationToken::new();
    let (answer, answered) = mpsc::channel();
    {
        let (store, prepared, token, ended) = (
            Arc::clone(&store),
            Arc::clone(&prepared),
            joined_token.clone(),
            Arc::clone(&ended),
        );
        std::thread::spawn(move || {
            let result = match explain {
                true => store.plan_query(&prepared, &token).map(drop),
                false => store.run_query_reporting(&prepared, &token, std::io::sink(), |_, _| None),
            };
            let _ = answer.send((result, ended.load(Ordering::SeqCst)));
        });
    }
    until(|| asleep(&store, revision));
    joined_token.cancel();
    first_token.cancel();
    // Past the build's guard: a joined read that is held returns once the guard lets it go.
    let joined = answered.recv_timeout(Duration::from_secs(30));
    let others = builds.load(Ordering::SeqCst);
    // Gone if the build's own guard ran out first, as when the joined read was held.
    let _ = release.send(());
    let (joined, after_build) = joined.expect("the joined read never returned");
    assert!(
        !after_build,
        "the joined read returned only after the build ended"
    );
    assert!(
        cancelled(&joined),
        "the joined read that gave up: {joined:?}"
    );
    assert_eq!(others, 0, "views built beside the held one");
    // The build went on after its own request stopped, and is kept.
    let first = first.join().unwrap();
    assert!(cancelled(&first), "the first read, stopped: {first:?}");
    let (_, kept) = lock(&store.dl().bounds.view)
        .clone()
        .expect("the view the stopped build made is kept");
    assert_eq!(kept.revision, revision);
    let (_, next) = view(&store);
    assert!(Arc::ptr_eq(&next, &kept), "the next read builds again");
    assert_eq!(builds.load(Ordering::SeqCst), 0, "views built in all");
    seam::at(&store.dl().bounds, Point::View); // the counting hook, unused, goes
}

/// A read whose request has stopped before it asks for the view claims no build: it starts
/// nothing nobody can stop (as a stopped classification request, `classification::cached`).
/// Counted by builds: none reaches `Point::View`, none is under way, none is kept.
#[test]
fn a_stopped_read_starts_no_view_build() {
    let (store, _pipeline) = pipeline();
    let builds = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&builds);
    seam::set(&store.dl().bounds, Point::View, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    assert!(view_until(&store, &store.engine().snapshot(), None, Some(&|| true)).is_none());
    assert_eq!(builds.load(Ordering::SeqCst), 0, "views built");
    assert!(store.dl().bounds.views.is_idle(), "a view build under way");
    assert!(lock(&store.dl().bounds.view).is_none(), "a view kept");
    seam::at(&store.dl().bounds, Point::View); // the counting hook, unused, goes
}

/// Spec: a read whose request's time is up before the view of its revision is built neither
/// waits for a build nor begins one: it answers over the RL closure (`:a1 a :A` is asserted,
/// so `true`), told incomplete and why, never `Cancelled`. Counted by builds: none reaches
/// `Point::View`, none is under way, none is kept. Nothing waits; no time is measured.
#[test]
fn a_read_whose_time_is_up_before_the_view_answers_without_it() {
    let (store, _pipeline) = pipeline();
    assert!(
        lock(&store.dl().bounds.view).is_none(),
        "a view before the read"
    );
    let builds = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&builds);
    seam::set(&store.dl().bounds, Point::View, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let mut request = crate::SparqlQueryRequest::all(QUERY);
    request.deadline = Some(Instant::now());
    let prepared = store.prepare_query(&request).unwrap();
    let token = crate::CancellationToken::new();
    let mut out = Vec::new();
    let status = store.run_query_dl(&prepared, &token, &mut out);
    let (status, _) = status
        .expect("an answer, not an error")
        .expect("a DL status");
    let answer = String::from_utf8(out).unwrap();
    assert!(
        answer.contains("true") && !answer.contains("false"),
        "{answer}"
    );
    assert_eq!(builds.load(Ordering::SeqCst), 0, "views built");
    assert!(store.dl().bounds.views.is_idle(), "a view build under way");
    assert!(lock(&store.dl().bounds.view).is_none(), "a view kept");
    assert!(!status.complete, "{status:?}");
    let why = status.reasons.iter().map(|r| r.text.as_str());
    assert!(
        why.clone()
            .any(|text| text.starts_with("the request's time was up")),
        "{:?}",
        why.collect::<Vec<_>>()
    );
    seam::at(&store.dl().bounds, Point::View); // the counting hook, unused, goes
}

/// Spec: a read whose revision's view build it waited for failed (here: panicked) answers
/// over the RL closure (`:a1 a :A` is asserted, so `true`), told incomplete because that
/// build failed, never that a later commit replaced its revision's bounds: none did. Counted,
/// not timed: the build is held at `Point::View` until the joined read sleeps on it, then
/// panics.
#[test]
fn a_view_build_that_panics_tells_its_waiting_read_the_build_failed_not_a_later_revision() {
    use std::sync::mpsc;
    let (store, _pipeline) = pipeline();
    let revision = store.engine().snapshot().revision();
    let (held, holding) = mpsc::channel();
    let (go, panic_now) = mpsc::channel::<()>();
    seam::set(&store.dl().bounds, Point::View, move || {
        held.send(()).unwrap();
        let _ = panic_now.recv_timeout(Duration::from_secs(20));
        panic!("the view build's injected panic");
    });
    // The first read builds the view, held at `Point::View`, and panics there.
    let builder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || drop(view(&store)))
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the view");
    let prepared = Arc::new(
        store
            .prepare_query(&crate::SparqlQueryRequest::all(QUERY))
            .unwrap(),
    );
    let (answer, answered) = mpsc::channel();
    {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let token = crate::CancellationToken::new();
            let (status, _) = store
                .run_query_dl(&prepared, &token, &mut out)
                .expect("an answer, not an error")
                .expect("a DL status");
            let reasons: Vec<String> = status.reasons.iter().map(|r| r.text.to_string()).collect();
            let _ = answer.send((String::from_utf8(out).unwrap(), status.complete, reasons));
        });
    }
    until(|| asleep(&store, revision));
    go.send(()).unwrap();
    assert!(builder.join().is_err(), "the view build panicked");
    let (answer, complete, reasons) = answered
        .recv_timeout(Duration::from_secs(30))
        .expect("the joined read answers");
    assert!(
        answer.contains("true") && !answer.contains("false"),
        "{answer}"
    );
    assert!(!complete, "{reasons:?}");
    assert!(
        reasons
            .iter()
            .any(|text| text.starts_with("the bounds' build of this revision's view failed")),
        "{reasons:?}"
    );
    assert!(
        !reasons
            .iter()
            .any(|text| text.starts_with("a later commit's bounds replaced")),
        "{reasons:?}"
    );
}

#[test]
fn a_joined_query_gives_up_while_the_view_is_built() {
    a_joined_read_gives_up(false);
}

#[test]
fn a_joined_explain_gives_up_while_the_view_is_built() {
    a_joined_read_gives_up(true);
}

/// `:a` is a `:D` only through the TBox (`:A` is under `∃p.:B`, which is under `:D`): the RL
/// rules can't follow the existential, so L gets that membership from the taxonomy alone.
const LOWERED: &str = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
     INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
         owl:someValuesFrom :B ] .
       [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] rdfs:subClassOf :D .
       :a a :A . }";

fn lowered() -> Arc<StoreService> {
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes: 1 << 30,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    written(&store, LOWERED);
    Arc::new(store)
}

/// Writes `data` to `store` by no pipeline commit, so that a read builds its bounds.
fn written(store: &StoreService, data: &str) {
    store.update_str_ungated(data).unwrap();
}

/// Spec (the TBox's taxonomy: one its run stopped short is never kept; the reads that waited
/// on its build are served what it built, and a read after that builds anew): a read asleep
/// on a view build whose taxonomy stopped short gets that view, and the next read's L holds
/// the membership. Counted, not timed: the build is held at `Point::View` until the read
/// sleeps on it.
#[test]
fn a_read_after_the_reads_of_a_stopped_taxonomy_builds_it_anew() {
    use std::sync::mpsc;
    let full = report(&lowered()).lower_facts;
    let store = lowered();
    let revision = store.engine().snapshot().revision();
    seam::set(&store.dl().bounds, Point::TaxonomyDeadline, || {});
    let (held, holding) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    seam::set(&store.dl().bounds, Point::View, move || {
        held.send(()).unwrap();
        let _ = release.recv_timeout(Duration::from_secs(20));
    });
    let builder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1.lower_facts)
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the view");
    let waiter = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1.lower_facts)
    };
    until(|| asleep(&store, revision));
    go.send(()).unwrap();
    let stopped = builder.join().unwrap();
    assert!(
        stopped < full,
        "premise: the builder's taxonomy stopped short: {stopped} of {full}"
    );
    assert_eq!(waiter.join().unwrap(), stopped, "the waiting read's L");
    assert_eq!(view(&store).1.lower_facts, full, "the next read's L");
}

/// Whether a read is asleep on the build of the TBox's taxonomy for the store's compilation.
fn asleep_on_taxonomy(store: &StoreService) -> bool {
    PublicationBasis::upper(&store.engine().snapshot()).is_some_and(|published| {
        let bounds = &store.dl().bounds;
        matches!(bounds.taxonomies.claim(published.compiled, Kind::Opaque, || None),
            Claim::Wait(build) if build.waiting() >= 1)
    })
}

/// [`LOWERED`] committed through the `owl2-dl` pipeline, whose commits carry U1's compilation
/// to the next revision (`prepare`, `install`); the pipeline with it.
fn lowered_committed() -> (Arc<StoreService>, MutationPipeline) {
    let store = Arc::new(
        StoreService::new(StoreConfig {
            total_query_memory_bytes: 1 << 30,
            ..StoreConfig::in_memory()
        })
        .unwrap(),
    );
    let pipeline = MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    update(&pipeline, LOWERED);
    (store, pipeline)
}

/// Spec (the TBox's taxonomy: one its run stopped short is never kept; every read that waited
/// on its build reads it, and a read after them builds anew): a read of a later revision, an
/// assertion apart, committed through the pipeline and so of the same compilation, asleep on
/// that build reads the stopped taxonomy and classifies nothing again; the read after it
/// holds the membership. Counted, not timed: the build is held at `Point::Taxonomy` until the
/// later read sleeps on it.
#[test]
fn a_read_waiting_across_an_assertion_on_a_stopped_taxonomy_reads_it() {
    use std::sync::mpsc;
    const LATER: &str = "PREFIX : <urn:test:> INSERT DATA { :b a :A . }";
    let compiled = |store: &StoreService| {
        PublicationBasis::upper(&store.engine().snapshot()).map(|published| published.compiled)
    };
    let full = {
        let (fresh, pipeline) = lowered_committed();
        update(&pipeline, LATER);
        report(&fresh).lower_facts
    };
    let (store, pipeline) = lowered_committed();
    seam::set(&store.dl().bounds, Point::TaxonomyDeadline, || {});
    let (held, holding) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    seam::set(&store.dl().bounds, Point::Taxonomy, move || {
        held.send(()).unwrap();
        let _ = release.recv_timeout(Duration::from_secs(20));
    });
    let builder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1.lower_facts)
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the taxonomy");
    let before = compiled(&store);
    update(&pipeline, LATER);
    assert!(
        before.is_some() && compiled(&store) == before,
        "premise: the commit keeps the compilation: {before:?}, then {:?}",
        compiled(&store)
    );
    let waiter = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1.lower_facts)
    };
    until(|| asleep_on_taxonomy(&store));
    go.send(()).unwrap();
    let stopped = builder.join().unwrap();
    assert!(
        stopped < full,
        "premise: the builder's taxonomy stopped short: {stopped} of {full}"
    );
    assert_eq!(waiter.join().unwrap(), stopped, "the waiting read's L");
    assert_eq!(view(&store).1.lower_facts, full, "the next read's L");
}

/// How a build of the TBox's taxonomy that its deadline stops ends, in
/// [`waiting_on_a_stopped_taxonomy`].
#[derive(Clone, Copy)]
enum StoppedBuild {
    /// Its taxonomy charged.
    Charged,
    /// Its charge refused: the bounds' budget held full for that charge alone.
    ChargeRefused,
    /// Its TBox unread, the bounds' budget held full while it is read: the taxonomy of no
    /// subsumption in its place, charged.
    Fallback,
    /// Its builder unwinding before it names an end.
    Abandoned,
}

/// What [`waiting_on_a_stopped_taxonomy`] saw.
struct Waited {
    /// The builds of the taxonomy claimed while the two reads ran, each counted by the cell
    /// once it ended.
    claimed: u64,
    /// The builder's view (`None`: it unwound).
    builder: Option<Arc<View>>,
    /// The waiting read's view.
    waiter: Arc<View>,
    /// The taxonomy's charges made while the two reads ran: each its bytes, and whether it is
    /// still held once both have ended.
    charges: Vec<(usize, bool)>,
}

/// A read asleep on a build of the TBox's taxonomy for [`LOWERED`] that its deadline stops and
/// that ends as `how`: the read of a later revision of the same compilation, an assertion
/// apart, committed through the pipeline. Counted, not timed: the build is held at
/// `Point::Taxonomy` until the read sleeps on it.
fn waiting_on_a_stopped_taxonomy(how: StoppedBuild) -> Waited {
    use nrese_exec::budget::Reservation;
    use std::sync::{Mutex, mpsc};
    const LATER: &str = "PREFIX : <urn:test:> INSERT DATA { :b a :A . }";
    let (store, pipeline) = lowered_committed();
    let bounds = &store.dl().bounds;
    let claimed = || {
        let ends = bounds.taxonomies.ends();
        ends.kept + ends.empty + ends.later + ends.unkept + ends.abandoned
    };
    let before = claimed();
    seam::watch_charges(bounds);
    // The bounds' budget, held full while this holds its rest.
    let full = Arc::new(Mutex::new(None::<Reservation>));
    let fill = {
        let (full, kept) = (Arc::clone(&full), Arc::clone(bounds.kept()));
        move || {
            let mut rest = Reservation::new(Arc::clone(&kept));
            rest.charge(kept.remaining())
                .expect("premise: the budget's rest is charged");
            assert_eq!(kept.remaining(), 0, "premise: the budget is full");
            *full.lock().unwrap() = Some(rest);
        }
    };
    let empty = {
        let full = Arc::clone(&full);
        move || drop(full.lock().unwrap().take())
    };
    seam::set(bounds, Point::TaxonomyDeadline, || {});
    let (held, holding) = mpsc::channel();
    let (go, release) = mpsc::channel::<()>();
    let hold = move || {
        held.send(()).unwrap();
        let _ = release.recv_timeout(Duration::from_secs(20));
    };
    match how {
        StoppedBuild::Charged => seam::set(bounds, Point::Taxonomy, hold),
        StoppedBuild::ChargeRefused => {
            seam::set(bounds, Point::Taxonomy, hold);
            seam::set(bounds, Point::TaxonomyCharge, fill);
            // Let go once the charge is refused, before any read is told: what else a read
            // takes, it takes with room.
            seam::set(bounds, Point::TaxonomyCharged, empty);
        }
        StoppedBuild::Fallback => {
            let cached = Arc::clone(&store);
            seam::set(bounds, Point::Taxonomy, move || {
                hold();
                // The TBox read afresh, its charge refused.
                cached.dl().query_ontology.evict_below(u64::MAX);
                fill();
            });
            seam::set(bounds, Point::TaxonomyCharge, empty);
        }
        StoppedBuild::Abandoned => seam::set(bounds, Point::Taxonomy, move || {
            hold();
            panic!("the builder unwinds");
        }),
    }
    let builder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1)
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the taxonomy");
    let compiled = |store: &StoreService| {
        PublicationBasis::upper(&store.engine().snapshot()).map(|published| published.compiled)
    };
    let before_commit = compiled(&store);
    update(&pipeline, LATER);
    assert!(
        before_commit.is_some() && compiled(&store) == before_commit,
        "premise: the commit keeps the compilation: {before_commit:?}, then {:?}",
        compiled(&store)
    );
    let waiter = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || view(&store).1)
    };
    until(|| asleep_on_taxonomy(&store));
    go.send(()).unwrap();
    let builder = builder.join().ok();
    let waiter = waiter.join().unwrap();
    let charges = seam::charges(bounds);
    let waited = Waited {
        claimed: claimed() - before,
        builder,
        waiter,
        charges: charges
            .iter()
            .map(|(charge, bytes)| (*bytes, charge.strong_count() > 0))
            .collect(),
    };
    drop(full.lock().unwrap().take());
    // The hooks a build didn't reach go.
    seam::at(bounds, Point::TaxonomyDeadline);
    seam::at(bounds, Point::TaxonomyCharge);
    seam::at(bounds, Point::TaxonomyCharged);
    assert_eq!(
        waited.builder.is_none(),
        matches!(how, StoppedBuild::Abandoned),
        "premise: the builder unwinds only where it is made to"
    );
    waited
}

/// Spec (the TBox's taxonomy: a read that waited on a build its run stopped never claims the
/// build again; it reads the stopped taxonomy with the build's one charge, let go after its
/// last reader): a read asleep on a build that stopped and was charged reads what its builder
/// read, U1 with it; no other build is claimed, one charge of the taxonomy is made, of some
/// bytes, and none is held once both reads have ended. A control: this case held before the
/// shared stop too; the rows after it are measured against it.
#[test]
fn a_control_read_waiting_on_a_stopped_taxonomy_its_build_charged_shares_its_one_charge() {
    let full = {
        let (fresh, _pipeline) = lowered_committed();
        report(&fresh).lower_facts
    };
    let waited = waiting_on_a_stopped_taxonomy(StoppedBuild::Charged);
    let builder = waited.builder.as_ref().expect("premise: the builder ends");
    assert!(
        builder.lower_facts < full && builder.unavailable.is_none(),
        "premise: the builder's taxonomy stopped short, its U1 available: {} of {full}, {:?}",
        builder.lower_facts,
        builder.unavailable
    );
    assert_eq!(waited.claimed, 1, "the builds claimed");
    assert_eq!(
        (waited.waiter.lower_facts, &waited.waiter.unavailable),
        (builder.lower_facts, &None),
        "the waiting read's L, and why its U1 isn't available"
    );
    assert_eq!(
        charges_taken(&waited),
        [(true, false)],
        "the taxonomy's charges: whether each took bytes, whether it is held still"
    );
}

/// [`Waited::charges`]: whether each took bytes, and whether it is still held.
fn charges_taken(waited: &Waited) -> Vec<(bool, bool)> {
    let taken = |&(bytes, held): &(usize, bool)| (bytes > 0, held);
    waited.charges.iter().map(taken).collect()
}

/// Spec (the TBox's taxonomy: a read that waited on a build its run stopped never claims the
/// build again; where the bounds' budget couldn't take the stopped taxonomy's charge, there is
/// nothing to read, and the read's view is refused: marked, U1 unavailable, never wrong): a
/// read asleep on a build that stopped and whose charge alone was refused is refused, and no
/// other build is claimed.
#[test]
fn a_read_waiting_on_a_stopped_taxonomy_its_charge_refused_is_refused_and_claims_none() {
    let waited = waiting_on_a_stopped_taxonomy(StoppedBuild::ChargeRefused);
    assert_eq!(waited.claimed, 1, "the builds claimed");
    assert!(
        waited.charges.is_empty(),
        "premise: the taxonomy's charge is refused: {:?}",
        waited.charges
    );
    assert!(
        waited.waiter.unavailable.is_some() && waited.waiter.lower_facts == 0,
        "the waiting read's view is refused: {:?}, L {}",
        waited.waiter.unavailable,
        waited.waiter.lower_facts
    );
}

/// Spec (the TBox's taxonomy: one whose TBox couldn't be read adds no subsumption, and one of
/// those its run stopped is a stopped taxonomy like any other: charged once for its builder
/// and its waiters, and never claimed again by them): a read asleep on a build whose TBox
/// couldn't be read and whose fallback stopped reads that fallback, U1 with it; no other build
/// is claimed, one charge of the fallback is made, of some bytes, and none is held once both
/// reads have ended.
#[test]
fn a_read_waiting_on_a_stopped_fallback_for_an_unread_tbox_reads_it_and_claims_none() {
    let waited = waiting_on_a_stopped_taxonomy(StoppedBuild::Fallback);
    assert_eq!(waited.claimed, 1, "the builds claimed");
    assert_eq!(
        (waited.waiter.lower_facts, &waited.waiter.unavailable),
        (0, &None),
        "the waiting read's L, and why its U1 isn't available"
    );
    assert_eq!(
        charges_taken(&waited),
        [(true, false)],
        "the taxonomy's charges: whether each took bytes, whether it is held still"
    );
}

/// Spec (the TBox's taxonomy: a read that waited on a build whose builder ended without naming
/// an end takes it as stopped: it never claims the build again, and with nothing to read its
/// view is refused): a read asleep on a build whose builder unwinds is refused, and no other
/// build is claimed.
#[test]
fn a_read_waiting_on_a_taxonomy_build_that_unwinds_is_refused_and_claims_none() {
    let waited = waiting_on_a_stopped_taxonomy(StoppedBuild::Abandoned);
    assert_eq!(waited.claimed, 1, "the builds claimed");
    assert!(
        waited.waiter.unavailable.is_some() && waited.waiter.lower_facts == 0,
        "the waiting read's view is refused: {:?}, L {}",
        waited.waiter.unavailable,
        waited.waiter.lower_facts
    );
}

/// Spec (a read waits on its revision's view build under way only until its own deadline: the
/// build goes on for the reads it serves, and this read answers without it): a read asleep on
/// a view build held past that read's deadline returns without a view while the build is still
/// held, and builds none of its own. Ordered, not timed: the build is held at `Point::View`
/// until the read has returned, or until its guard runs out, and the read notes whether the
/// build had ended when it returned.
#[test]
fn a_read_waiting_on_a_view_build_leaves_at_its_own_deadline() {
    use std::sync::mpsc;
    let (store, _pipeline) = pipeline();
    let revision = store.engine().snapshot().revision();
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let ended = Arc::new(AtomicBool::new(false));
    let ends = Arc::clone(&ended);
    seam::set(&store.dl().bounds, Point::View, move || {
        held.send(()).unwrap();
        let _ = released.recv_timeout(Duration::from_secs(20));
        ends.store(true, Ordering::SeqCst);
    });
    let builder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || drop(view(&store)))
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the view");
    // Any other build of a view from here on is counted.
    let builds = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&builds);
    seam::set(&store.dl().bounds, Point::View, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let waiter = {
        let (store, ended) = (Arc::clone(&store), Arc::clone(&ended));
        std::thread::spawn(move || {
            let snapshot = store.engine().snapshot();
            let got = view_until(&store, &snapshot, Some(deadline), None).map(|v| v.is_ok());
            (got, ended.load(Ordering::SeqCst))
        })
    };
    until(|| asleep(&store, revision));
    let (got, after_build) = waiter.join().unwrap();
    let _ = release.send(());
    builder.join().unwrap();
    assert!(
        !after_build,
        "the waiting read returned only after the build ended"
    );
    assert_eq!(got, None, "the waiting read's view");
    assert_eq!(
        builds.load(Ordering::SeqCst),
        0,
        "views built beside the held one"
    );
    seam::at(&store.dl().bounds, Point::View); // the counting hook, unused, goes
}

/// Spec (F1, `review-sol.md` 1; as a view build's waiter above): a read waiting on a cached
/// view's lazy upper snapshot that another read is building leaves when its own request stops,
/// while that build is still held: at its deadline it answers, told incomplete because its time
/// was up, never complete; cancelled, it returns `Cancelled`. Neither builds a snapshot of its
/// own. Counted, not timed: the build is held at `Point::UpperSnapshot` until both have
/// returned, or for 20 s, a guard only; each notes whether the build had ended when it returned.
/// Each stops 1 s after it starts, so it is waiting by then.
#[test]
fn a_read_waiting_on_a_lazy_upper_build_leaves_at_its_deadline_or_stop() {
    use std::sync::mpsc;
    // `:x` is an `:Open` only through U1 (a double complement): the query reads the upper
    // snapshot, which the cached view hasn't built yet.
    let (store, pipeline) = pipeline();
    update(
        &pipeline,
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA {
           :Open a owl:Class .
           :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :Open ] ] .
         }",
    );
    let (_, cached) = view(&store);
    assert!(!cached.is_upper_materialised(), "premise: not built yet");
    const OPEN: &str = "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }";
    let (held, holding) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let ended = Arc::new(AtomicBool::new(false));
    let ends = Arc::clone(&ended);
    seam::set(&store.dl().bounds, Point::UpperSnapshot, move || {
        held.send(()).unwrap();
        let _ = released.recv_timeout(Duration::from_secs(20));
        ends.store(true, Ordering::SeqCst);
    });
    let builder = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || store.execute_query(&crate::SparqlQueryRequest::all(OPEN)))
    };
    holding
        .recv_timeout(Duration::from_secs(10))
        .expect("the first read builds the upper snapshot");
    let builds = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&builds);
    seam::set(&store.dl().bounds, Point::UpperSnapshot, move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let timed = {
        let (store, ended) = (Arc::clone(&store), Arc::clone(&ended));
        std::thread::spawn(move || {
            let mut request = crate::SparqlQueryRequest::all(OPEN);
            request.deadline = Some(Instant::now() + Duration::from_secs(1));
            let result = store.execute_query(&request);
            (result, ended.load(Ordering::SeqCst))
        })
    };
    let token = crate::CancellationToken::new();
    let (answer, answered) = mpsc::channel();
    {
        let (store, token, ended) = (Arc::clone(&store), token.clone(), Arc::clone(&ended));
        std::thread::spawn(move || {
            let prepared = store
                .prepare_query(&crate::SparqlQueryRequest::all(OPEN))
                .unwrap();
            let result = store.run_query_reporting(&prepared, &token, std::io::sink(), |_, _| None);
            let _ = answer.send((result, ended.load(Ordering::SeqCst)));
        });
    }
    std::thread::sleep(Duration::from_secs(1));
    token.cancel();
    let (timed, timed_after) = timed.join().unwrap();
    let stopped = answered.recv_timeout(Duration::from_secs(30));
    let others = builds.load(Ordering::SeqCst);
    let _ = release.send(());
    assert!(
        !timed_after,
        "the read at its deadline returned only after the build ended"
    );
    let claim = timed
        .expect("an answer, not an error")
        .completeness
        .expect("a DL claim");
    assert!(!claim.complete, "{}", claim.header());
    assert!(
        claim
            .reasons
            .iter()
            .any(|r| r.text.starts_with("the request's time was up")),
        "{:?}",
        claim.reasons
    );
    let (stopped, stopped_after) = stopped.expect("the stopped read never returned");
    assert!(
        !stopped_after,
        "the stopped read returned only after the build ended"
    );
    assert!(cancelled(&stopped), "the stopped read: {stopped:?}");
    assert_eq!(others, 0, "upper snapshots built beside the held one");
    // The build went on: its read answers, complete.
    let built = builder.join().unwrap().expect("the builder's answer");
    assert!(built.completeness.expect("a DL claim").complete);
    seam::at(&store.dl().bounds, Point::UpperSnapshot); // the counting hook, unused, goes
}

/// A rematerialisation under the pipeline's own rules: it changes no stored row, so the
/// revision stays and only the publication is new, with no U1 recorded on it.
fn rematerialise_unchanged(store: &StoreService) {
    let revision = store.current_revision();
    let program = ReasonerConfig::for_mode(ReasoningMode::Owl2Dl)
        .materialised_program()
        .unwrap();
    store.rematerialise(program).unwrap();
    assert_eq!(
        store.current_revision(),
        revision,
        "premise: the rematerialisation changes no row"
    );
    assert!(
        PublicationBasis::upper(&store.engine().snapshot()).is_none(),
        "premise: the new publication has no U1 yet"
    );
}

/// Spec: a read that builds U1 for the latest publication leaves it as the root the next
/// commit changes. After a rematerialisation that changes no row and one read, a commit
/// whose change U1 can follow takes that change, and U1 after it is U1 built afresh.
#[test]
fn a_commit_after_a_read_of_an_unchanged_rematerialisation_takes_the_delta() {
    let (store, pipeline) = pipeline();
    rematerialise_unchanged(&store);
    let _ = view(&store);
    let read = PublicationBasis::upper(&store.engine().snapshot()).expect("the read's U1");
    assert_eq!(read.last, "read", "premise: the read built U1 afresh");
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :a0 a :F }");
    let committed = PublicationBasis::upper(&store.engine().snapshot()).expect("the commit's U1");
    assert_eq!(committed.last, "delta", "how the commit changed U1");
    assert_eq!(
        committed.compiled, read.compiled,
        "the compilation the read built"
    );
    assert_eq!(
        canonical(&upper_facts(&store, false).unwrap()),
        canonical(&upper_facts(&store, true).unwrap()),
        "U1 after the commit against U1 afresh"
    );
}

/// Spec: a commit's change of U1 is applied only to the U1 it was computed from. Where the
/// bounds hold another compilation of the same revision by the time the commit installs, the
/// change is not applied to it: the bounds let U1 go, and the next commit builds it afresh,
/// equal to U1 built from scratch. A forced mismatch, ordered by the seam: the other
/// compilation is put in place before the commit computes its change, a schedule no read is
/// known to run; it guards the install's own check.
#[test]
fn a_change_computed_from_one_compilation_is_not_applied_to_another() {
    let (store, pipeline) = pipeline();
    let base = store.current_revision();
    let other = Arc::clone(&store);
    seam::set(&store.dl().bounds, Point::Change, move || {
        let snapshot = other.engine().snapshot();
        let fresh = afresh(&other, &snapshot).0.expect("U1 afresh");
        let bounds = &other.dl().bounds;
        let mut slot = lock(&bounds.state);
        let held = slot.as_ref().expect("premise: the bounds hold U1");
        assert_eq!(held.revision, base, "premise: U1 of the commit's base");
        let off = held.off.clone();
        slot.current = Some(State {
            revision: base,
            upper: Ok(Arc::new(fresh)),
            last: "read",
            compiled: bounds.compiled(),
            kinds: None,
            off,
        });
    });
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :a0 a :F }");
    assert!(
        lock(&store.dl().bounds.state).is_none(),
        "the bounds let U1 go rather than apply the change to another compilation"
    );
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :a1 a :F }");
    let next = PublicationBasis::upper(&store.engine().snapshot()).expect("the next commit's U1");
    assert_eq!(next.last, "rebuilt", "how the next commit made U1");
    assert_eq!(
        canonical(&upper_facts(&store, false).unwrap()),
        canonical(&upper_facts(&store, true).unwrap()),
        "U1 after the next commit against U1 afresh"
    );
}

/// Spec: a read of a publication that is no longer the latest leaves the bounds' U1 as it is,
/// even at the same revision. Two rematerialisations that change no row publish twice at one
/// revision; a read of the first, once the second is out, builds U1 for its own publication
/// only.
#[test]
fn a_read_of_a_superseded_publication_of_the_same_revision_leaves_the_bounds() {
    let (store, _pipeline) = pipeline();
    let held = |store: &StoreService| {
        lock(&store.dl().bounds.state)
            .as_ref()
            .map(|s| (s.revision, s.compiled, s.last))
    };
    rematerialise_unchanged(&store);
    let superseded = store.engine().snapshot();
    rematerialise_unchanged(&store);
    assert!(!superseded.same_version(&store.engine().snapshot()));
    let before = held(&store);
    assert!(before.is_some(), "premise: the bounds hold U1");
    let read = view_until(&store, &superseded, None, None)
        .expect("read attempted")
        .expect("the superseded publication's view");
    assert_eq!(read.revision, superseded.revision());
    assert_eq!(
        PublicationBasis::upper(&superseded).map(|u| u.last),
        Some("read"),
        "premise: the read built U1 for its publication"
    );
    assert_eq!(held(&store), before, "the bounds' U1 after the read");
}

/// Spec: lists a merge prepared for one compilation of U1 are never spliced into another.
/// Where a read replaced the root with its own compilation of the same revision, the merge the
/// displaced compilation left in the mailbox stays out of the next commit's change: U1 after
/// the commit has the facts and the verdict of U1 built afresh. The displaced compilation's
/// pair is put in the mailbox as a finished merge leaves it; its lists are those of the
/// revision before, so that a splice of them shows in the facts.
#[test]
fn a_merge_prepared_for_a_displaced_compilation_is_not_spliced_into_the_next() {
    let (store, pipeline) = pipeline();
    let before = PublicationBasis::upper(&store.engine().snapshot()).expect("U1 of the members");
    let before = before.upper.expect("premise: U1 built");
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :b0 a :F }");
    let (revision, displaced) = {
        let slot = lock(&store.dl().bounds.state);
        let held = slot.as_ref().expect("premise: the bounds hold U1");
        (held.revision, held.compiled)
    };
    rematerialise_unchanged(&store);
    let _ = view(&store);
    let read = PublicationBasis::upper(&store.engine().snapshot()).expect("the read's U1");
    assert_ne!(
        read.compiled, displaced,
        "premise: the read built another compilation"
    );
    lock(&store.dl().bounds.compaction.0).latest =
        Some((revision, displaced, before.stack, before.eligible));
    update(&pipeline, "PREFIX : <urn:test:> INSERT DATA { :a0 a :F }");
    let committed = PublicationBasis::upper(&store.engine().snapshot()).expect("the commit's U1");
    assert_eq!(
        canonical(&upper_facts(&store, false).unwrap()),
        canonical(&upper_facts(&store, true).unwrap()),
        "U1 after the commit against U1 afresh"
    );
    let snapshot = store.engine().snapshot();
    let fresh = afresh(&store, &snapshot).0.expect("U1 afresh");
    assert_eq!(
        committed
            .upper
            .expect("the commit's U1")
            .proves_consistency(&snapshot),
        fresh.version.proves_consistency(&snapshot),
        "the verdict of U1 after the commit against U1 afresh"
    );
}
