//! No process-global setters: each test uses an independent store watch.

use super::*;
use crate::StoreConfig;

fn store(limit: u64) -> StoreService {
    // The store watch at `limit`; what is charged (the bounds' reading and keeping among it,
    // SYN-61) on a runtime of its own with room (`StoreService::with_runtime`: the config's
    // process memory stays the store's watch), so these tests reach the watch.
    let store = StoreService::with_runtime(
        StoreConfig {
            process_memory_bytes: crate::ProcessMemory::Bytes(limit),
            ..StoreConfig::in_memory()
        },
        Arc::new(crate::Runtime::new(0, 1 << 30)),
    )
    .unwrap();
    // An existential conclusion takes the U1 route, not the OWL 2 RL shortcut.
    store
        .update_str_ungated(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
             owl:someValuesFrom :B ] . :a a :A . }",
        )
        .unwrap();
    store
}

/// A store with a queries' pool of its own (what the bounds read and keep draw on), holding
/// `data` written past the pipeline (no commit builds U1: the first read does).
fn pooled(data: &str) -> StoreService {
    let store = StoreService::new(StoreConfig {
        total_query_memory_bytes: 1 << 30,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    store.update_str_ungated(data).unwrap();
    store
}

/// Leaves `room` bytes of the store's queries' pool free while the returned charge is held.
fn squeeze(store: &StoreService, room: usize) -> nrese_exec::Reservation {
    let pool = store.runtime().query_memory().expect("the queries' pool");
    let mut hold = nrese_exec::Reservation::new(Arc::new(store.envelope(None).part()));
    hold.charge(pool.limit() - pool.used() - room).unwrap();
    hold
}

/// An existential axiom (U1's route) and `n` members of its class: U1 has about two facts
/// each.
fn members(n: usize) -> String {
    let mut data = String::from(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
             owl:someValuesFrom :B ] .",
    );
    for i in 0..n {
        data.push_str(&format!(" :a{i} a :A ."));
    }
    data.push('}');
    data
}

/// A U1 the queries' memory refused is never kept: once memory is free again, the next read of
/// the same revision builds it (SYN-61).
#[test]
fn an_upper_bound_refused_for_memory_is_built_once_memory_is_free() {
    let store = pooled(&members(2_000));
    let hold = squeeze(&store, 4096);
    let refused = report(&store);
    assert!(
        refused
            .unavailable
            .as_deref()
            .is_some_and(|why| why.contains("memory")),
        "{refused:?}"
    );
    drop(hold);
    let after = report(&store);
    assert_eq!(after.unavailable, None, "{after:?}");
    assert!(after.upper_facts > 0, "{after:?}");
}

/// A refusal after eligibility was staged leaves both of
/// the old reader's versions usable and publishes U1 unavailable for the commit.
#[test]
fn a_successor_that_really_does_not_fit_drops_u1() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(
        StoreService::new(StoreConfig {
            total_query_memory_bytes: 1 << 29,
            ..StoreConfig::in_memory()
        })
        .unwrap(),
    );
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    pipeline.execute_update_str(&members(32)).unwrap();
    pipeline
        .execute_update_str(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA { :x a owl:NamedIndividual ,
          [ owl:complementOf [ owl:complementOf :A ] ] }",
        )
        .unwrap();
    let before = store.engine().snapshot();
    let upper = PublicationBasis::upper(&before).unwrap().upper.unwrap();
    let id = |iri| {
        before
            .lookup(nrese_rdf::NamedNodeRef::new_unchecked(iri).into())
            .unwrap()
            .raw()
    };
    let x = id("urn:test:x");
    let fact = [x, id(RDF_TYPE), id("urn:test:A")];
    assert!(upper.eligible.contains(fact));
    let count = upper.stack.len();
    let held = Arc::new(Mutex::new(None));
    let charge = Arc::clone(&held);
    let writer = Arc::clone(&store);
    seam::set(&store.dl().bounds, seam::Point::StageStack, move || {
        *lock(&charge) = Some(squeeze(&writer, 0));
    });
    seam::set(&store.dl().bounds, seam::Point::StackAttempted, move || {
        drop(
            lock(&held)
                .take()
                .expect("the stack was built with no room"),
        );
    });
    pipeline
        .execute_update_str("PREFIX : <urn:test:> INSERT DATA { :x a :A . :fresh a :A }")
        .unwrap();
    let current = store.engine().snapshot();
    assert!(current.revision() > before.revision());
    assert!(in_view(&current, fact));
    let published = PublicationBasis::upper(&current).unwrap();
    assert!(published.upper.is_err_and(|g| g.refused));
    assert!(upper.eligible.contains(fact));
    assert_eq!(upper.stack.len(), count);
    let pinned = view_until(&store, &before, None, None).unwrap().unwrap();
    assert!(in_view(&pinned.upper_snapshot().unwrap().unwrap(), fact));

    // The commit reported the refusal, and its pinned revision can now rebuild.
    let recovered = report(&store);
    assert_eq!(recovered.revision, current.revision());
    assert_eq!(recovered.unavailable, None, "{recovered:?}");
    let rebuilt =
        PublicationBasis::upper(&current).expect("the pinned revision retains its rebuild");
    assert!(rebuilt.upper.is_ok());
    assert_eq!(report(&store).last, "read");
}

/// What the bounds keep is charged while kept (SYN-61): the query-ontology cache's ontology
/// among it, beside U1's stack, so the charge is at least both.
#[test]
fn the_cached_ontology_is_charged_with_what_the_bounds_keep() {
    let mut data = members(1);
    data.pop();
    for i in 0..20_000 {
        data.push_str(&format!(" :a0 :note \"n{i}\" ."));
    }
    data.push('}');
    let store = pooled(&data);
    let report = report(&store);
    assert_eq!(report.unavailable, None, "{report:?}");
    let snapshot = store.engine().snapshot();
    let ontology = super::super::query::ontology_at(&store, &snapshot, &|| false).unwrap();
    let cached = nrese_dl::memory::ontology_bytes(ontology.value());
    let stack = PublicationBasis::upper(&snapshot)
        .unwrap()
        .upper
        .unwrap()
        .stack
        .packed_bytes();
    let kept = store.dl().bounds.kept().used();
    assert!(
        kept >= cached + stack,
        "{kept} bytes kept, the cached ontology {cached}, the stack's keys {stack}"
    );
}

/// The query ontology's charge goes with its last holder, not with the cache (SYN-61): a reader
/// still holding a revision's ontology after the cache moved to the next keeps it charged, so
/// the budget holds both.
#[test]
fn a_cached_ontology_a_reader_holds_stays_charged_after_the_cache_moves_on() {
    let mut data = members(1);
    data.pop();
    for i in 0..5_000 {
        data.push_str(&format!(" :a0 :note \"n{i}\" ."));
    }
    data.push('}');
    let store = pooled(&data);
    let first =
        super::super::query::ontology_at(&store, &store.engine().snapshot(), &|| false).unwrap();
    store
        .update_str_ungated("PREFIX : <urn:test:> INSERT DATA { :a0 :note \"more\" . }")
        .unwrap();
    let second =
        super::super::query::ontology_at(&store, &store.engine().snapshot(), &|| false).unwrap();
    let both = nrese_dl::memory::ontology_bytes(first.value())
        + nrese_dl::memory::ontology_bytes(second.value());
    let kept = store.dl().bounds.kept().used();
    assert!(
        kept >= both,
        "{kept} bytes kept while both revisions' ontologies ({both} bytes) are held"
    );
}

/// A generation the latest revision has passed is let go, with its charge, before U1 is built
/// afresh (SYN-61), so the build needs room for itself, not beside it: when the build of the
/// revision after a write past the pipeline begins, the bounds hold no older generation.
#[test]
fn a_superseded_generation_is_let_go_before_a_fresh_build() {
    let store = Arc::new(pooled(&members(2_000)));
    let first = report(&store);
    assert_eq!(first.unavailable, None, "{first:?}");
    store
        .update_str_ungated("PREFIX : <urn:test:> INSERT DATA { :extra a :A . }")
        .unwrap();
    // The revision of the generation the bounds hold as the build begins.
    let held = Arc::new(std::sync::Mutex::new(None));
    let (at, seen) = (Arc::clone(&store), Arc::clone(&held));
    seam::set(&store.dl().bounds, seam::Point::Build, move || {
        let generation = lock(&at.dl().bounds.state).as_ref().map(|s| s.revision);
        *seen.lock().unwrap() = Some(generation);
    });
    let after = report(&store);
    assert_eq!(after.unavailable, None, "{after:?}");
    assert_eq!(
        *held.lock().unwrap(),
        Some(None),
        "the generation held as the build of revision {} began (None: no build)",
        after.revision
    );
}

/// What is published only moves forward, a generation let go included (U1-P, SYN-61). A read
/// of a later revision lets the bounds' generation go, and its own U1 is refused for memory,
/// so nothing replaces it. A build of the older revision that finishes late (with U1
/// unavailable) then publishes nothing: a commit from that revision would carry it forward
/// as the later revision's U1.
#[test]
fn a_late_build_of_a_revision_a_read_let_go_publishes_nothing() {
    let store = pooled(&members(200));
    let first = report(&store);
    assert_eq!(first.unavailable, None, "{first:?}");
    // A reader holds the first revision's ontology, so its charge stays when the cache lets
    // it go before the next cold build (N1): the squeeze below leaves U1 itself no room.
    let reader =
        super::super::query::ontology_at(&store, &store.engine().snapshot(), &|| false).unwrap();
    store
        .update_str_ungated("PREFIX : <urn:test:> INSERT DATA { :extra a :A . }")
        .unwrap();
    let hold = squeeze(&store, 0);
    let refused = report(&store);
    drop(hold);
    drop(reader);
    let held = || lock(&store.dl().bounds.state).as_ref().map(|s| s.revision);
    assert_eq!(
        held(),
        None,
        "the bounds after the refused read: {refused:?}"
    );
    // The late build of the first revision, at its publication (a read's, afresh).
    let state = State {
        revision: first.revision,
        upper: Err(not_compiled()),
        last: "read",
        compiled: store.dl().bounds.compiled(),
        kinds: None,
        off: None,
    };
    publish(&mut lock(&store.dl().bounds.state), state);
    assert_eq!(
        held(),
        None,
        "revision {}'s late build published after revision {} let it go",
        first.revision,
        refused.revision
    );
}

/// Building a revision's view from a U1 the bounds keep allocates nothing store-scale it
/// hasn't charged first (SYN-61), the view's copies of U1's facts (24 bytes a fact) among it.
/// Measured against the bounds' budget (`nrese_exec::measure`, alone): what the build holds
/// beyond its charges stays well below those copies; left uncharged, they alone would exceed
/// it. U1 is built and its taxonomy kept before, by a commit and a read; a second commit's
/// change is U1's delta, so the measured read builds the view only.
#[test]
fn a_views_copies_of_the_upper_bound_are_charged_before_they_are_made() {
    if !nrese_exec::measure::alone() {
        return;
    }
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
    let store = Arc::new(
        StoreService::new(StoreConfig {
            total_query_memory_bytes: 1 << 30,
            ..StoreConfig::in_memory()
        })
        .unwrap(),
    );
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    let commit = |data: String| {
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(data)),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .unwrap();
    };
    // Twenty existentials: twenty facts of U1 a member.
    let mut data = String::from(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> INSERT DATA {",
    );
    for k in 0..20 {
        data.push_str(&format!(
            " :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p{k} ; \
             owl:someValuesFrom :B ] ."
        ));
    }
    for i in 0..2_000 {
        data.push_str(&format!(" :a{i} a :A ."));
    }
    data.push('}');
    commit(data);
    let before = report(&store);
    assert_eq!(before.unavailable, None, "{before:?}");
    commit("PREFIX : <urn:test:> INSERT DATA { :extra a :A . }".to_owned());
    let budget = Arc::clone(store.dl().bounds.kept());
    let ((), excess) = nrese_exec::measure::measure_within(&budget, || {
        let (_, v) = view(&store);
        assert!(
            !v.is_upper_materialised(),
            "building the view metadata must not eagerly materialise the upper snapshot"
        );
        let _ = v
            .upper_snapshot()
            .expect("upper bound present")
            .expect("upper snapshot fits");
    });
    let after = report(&store);
    assert_eq!(after.last, "delta", "{after:?}");
    let copies = after.upper_facts * std::mem::size_of::<EncodedTriple>();
    assert!(
        excess < copies / 2,
        "{excess} bytes held beyond the charge building the view of {} facts of U1 \
         ({copies} bytes of copies)",
        after.upper_facts
    );
}

/// What the bounds keep at a revision is charged to their budget while kept (SYN-61): U1's
/// own stack among it. The packed permutations and their tombstones give a lower bound
/// on the charge, before run lists, summaries and views are included.
#[test]
fn the_upper_bounds_stack_is_charged_while_it_is_kept() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let mut data = String::from(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
             owl:someValuesFrom :B ] .",
    );
    for i in 0..2_000 {
        data.push_str(&format!(" :a{i} a :A ."));
    }
    data.push('}');
    store.update_str_ungated(&data).unwrap();
    let report = report(&store);
    assert_eq!(report.unavailable, None, "{report:?}");
    let snapshot = store.engine().snapshot();
    let keys = PublicationBasis::upper(&snapshot)
        .unwrap()
        .upper
        .unwrap()
        .stack
        .packed_bytes();
    assert!(keys > 0);
    let kept = store.dl().bounds.kept().used();
    assert!(
        kept >= keys,
        "{kept} bytes kept for {} facts of U1 ({keys} bytes of its stack's keys)",
        report.upper_facts
    );
}

/// U1's build reads the whole materialised view as its evaluation's input (SYN-61): that
/// scratch is charged to the bounds' budget while it is held, so the budget's peak is at least
/// the view's facts as 24-byte keys. The view is many values of one individual, so U1's own
/// facts (an individual's few, `owl:Thing` among them) stay far below it.
#[test]
fn the_upper_bounds_build_input_is_charged_while_it_is_held() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let mut data = String::from(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
             owl:someValuesFrom :B ] . :a a :A .",
    );
    for i in 0..20_000 {
        data.push_str(&format!(" :a :note \"n{i}\" ."));
    }
    data.push('}');
    store.update_str_ungated(&data).unwrap();
    let report = report(&store);
    assert_eq!(report.unavailable, None, "{report:?}");
    let view = store
        .engine()
        .snapshot()
        .count_in(ReadModel::Materialised, &nrese_engine::QuadPattern::all())
        .at_least();
    let input = usize::try_from(view).unwrap() * std::mem::size_of::<[u64; 3]>();
    let peak = store.dl().bounds.kept().peak();
    assert!(
        peak >= input,
        "peak {peak} bytes while reading {view} facts ({input} bytes) for {} facts of U1",
        report.upper_facts
    );
}

#[test]
fn embedded_low_memory_bounds_are_unavailable_on_every_build_path() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let store = store(1);
    assert_eq!(
        super::super::classification::options(&store).max_memory,
        Some(1)
    );
    assert!(upper_facts(&store, true).is_none(), "fresh diagnostic U1");
    let report = report(&store);
    assert!(report.unavailable.as_deref().unwrap().contains("stopped"));
    assert!(upper_facts(&store, false).is_none(), "cached read U1");
    // A distinct store ensures prepare cannot just reuse an unavailable read result.
    let store = self::store(1);
    let tx = store.engine().transaction();
    let prepared = prepare(&store, &tx, nrese_reasoner::eval::NEVER, false);
    assert!(!prepared.proves_consistency);
    assert!(matches!(prepared.prepared, Prepared::Rebuilt(upper) if upper.is_err()));
}

/// REAS-3 (C17). Spec (`GaveUp`'s docs and SYN-61: what memory refused is
/// never kept, the next read builds it again): a U1 the process's memory stopped is not kept for
/// its revision, on a read's build and on a commit's. Kept, every later reader of the revision
/// is answered by the lower bound alone (dl/query/mod.rs: the view's `unavailable`) until the
/// next commit, though memory may be free again.
#[test]
fn an_upper_bound_the_process_memory_stopped_is_not_kept() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let kept = |store: &StoreService| {
        lock(&store.dl().bounds.state)
            .as_ref()
            .is_some_and(|s| s.upper.as_ref().is_err_and(|g| !g.refused))
    };
    let store = store(1);
    assert!(
        report(&store).unavailable.is_some(),
        "the process's memory stops U1"
    );
    assert!(
        !kept(&store),
        "a read keeps no U1 the process's memory stopped"
    );
    let store = self::store(1);
    let tx = store.engine().transaction();
    let prepared = prepare(&store, &tx, nrese_reasoner::eval::NEVER, false);
    assert!(
        matches!(&prepared.prepared, Prepared::Rebuilt(upper) if upper.is_err()),
        "the commit's U1 is stopped too"
    );
    let compiled = prepared.published(&store, tx.base()).compiled();
    install(&store, prepared, compiled, tx.base().revision() + 1);
    assert!(
        !kept(&store),
        "a commit installs no U1 the process's memory stopped"
    );
}

/// Spec (`afresh`: the route, its signature and the normalisation polled on the memory watch,
/// as U1's build is): a watch past its limit at the preparation's first poll stops U1 there,
/// before the normalisation's work and the build, as the preparation's stop by memory.
#[test]
fn an_upper_bound_the_process_memory_stops_is_stopped_in_its_preparation() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let store = store(1);
    let unavailable = report(&store).unavailable.expect("U1 is stopped");
    assert!(
        unavailable.contains("the upper bound's preparation was stopped")
            && unavailable.contains("memory"),
        "{unavailable}"
    );
}

#[test]
fn embedded_zero_memory_policy_leaves_bounds_enabled() {
    let store = store(0);
    assert!(!store.memory_stop().exceeded(), "a zero limit never stops");
    assert_eq!(
        super::super::classification::options(&store).max_memory,
        Some(0)
    );
    let fresh = upper_facts(&store, true).expect("fresh U1 with disabled watch");
    assert!(!fresh.is_empty());
    assert!(report(&store).unavailable.is_none());
    assert_eq!(upper_facts(&store, false).unwrap(), fresh);
    let tx = store.engine().transaction();
    assert!(prepare(&store, &tx, nrese_reasoner::eval::NEVER, false).proves_consistency);
}

#[test]
fn embedded_low_memory_stops_maintenance_of_an_existing_upper_bound() {
    if !nrese_exec::memory::READS_MEMORY {
        return;
    }
    let store = store(1);
    // A writer's ids: the seeded U1 is published state, whose names are shared.
    let mut tx = store.engine().transaction();
    source::intern_vocabulary(&tx);
    let ontology = source::read_snapshot(tx.base(), &Default::default(), &|| false).unwrap();
    let normalised = nrese_owl::normalise(&ontology);
    // Seed the existing U1 without a watch, as if the process had been below its
    // budget at the prior revision. The next preparation must carry its own watch.
    let upper = Upper::build(
        &ontology,
        &normalised,
        tx.base(),
        &|t| Some(tx.intern(t)),
        nrese_reasoner::eval::NEVER,
        store.dl().bounds.kept(),
    )
    .unwrap();
    publish(
        &mut lock(&store.dl().bounds.state),
        State {
            revision: tx.base().revision(),
            upper: Ok(Arc::new(upper)),
            last: "read",
            compiled: store.dl().bounds.compiled(),
            kinds: None,
            // Off the RL route for a reason an insert leaves standing: the commit is a change.
            off: Some(Arc::new(Off::Profile(nrese_owl::profile::Outside::Any))),
        },
    );
    let quad = nrese_rdf::Quad::new(
        nrese_rdf::NamedNode::new_unchecked("urn:test:b"),
        nrese_rdf::vocab::rdf::TYPE,
        nrese_rdf::NamedNode::new_unchecked("urn:test:A"),
        nrese_rdf::GraphName::DefaultGraph,
    );
    tx.insert(quad.as_ref());
    let prepared = prepare(&store, &tx, nrese_reasoner::eval::NEVER, false);
    assert!(!prepared.proves_consistency);
    assert!(matches!(prepared.prepared, Prepared::Rebuilt(upper) if upper.is_err()));
}

/// REAS-2, U1. Spec (a stop is an error the
/// consumer has to handle, never an answer): U1's change for a commit ends at its stop. U1
/// built over an existential axiom and one member, then a change deleting 16 × `POLL_UNITS`
/// facts U1 doesn't hold, the stop firing at its first ask after the first of their view
/// lookups: the change gives up, and no more than one lookup is made after the stop fired.
/// Read as "not in the view", a stopped lookup kept every deleted fact after it, and the
/// keep looked each one up.
#[test]
fn a_change_s_deleted_facts_are_looked_up_until_its_stop() {
    use crate::witness::{self, Site};
    let n = 16 * u64::from(nrese_exec::POLL_UNITS);
    let store = pooled(&members(1));
    let tx = store.engine().transaction();
    source::intern_vocabulary(&tx);
    let ontology = source::read_snapshot(tx.base(), &Default::default(), &|| false).unwrap();
    let normalised = nrese_owl::normalise(&ontology);
    let upper = Upper::build(
        &ontology,
        &normalised,
        tx.base(),
        &|t| Some(tx.intern(t)),
        nrese_reasoner::eval::NEVER,
        store.dl().bounds.kept(),
    )
    .unwrap();
    // Ids no term has: facts in neither U1's program nor the view.
    let deleted: Vec<Triple> = (0..n).map(|i| [1 << 40 | i, 1 << 41, 1 << 42]).collect();
    let first = witness::FirstWork::new(Site::InView);
    let stop = || first.ask();
    let change = upper.change(tx.base(), &[], &deleted, &stop);
    let after = first.after();
    assert!(
        after <= 1,
        "{after} view lookups after the stop fired, of {n}: at most the one that saw it"
    );
    assert!(change.is_err(), "a stopped change gives up");
}

/// Spec (the lower bound's docs: the TBox's taxonomy is computed within `dl.timeout`, and one
/// left incomplete still gives only entailed subsumptions; a stop, like what memory refused,
/// is its read's, not its compilation's): a taxonomy its deadline stopped serves that read and
/// isn't kept, so the next read, with its own time, decides the subsumption, and L holds the
/// membership it gives as on a store never stopped.
#[test]
fn a_taxonomy_its_deadline_stopped_is_not_kept_for_the_next_read() {
    // `:a` is a `:D` only through the TBox (`:A` is under `∃p.:B`, which is under `:D`):
    // the RL rules can't follow the existential, so L gets it from the taxonomy alone.
    let data = "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
             owl:someValuesFrom :B ] .
           [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ]
             rdfs:subClassOf :D .
           :a a :A . }";
    let never_stopped = report(&pooled(data));
    assert!(
        never_stopped.lower_facts > 0,
        "the guard: L holds the membership {never_stopped:?}"
    );
    let store = pooled(data);
    seam::set(&store.dl().bounds, seam::Point::TaxonomyDeadline, || {});
    let stopped = report(&store);
    assert!(
        stopped.lower_facts < never_stopped.lower_facts,
        "the premise: the stopped taxonomy leaves L without it {stopped:?}"
    );
    let next = report(&store);
    assert_eq!(
        next.lower_facts, never_stopped.lower_facts,
        "the next read decides as a store never stopped: {next:?}"
    );
}

/// One commit under `owl2-dl` makes one process-memory watch and shares it across rule
/// maintenance, DL bounds preparation and the ill-typed check; a second commit makes its own
/// fresh one. The witness is the watches made, not the readings: a shared watch may read again
/// when a commit outlasts [`nrese_exec::memory::MemoryWatch::INTERVAL_MICROS`], and that is
/// correct. A fresh watch reads at its first poll, so each commit reads at least once.
#[test]
fn a_dl_commit_shares_one_memory_watch_across_all_phases() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

    static READS: AtomicUsize = AtomicUsize::new(0);
    fn count_read() -> nrese_exec::memory::Reading {
        READS.fetch_add(1, Ordering::SeqCst);
        Ok(1 << 20)
    }

    let run_case = |label: &str, config: StoreConfig, seed: &str| {
        let store = Arc::new(StoreService::new(config).unwrap());
        let pipeline = crate::MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
                ReasoningMode::Owl2Dl,
            ))),
        );
        pipeline.execute_update_str(seed).unwrap();
        // Prime steady state on commit 1 (bounds built or RL route recorded).
        pipeline
            .execute_update_str("PREFIX : <urn:test:> INSERT DATA { :seed a :A . }")
            .unwrap();

        let commit = |update: &str| {
            READS.store(0, Ordering::SeqCst);
            crate::service::test_memory_watch::with(1 << 30, count_read, || {
                pipeline.execute_update_str(update).unwrap();
                (
                    crate::service::test_memory_watch::made(),
                    READS.load(Ordering::SeqCst),
                )
            })
        };
        let (made, reads) = commit("PREFIX : <urn:test:> INSERT DATA { :x1 a :A . }");
        assert_eq!(made, 1, "{label}: one commit makes one memory watch");
        assert!(reads >= 1, "{label}: and reads process memory through it");

        // A second commit right after makes its own, which reads at its first poll.
        let (made, reads) = commit("PREFIX : <urn:test:> INSERT DATA { :x2 a :A . }");
        assert_eq!(made, 1, "{label}: each commit makes its own memory watch");
        assert!(reads >= 1, "{label}: and takes its own admission reading");
    };

    run_case(
        "rl-route",
        StoreConfig::in_memory(),
        "PREFIX : <urn:test:> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf :B . :a0 a :A . }",
    );
    run_case("u1-route", StoreConfig::in_memory(), &members(4));
    let mut unchecked = StoreConfig::in_memory();
    unchecked.dl.consistency = super::super::config::DlConsistency::Off;
    run_case(
        "rl-route-consistency-off",
        unchecked,
        "PREFIX : <urn:test:> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { :A rdfs:subClassOf :B . :a0 a :A . }",
    );
}

/// When a commit's shared watch starts below the limit during RL maintenance and crosses it
/// before U1 maintenance polls after the watch interval, U1 is refused for memory and not kept,
/// while with `dl.consistency = off` (where the DL gate does not judge commits) the commit
/// itself still publishes and a later read rebuilds U1 once memory is below.
#[test]
fn a_commit_watch_that_trips_during_dl_preparation_refuses_u1_without_keeping_it() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

    static OVER: AtomicBool = AtomicBool::new(false);
    fn read_switchable() -> nrese_exec::memory::Reading {
        Ok(if OVER.load(Ordering::SeqCst) {
            2 << 30
        } else {
            1 << 20
        })
    }

    let mut config = StoreConfig::in_memory();
    config.dl.consistency = super::super::config::DlConsistency::Off;
    let store = Arc::new(StoreService::new(config).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    pipeline.execute_update_str(&members(4)).unwrap();
    pipeline
        .execute_update_str("PREFIX : <urn:test:> INSERT DATA { :seed a :A . }")
        .unwrap();

    OVER.store(false, Ordering::SeqCst);
    seam::set(&store.dl().bounds, seam::Point::Change, || {
        std::thread::sleep(Duration::from_micros(
            nrese_exec::memory::MemoryWatch::INTERVAL_MICROS + 2_000,
        ));
        OVER.store(true, Ordering::SeqCst);
    });
    crate::service::test_memory_watch::with(1 << 30, read_switchable, || {
        pipeline
            .execute_update_str("PREFIX : <urn:test:> INSERT DATA { :x1 a :A . }")
            .unwrap();
    });
    OVER.store(false, Ordering::SeqCst);

    let snapshot = store.engine().snapshot();
    let published = PublicationBasis::upper(&snapshot).expect("commit published upper status");
    assert!(
        published.refused(),
        "U1 stopped by the commit's shared watch must be refused (not kept)"
    );
    assert!(
        lock(&store.dl().bounds.state).is_none(),
        "a refused U1 must not stay installed in bounds state"
    );
    let recovered = report(&store);
    assert_eq!(recovered.unavailable, None, "{recovered:?}");
}

/// Closed queries decide from the gap signature without allocating the upper bound's derived
/// snapshot; when the queries' pool has no room for that snapshot, a closed query stays complete,
/// an open query fails closed with the exact memory refusal message (and is refused under Exact),
/// and the same open query succeeds on the same revision once memory is free.
#[test]
fn closed_query_succeeds_without_room_for_upper_snapshot_and_open_query_fails_closed_until_free() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

    let store = Arc::new(
        StoreService::new(StoreConfig {
            total_query_memory_bytes: 1 << 30,
            ..StoreConfig::in_memory()
        })
        .unwrap(),
    );
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    let commit = |data: String| {
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(data)),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .unwrap();
    };
    let mut data = String::from(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA {
           :F a owl:Class . :f0 a :F .
           :Open a owl:Class . :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :Open ] ] .",
    );
    for k in 0..20 {
        data.push_str(&format!(
            " :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p{k} ; \
             owl:someValuesFrom :B ] ."
        ));
    }
    for i in 0..2_000 {
        data.push_str(&format!(" :a{i} a :A ."));
    }
    data.push('}');
    commit(data);
    // Warm the taxonomy on revision 1, then advance by delta so revision 2 has no cached View.
    let warm = store
        .execute_query(&crate::SparqlQueryRequest::all(
            "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :F }",
        ))
        .unwrap();
    assert!(warm.completeness.expect("claim").complete);
    commit("PREFIX : <urn:test:> INSERT DATA { :extra a :A . }".to_owned());

    // Leave enough room for a small closed query evaluation and view metadata, but far too little
    // for copying ~40,000 upper-bound triples into a derived Snapshot (~1+ MiB).
    let hold = squeeze(&store, 128 * 1024);

    let closed = store
        .execute_query(&crate::SparqlQueryRequest::all(
            "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :F }",
        ))
        .unwrap();
    let closed_claim = closed.completeness.expect("closed claim");
    assert!(
        closed_claim.complete,
        "closed query should not require materialising the upper snapshot: {}",
        closed_claim.header()
    );

    let open_q = "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }";
    let open_refused = store
        .execute_query(&crate::SparqlQueryRequest::all(open_q))
        .unwrap();
    let open_claim = open_refused.completeness.expect("open claim");
    assert!(
        !open_claim.complete,
        "open query without budget for the upper snapshot must fail closed"
    );
    assert!(
        open_claim
            .header()
            .contains("the upper bound isn't available: its view doesn't fit the queries' memory"),
        "unexpected refusal header: {}",
        open_claim.header()
    );

    let mut exact_req = crate::SparqlQueryRequest::all(open_q);
    exact_req.dl_answers = Some(super::super::DlAnswers::Exact);
    let exact_err = store.execute_query(&exact_req).unwrap_err();
    assert!(
        matches!(exact_err, crate::StoreError::Incomplete(ref info) if info.status.header().contains(
            "the upper bound isn't available: its view doesn't fit the queries' memory"
        )),
        "expected Exact refusal for upper-view memory, got {exact_err:?}"
    );

    // Free memory and re-run the same open query on the same revision: must succeed and recover.
    drop(hold);
    let open_ok = store
        .execute_query(&crate::SparqlQueryRequest::all(open_q))
        .unwrap();
    let ok_claim = open_ok.completeness.expect("recovered claim");
    assert!(
        ok_claim.complete,
        "open query must recover once memory is free: {}",
        ok_claim.header()
    );
    let payload: serde_json::Value = serde_json::from_slice(&open_ok.payload).unwrap();
    assert_eq!(
        payload["results"]["bindings"],
        serde_json::json!([{"x":{"type":"uri","value":"urn:test:x"}}])
    );
}

/// Closed, sound-only, CONSTRUCT, non-monotone, lower-true ASK, typed `owl:sameAs`, and
/// EXPLAIN queries leave the cached `View`'s upper snapshot unmaterialised; the first open
/// SELECT/ASK materialises it on demand and returns complete answers.
#[test]
fn closed_and_lower_only_queries_do_not_materialise_the_upper_snapshot() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    pipeline
        .execute_update_str(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA {
               :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] .
               :F a owl:Class . :f0 a :F .
               :Open a owl:Class . :known a :Open .
               :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :Open ] ] .
               :a0 a :A .
             }",
        )
        .unwrap();

    let run = |query: &str, mode: Option<super::super::DlAnswers>| {
        let mut req = crate::SparqlQueryRequest::all(query);
        req.dl_answers = mode;
        store.execute_query(&req).unwrap()
    };
    let is_built = || {
        let (_, v) = view(&store);
        v.is_upper_materialised()
    };

    // 1. Closed SELECT
    let r = run("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :F }", None);
    assert!(r.completeness.expect("claim").complete);
    assert!(!is_built(), "closed SELECT must not materialise upper");

    // 2. Closed ASK
    let r = run("PREFIX : <urn:test:> ASK { :f0 a :F }", None);
    assert!(r.completeness.expect("claim").complete);
    assert!(!is_built(), "closed ASK must not materialise upper");

    // 3. Sound-only SELECT on open class
    let r = run(
        "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }",
        Some(super::super::DlAnswers::Sound),
    );
    assert!(!r.completeness.expect("claim").complete);
    assert!(!is_built(), "Sound SELECT must not materialise upper");

    // 4. CONSTRUCT over open class
    let r = run(
        "PREFIX : <urn:test:> CONSTRUCT { ?x a :Out } WHERE { ?x a :Open }",
        None,
    );
    assert!(!r.completeness.expect("claim").complete);
    assert!(!is_built(), "CONSTRUCT must not materialise upper");

    // 5. Non-monotone OPTIONAL over open class
    let r = run(
        "PREFIX : <urn:test:> SELECT ?x ?y WHERE { ?x a :F OPTIONAL { ?x a :Open . BIND(?x AS ?y) } }",
        None,
    );
    assert!(!r.completeness.expect("claim").complete);
    assert!(
        !is_built(),
        "OPTIONAL over open class must not materialise upper"
    );

    // 6. Lower-true ASK over open class (:known a :Open is in L)
    let r = run("PREFIX : <urn:test:> ASK { :known a :Open }", None);
    assert!(r.completeness.expect("claim").complete);
    assert!(!is_built(), "lower-true ASK must not materialise upper");

    // 7. Typed owl:sameAs check (queries untyped_same_as via upper_exists)
    let _ = run(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> ASK { :f0 owl:sameAs :a0 }",
        None,
    );
    assert!(
        !is_built(),
        "typed owl:sameAs check must not materialise upper"
    );

    // 8. Open SELECT finally materialises the upper snapshot on demand and returns complete answers.
    let open = run("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }", None);
    assert!(open.completeness.expect("claim").complete);
    assert!(
        is_built(),
        "open SELECT must materialise upper snapshot on demand"
    );
    let payload: serde_json::Value = serde_json::from_slice(&open.payload).unwrap();
    let mut vals: Vec<&str> = payload["results"]["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["x"]["value"].as_str().unwrap())
        .collect();
    vals.sort_unstable();
    assert_eq!(vals, vec!["urn:test:known", "urn:test:x"]);
}

/// Across a sequence of commits (delta inserts/deletes, schema changes, `dl::lower` union
/// subsumptions, `owl:sameAs` equality classes, and `owl:Thing ⊑ :Univ`), every query kind
/// returns exact, non-stale answers on both the latest revision and pinned earlier snapshots.
#[test]
fn every_query_kind_sees_consistent_answers_across_commits_with_lazy_upper_view() {
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    let pipeline = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Dl,
        ))),
    );
    let apply = |text: &str| {
        pipeline
            .apply(
                crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(text)),
                &crate::Requester::all(),
                &crate::MutationTicket::new(),
            )
            .unwrap();
    };
    let bindings = |query: &str, mode: Option<super::super::DlAnswers>| -> (Vec<String>, bool) {
        let mut req = crate::SparqlQueryRequest::all(query);
        req.dl_answers = mode;
        let res = store.execute_query(&req).unwrap();
        let complete = res.completeness.expect("claim").complete;
        let payload: serde_json::Value = serde_json::from_slice(&res.payload).unwrap();
        let mut rows: Vec<String> = payload["results"]["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["x"]["value"].as_str().unwrap().to_owned())
            .collect();
        rows.sort();
        (rows, complete)
    };
    let ask = |query: &str| -> (bool, bool) {
        let res = store
            .execute_query(&crate::SparqlQueryRequest::all(query))
            .unwrap();
        let complete = res.completeness.expect("claim").complete;
        let payload: serde_json::Value = serde_json::from_slice(&res.payload).unwrap();
        (payload["boolean"].as_bool().unwrap(), complete)
    };

    // Commit 1: existential (skolem-only-gap on :B), union-on-right (lower membership :B2 ⊑ :E),
    // closed class :F, and open double-negation :Open.
    apply(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA {
           :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] .
           :U rdfs:subClassOf [ owl:unionOf ( :U1 :U2 ) ] .
           :U1 rdfs:subClassOf :E . :U2 rdfs:subClassOf :E .
           :F a owl:Class . :f0 a :F .
           :Open a owl:Class .
           :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :Open ] ] .
           :a0 a :A . :u0 a :U .
         }",
    );
    let rev1 = store.engine().snapshot();

    // Closed SELECT & ASK
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :F }", None),
        (vec!["urn:test:f0".to_owned()], true)
    );
    assert_eq!(ask("PREFIX : <urn:test:> ASK { :f0 a :F }"), (true, true));
    // Skolem-only-gap SELECT on :B (only Skolem witness in gap, named answers empty)
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :B }", None),
        (vec![], true)
    );
    // Lower-bound taxonomy membership on :E
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :E }", None),
        (vec!["urn:test:u0".to_owned()], true)
    );
    // Open SELECT, open ASK (proved true & refuted false), Sound, Exact, CONSTRUCT, OPTIONAL
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }", None),
        (vec!["urn:test:x".to_owned()], true)
    );
    assert_eq!(
        bindings(
            "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }",
            Some(super::super::DlAnswers::Exact)
        ),
        (vec!["urn:test:x".to_owned()], true)
    );
    assert_eq!(
        bindings(
            "PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }",
            Some(super::super::DlAnswers::Sound)
        ),
        (vec![], false)
    );
    assert_eq!(ask("PREFIX : <urn:test:> ASK { :x a :Open }"), (true, true));
    assert_eq!(
        ask("PREFIX : <urn:test:> ASK { :f0 a :Open }"),
        (false, true)
    );
    let construct = store
        .execute_query(&crate::SparqlQueryRequest::all(
            "PREFIX : <urn:test:> CONSTRUCT { ?x a :Out } WHERE { ?x a :F }",
        ))
        .unwrap();
    assert!(construct.completeness.expect("construct claim").complete);
    let opt = store
        .execute_query(&crate::SparqlQueryRequest::all(
            "PREFIX : <urn:test:> SELECT ?x ?y WHERE { ?x a :F OPTIONAL { ?x a :Open . BIND(?x AS ?y) } }",
        ))
        .unwrap();
    assert!(!opt.completeness.expect("optional claim").complete);

    // Commit 2: delta insert (:f1 a :F, :x2 a :Open) — verify lazy view sees new revision, not rev1.
    apply("PREFIX : <urn:test:> INSERT DATA { :f1 a :F . :x2 a :Open . }");
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :F }", None),
        (
            vec!["urn:test:f0".to_owned(), "urn:test:f1".to_owned()],
            true
        )
    );
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }", None),
        (
            vec!["urn:test:x".to_owned(), "urn:test:x2".to_owned()],
            true
        )
    );
    // Pinned rev1 still builds its own consistent view with rev1's exact state.
    let v1 = view_until(&store, &rev1, None, None).unwrap().unwrap();
    assert_eq!(v1.revision, rev1.revision());
    assert!(v1.upper_snapshot().unwrap().is_ok());
    // And it answers as revision 1 did: commit 2's `:f1` and `:x2` are in neither.
    let pinned = |query: &str| -> (Vec<String>, &'static str) {
        let (text, status, _) = crate::dl::query::cancellation_tests::read_at(&store, &rev1, query);
        let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut rows: Vec<String> = payload["results"]["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["x"]["value"].as_str().unwrap().to_owned())
            .collect();
        rows.sort();
        (rows, status)
    };
    assert_eq!(
        pinned("SELECT ?x WHERE { ?x a :F }"),
        (vec!["urn:test:f0".to_owned()], "complete"),
        "the pinned revision's closed class"
    );
    assert_eq!(
        pinned("SELECT ?x WHERE { ?x a :Open }"),
        (vec!["urn:test:x".to_owned()], "complete"),
        "the pinned revision's open class"
    );

    // Commit 3: delta delete (:f1 a :F, :x2 a :Open)
    apply("PREFIX : <urn:test:> DELETE DATA { :f1 a :F . :x2 a :Open . }");
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :F }", None),
        (vec!["urn:test:f0".to_owned()], true)
    );
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }", None),
        (vec!["urn:test:x".to_owned()], true)
    );

    // Commit 4: add owl:sameAs equality class (:x owl:sameAs :y) — tests non-empty classes path.
    apply(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         INSERT DATA { :x owl:sameAs :y . }",
    );
    assert_eq!(
        bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Open }", None),
        (vec!["urn:test:x".to_owned(), "urn:test:y".to_owned()], true)
    );
    assert_eq!(
        ask(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#> ASK { :x owl:sameAs :y }"
        ),
        (true, true)
    );

    // Commit 5: add owl:Thing ⊑ :Univ (triggers u1:domain / every_name check).
    apply(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
         INSERT DATA { owl:Thing rdfs:subClassOf :Univ . }",
    );
    let (_, univ_complete) = bindings("PREFIX : <urn:test:> SELECT ?x WHERE { ?x a :Univ }", None);
    assert!(
        !univ_complete,
        "universal class holding of every name must not claim complete over individuals alone"
    );
}

/// Spec (*OWL 2 Mapping to RDF* §3.2.1: a header's statement by an undeclared property is an
/// annotation; the Direct Semantics gives annotations no meaning): a store whose header alone
/// holds a literal of no value is consistent, and its list of classes complete. The list is kept
/// for the revision, so it is told again as it was, with no memory left to read the ontology a
/// second time, and after the mode was registered anew.
#[test]
fn a_kept_list_beside_a_headers_literal_of_no_value_needs_no_second_reading() {
    let store = pooled(
        "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
         PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
         INSERT DATA { :o a owl:Ontology ; :note \"abc\"^^xsd:integer . }",
    );
    store.use_dl(true, false);
    let told = || {
        let report = store.classify(&crate::ReadScope::All).expect("the classes");
        (report.consistency.as_str(), report.complete())
    };
    assert_eq!(told(), ("consistent", true), "the first");
    store.use_dl(true, false);
    let _held = squeeze(&store, 0);
    assert_eq!(told(), ("consistent", true), "again, with no room");
}
