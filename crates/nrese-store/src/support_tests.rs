//! The support graph sets and the closure that decides what their cap left open, when the
//! rules change (`Supports::use_rules`) between a read's steps.

use nrese_engine::Transaction;
use nrese_sparql::{GraphPatterns, ReadView};

use super::*;
use crate::order_of_names_tests::{in_reverse, name};

const EX: &str = "http://example.com/";

/// A store with `C ⊑ D` in the default graph and `w a C` in 17 graphs (g00 to g16), its
/// OWL 2 RL closure and rules in place: `w a D` has 17 support sets, one past the default cap
/// of 16, which leaves g16's out (graphs in IRI order).
fn past_the_cap() -> crate::StoreService {
    let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    let graphs: String = (0..17)
        .map(|g| format!("GRAPH <{EX}g{g:02}> {{ <{EX}w> a <{EX}C> }} "))
        .collect();
    let reasoner = nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default());
    crate::MutationPipeline::new(Arc::new(store.clone()), Arc::new(reasoner))
        .execute_update(&crate::SparqlUpdateRequest::new(format!(
            "INSERT DATA {{ <{EX}C> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <{EX}D> . \
             {graphs} }}"
        )))
        .unwrap();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)
        .unwrap();
    store.use_reasoning_rules(Some(nrese_reasoner::rulesets::Ruleset::Owl2Rl.into()));
    store
}

/// `w a D`, in `snapshot`'s ids, as an inferred statement.
fn w_a_d(snapshot: &Snapshot) -> EncodedQuad {
    let id = |iri: &str| {
        snapshot
            .lookup(nrese_rdf::NamedNode::new_unchecked(iri).as_ref().into())
            .unwrap()
    };
    EncodedQuad::new(
        id(&format!("{EX}w")),
        id("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        id(&format!("{EX}D")),
        TermId::DEFAULT_GRAPH,
    )
}

/// Spec: config.rs (`StoreConfig::support_sets`): a reader none of a statement's kept sets
/// fits is decided by the closure of its graphs, under the rules the sets come from. A
/// repository's rules can change at any time (its reasoning switched off: `use_rules(None)`),
/// also while a read runs; the read then answers by the rules its sets were computed with,
/// and nothing it makes is kept for the rules now in place. g16's
/// reader, past the cap: its sets, then the rules switched off, then its view.
#[test]
fn a_rule_change_during_a_read_leaves_it_its_rules_and_keeps_nothing_of_it() {
    let store = past_the_cap();
    let supports = store.supports();
    let snapshot = store.read_snapshot(None).unwrap();
    let compilation = Compilation {
        hide_unnamed_classes: false,
        by_representatives: false,
        compact: false,
        cap: 16,
        replica: false,
    };
    let working = Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: None,
    };
    let access = Arc::new(GraphAccess {
        patterns: GraphPatterns {
            graphs: vec![format!("{EX}g16")],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    });
    // The read's steps as `Supports::view` takes them: its cell with the rules in place,
    // its sets, then (the rules switched off meanwhile) its view.
    let (_, generation) = supports.cell_for(&snapshot).unwrap();
    let sets = supports
        .compute(&snapshot, &generation, compilation, &working)
        .unwrap()
        .unwrap();
    supports.use_rules(None);
    let rules = generation.rules.as_ref().expect("the rules in place");
    let within = || supports.within(&snapshot, &access, rules, compilation, &working);
    let view = supports
        .build_view(
            &snapshot,
            &access,
            &sets,
            within,
            generation.epoch,
            &working,
        )
        .unwrap();
    assert!(
        view.contains_in(ReadModel::Inferred, &w_a_d(&snapshot)),
        "g16's reader derives w a D"
    );
    let state = supports.state();
    assert!(
        state.readers.is_empty() && state.computed.is_none(),
        "kept for the rules now in place"
    );
}

/// Spec: an update's `WHERE` reads what its requester's queries read ([`crate::scopes::resolve`], PR #50),
/// under the update's cancellation. Its read
/// source, cancelled while it makes the requester's view, fails as cancelled and keeps
/// nothing; a requester of every graph reads the data as stored, and has none.
#[test]
fn an_updates_read_source_stops_with_its_cancellation() {
    let store = past_the_cap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let context = store.update_context(store.envelope(None), &cancelled);
    let reader = crate::Requester::new(
        crate::ReadScope::Graphs(Arc::new(GraphAccess {
            patterns: GraphPatterns {
                graphs: vec![format!("{EX}g16")],
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            inferred_by_support: true,
            ..GraphAccess::default()
        })),
        crate::WriteScope::All,
    );
    assert!(
        context
            .update_options(&crate::Requester::all(), None)
            .read
            .is_none()
    );
    let read = context
        .update_options(&reader, None)
        .read
        .expect("a reader by support reads its view");
    let before = store.support_statistics();
    let tx = store.engine().transaction();
    let state = nrese_sparql::ReadSource::state(&*read, &tx, &Arc::new(Budget::unlimited()));
    assert!(
        matches!(state, Err(nrese_sparql::QueryEvaluationError::Cancelled)),
        "{:?}",
        state.map(|_| ())
    );
    assert_eq!(store.support_statistics(), before, "the view was made");
}

/// A seeded generator (splitmix64), for the property tests.
struct Seeded(u64);

impl Seeded {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

/// Where `fact` is asserted in `view` (a snapshot, or a transaction with its pending
/// changes), for a reader with `access`.
///
/// The test oracle reads one fact's assertions to completion. The store uses
/// [`asserted_counted`] to account for the work and stop when needed.
fn asserted(view: &impl ReadView, access: &GraphAccess, fact: Triple) -> Asserted {
    let mut found = Asserted::Nowhere;
    for quad in view.quads_for_pattern_in(ReadModel::Asserted, &pattern(fact, GraphSelector::Any)) {
        if access.patterns.allows_id(view, quad.graph) {
            return Asserted::InReach;
        }
        found = Asserted::OutOfReach;
    }
    found
}

/// The spec of a pending read (D5; what `Layer::pending` gathered before it was delta-sized):
/// the pending snapshot, its inferred statements those of the reader's view of the base the
/// changes leave: a base-inferred one while the transaction still holds it as inferred, one the
/// view adds while no change asserts it where the reader reads it. Every statement scanned.
fn gathered(
    reading: &crate::scopes::Layer,
    access: &GraphAccess,
    tx: &Transaction<'_>,
) -> Snapshot {
    if tx.pending() == (0, 0) && tx.inferred_pending() == (0, 0) {
        return reading.committed(tx.base()).unwrap();
    }
    if !reading.through_view(tx.base()) {
        return tx.pending_snapshot();
    }
    let view = reading.committed(tx.base()).unwrap();
    let mut kept: Vec<EncodedQuad> = view
        .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
        .filter(
            |quad| match tx.base().contains_in(ReadModel::Inferred, quad) {
                true => tx.contains_in(ReadModel::Inferred, quad),
                false => asserted(tx, access, triple(*quad)) != Asserted::InReach,
            },
        )
        .collect();
    kept.sort_unstable();
    tx.pending_snapshot()
        .with_inferred_only(&kept, true, &Arc::new(Budget::unlimited()))
        .unwrap()
}

/// A snapshot's asserted and inferred statements, sorted, each list checked against the count
/// the snapshot keeps of it.
fn statements(snapshot: &Snapshot) -> [Vec<EncodedQuad>; 2] {
    [ReadModel::Asserted, ReadModel::Inferred].map(|model| {
        let mut quads: Vec<EncodedQuad> = snapshot
            .quads_for_pattern_in(model, &QuadPattern::all())
            .collect();
        quads.sort_unstable();
        assert_eq!(
            snapshot.len_in(model),
            quads.len() as u64,
            "{model:?}: the count kept"
        );
        quads
    })
}

/// A snapshot's asserted and inferred statements ([`statements`]) by value.
fn by_value(snapshot: &Snapshot) -> [std::collections::BTreeSet<String>; 2] {
    statements(snapshot).map(|quads| {
        (quads.into_iter())
            .map(|quad| snapshot.decode_quad(quad).unwrap().to_string())
            .collect()
    })
}

/// Spec (PR #50): a pending read costs its delta, and reads exactly what the
/// gathering read (`gathered`), by support and seeing every inference. Seeded stores of 10 to 90
/// subjects typed in a class chain (`C0 ⊑ … ⊑ C4`, in the default graph) across five graphs,
/// some memberships also asserted in a graph the reader can't read (its own graphs derive them:
/// the view adds them). Each store gets three rounds of changes, checked after each (a request's
/// later operations): inserts and deletes of memberships in every graph and the default graph,
/// among them base-inferred statements asserted now, view-added ones asserted where the reader
/// reads, and deletions; each kind must occur. A second store, given a second order of the
/// fresh names, reads its own gathered one too, and both stores read the same.
#[test]
fn a_pending_read_is_the_gathered_one() {
    use nrese_rdf::{GraphName, NamedNode, Quad};
    let iri = |local: String| NamedNode::new_unchecked(format!("urn:t:{local}"));
    let graph = |g: u64| match g {
        0 => GraphName::DefaultGraph,
        g => GraphName::NamedNode(iri(format!("g{g}"))),
    };
    let member = |s: u64, c: u64, g: u64| {
        Quad::new(
            iri(format!("s{s}")),
            NamedNode::new_unchecked("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            iri(format!("C{c}")),
            graph(g),
        )
    };
    let [mut base_inferred, mut view_added, mut deleted] = [0_usize; 3];
    let [mut adding_views, mut restricting_views] = [0_usize; 2];
    for seed in 0..48_u64 {
        let mut rng = Seeded(seed);
        let subjects = 10 + 10 * (seed % 9);
        // Graphs 1 to 5; the reader reads 1, 2 and the default graph, and for two seeds in
        // eight every graph, so that nothing is out of its reach and its view only restricts.
        let reach = match seed % 8 >= 6 {
            true => 5,
            false => 2,
        };
        let mut data: Vec<Quad> = Vec::new();
        for s in 0..subjects {
            for _ in 0..1 + rng.below(3) {
                data.push(member(s, rng.below(3), 1 + rng.below(5)));
            }
            if rng.below(3) == 0 {
                // Asserted out of reach: the view adds it where the reader's graphs derive it.
                data.push(member(s, 3 + rng.below(2), 3 + rng.below(3)));
            }
        }
        let schema: Vec<Quad> = (0..4)
            .map(|c| {
                Quad::new(
                    iri(format!("C{c}")),
                    NamedNode::new_unchecked("http://www.w3.org/2000/01/rdf-schema#subClassOf"),
                    iri(format!("C{}", c + 1)),
                    GraphName::DefaultGraph,
                )
            })
            .collect();
        let quads: String = (schema.iter().chain(&data))
            .map(|q| {
                let triple = format!("{} {} {}", q.subject, q.predicate, q.object);
                match &q.graph_name {
                    GraphName::DefaultGraph => format!("{triple} . "),
                    named => format!("GRAPH {named} {{ {triple} }} "),
                }
            })
            .collect();
        let reversed = in_reverse(schema.iter().chain(&data));
        let [store, other] = [&[][..], &reversed].map(|first| {
            let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
            name(&store, first);
            let reasoner =
                nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::default());
            crate::MutationPipeline::new(Arc::new(store.clone()), Arc::new(reasoner))
                .execute_update(&crate::SparqlUpdateRequest::new(format!(
                    "INSERT DATA {{ {quads} }}"
                )))
                .unwrap();
            store
                .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)
                .unwrap();
            store.use_reasoning_rules(Some(nrese_reasoner::rulesets::Ruleset::Owl2Rl.into()));
            store
        });
        let access = Arc::new(GraphAccess {
            patterns: GraphPatterns {
                graphs: (1..=reach).map(|g| format!("urn:t:g{g}")).collect(),
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            inferred_by_support: seed % 2 == 0,
            ..GraphAccess::default()
        });
        let rights = crate::ReadScope::Graphs(Arc::clone(&access));
        let [reading, other_reading] = [&store, &other].map(|store| {
            let memory = store.envelope(None);
            let means = || crate::scopes::Means {
                supports: store.supports(),
                compilation: store.support_compilation(),
                memory: &memory,
                cancellation: None,
            };
            crate::scopes::resolve(means, &rights, None).layer.unwrap()
        });
        let mut tx = store.engine().transaction();
        let mut other_tx = other.engine().transaction();
        let view = reading.committed(tx.base()).unwrap();
        // Dictionary 3.0: a view showing facts its published base doesn't
        // infer (asserted out of the reader's reach) is an addition and unpublished; one
        // that only hides its base's inferences keeps the base's publication.
        let adds = view
            .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
            .any(|quad| !tx.base().contains_in(ReadModel::Inferred, &quad));
        assert_eq!(
            view.shared_state().is_some(),
            !adds,
            "seed {seed}: a view adding facts {adds} has a token"
        );
        adding_views += usize::from(adds);
        restricting_views += usize::from(!adds);
        for round in 0..3 {
            for _ in 0..1 + rng.below(2 + 4 * (seed % 5)) {
                if rng.below(4) == 0 && !data.is_empty() {
                    let gone = data.swap_remove(rng.below(data.len() as u64) as usize);
                    deleted += usize::from(tx.remove(gone.as_ref()));
                    other_tx.remove(gone.as_ref());
                    continue;
                }
                let quad = member(rng.below(subjects), rng.below(5), rng.below(6));
                if let Some(fact) = (|| {
                    let id = |term| tx.lookup(term);
                    Some(EncodedQuad::new(
                        id(quad.subject.as_ref().into())?,
                        id(quad.predicate.as_ref().into())?,
                        id(quad.object.as_ref())?,
                        TermId::DEFAULT_GRAPH,
                    ))
                })() {
                    let in_view = view.contains_in(ReadModel::Inferred, &fact);
                    let of_base = tx.base().contains_in(ReadModel::Inferred, &fact);
                    let readable = access.patterns.allows_graph(&quad.graph_name);
                    base_inferred +=
                        usize::from(in_view && of_base && quad.graph_name.is_default_graph());
                    view_added += usize::from(in_view && !of_base && readable);
                }
                tx.insert(quad.as_ref());
                other_tx.insert(quad.as_ref());
                data.push(quad);
            }
            let read = |reading: &crate::scopes::Layer, tx: &Transaction<'_>, order: &str| {
                let pending = reading.pending(tx, &Arc::new(Budget::unlimited())).unwrap();
                assert_eq!(
                    statements(&pending),
                    statements(&gathered(reading, &access, tx)),
                    "seed {seed}, round {round}, {order} order of names"
                );
                by_value(&pending)
            };
            assert_eq!(
                read(&reading, &tx, "first"),
                read(&other_reading, &other_tx, "second"),
                "seed {seed}, round {round}, across the orders of names"
            );
        }
    }
    assert!(
        base_inferred > 0 && view_added > 0 && deleted > 0,
        "the kinds of change covered: base-inferred asserted {base_inferred}, view-added \
         asserted in reach {view_added}, deletions {deleted}"
    );
    assert!(
        adding_views > 0 && restricting_views > 0,
        "both kinds of view covered: adding {adding_views}, restricting {restricting_views}"
    );
}

/// DC-07: an evaluation the process limit stopped because the process's memory couldn't be
/// read fails its read as "memory unreadable", not as the limit; one stopped past the
/// limit stays the limit's.
#[test]
fn a_view_stopped_unread_fails_as_memory_unreadable() {
    let following = Following::new(&Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: None,
    });
    let unread = following.failure(Stopped::MemoryUnreadable);
    assert_eq!(unread, Unavailable::MemoryUnreadable);
    assert!(matches!(
        crate::StoreError::from(unread),
        crate::StoreError::MemoryUnreadable { .. }
    ));
    assert!(matches!(
        crate::StoreError::from(following.failure(Stopped::ProcessMemory)),
        crate::StoreError::ProcessMemoryLimit { .. }
    ));
}

/// REAS-2 (a counted test per leaf that filters): the closure after a
/// change counts the removed facts its scan passes over (sweep M13), not only those it
/// delivers. Over three poll intervals of removed facts, none matching, a poller whose stop
/// has fired polls within the scan and is stopped by it; uncounted, it would never poll.
#[test]
fn the_closure_after_a_change_counts_the_removed_facts_it_passes_over() {
    let n = 3 * u64::from(nrese_exec::POLL_UNITS);
    let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    let snapshot = store.engine().snapshot();
    let removed: Vec<Triple> = (0..n).map(|i| [i, 5, i]).collect();
    let after = After {
        snapshot: snapshot.counted(),
        removed: &removed,
    };
    let fired = std::sync::atomic::AtomicBool::new(false);
    let stop = || fired.load(std::sync::atomic::Ordering::Relaxed);
    let poll = Poller::new(&stop).expect("not stopped yet");
    fired.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut delivered = 0;
    let scanned = nrese_reasoner::eval::Source::scan(
        &after,
        [None, Some(6), None],
        Seg::All,
        &poll,
        &mut |_| delivered += 1,
    );
    assert!(scanned.is_err(), "a scan its poller stopped says so");
    assert_eq!(delivered, 0, "no removed fact matches");
    assert!(
        poll.stopped(),
        "{n} removed facts passed over without the poller polling"
    );
}

/// The closure after a change estimates its matches (the update's job
/// planning) by reading the removed facts, each counted as it is read: 8 × `POLL_UNITS` of
/// them ask the stop at least once every `POLL_UNITS` plus one run (the longest run counted
/// at once, `POLL_UNITS`). Counted all at once, the whole list was one ask.
#[test]
fn the_closure_after_a_change_estimates_within_a_run_of_the_stop() {
    let interval = nrese_exec::POLL_UNITS as usize;
    let n = 8 * interval as u64;
    let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    let snapshot = store.engine().snapshot();
    let removed: Vec<Triple> = (0..n).map(|i| [i, 5, i]).collect();
    let after = After {
        snapshot: snapshot.counted(),
        removed: &removed,
    };
    let asks = std::sync::atomic::AtomicUsize::new(0);
    let stop = || {
        asks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        false
    };
    let poll = Poller::new(&stop).expect("never stopped");
    let estimate =
        nrese_reasoner::eval::Source::estimate(&after, [None, Some(6), None], Seg::All, &poll)
            .expect("never stopped");
    assert_eq!(
        estimate, 0,
        "no removed fact matches, the snapshot holds none"
    );
    let run = interval;
    let asks = asks.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        asks >= n as usize / (interval + run),
        "{asks} asks of the stop for {n} removed facts read: more than {interval} plus one run \
         of {run} read between two of them"
    );
}

/// A restricted reader's view is brought to a commit from the changed
/// facts (`SupportSets::changes_since`), each counted before it is decided, and its store
/// probes too. g16's reader, its sets computed, then a commit of 3,000 memberships of `C` in
/// a graph it can't read: with their `x a D`, 6,000 changed facts that both versions hide,
/// under the update's limit (a quarter of the earlier sets plus 10,000 touched facts), so
/// the sets are updated, not recomputed; each is decided, then probed four times in the
/// second pass. After the poller is made, the stop is asked at least once every
/// `POLL_UNITS` plus one run of those decisions and probes. Hidden by both, a fact was
/// decided with no count, and the second pass's probes had none.
#[test]
fn a_restricted_view_s_changes_are_counted_as_they_are_read() {
    let interval = nrese_exec::POLL_UNITS as usize;
    let n = 3_000;
    let store = past_the_cap();
    // The update's pipeline sets its rules on the store (a new epoch), so it is made first,
    // under the rules the sets are computed with.
    let reasoner = nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::for_mode(
        nrese_reasoner::ReasoningMode::for_ruleset(nrese_reasoner::rulesets::Ruleset::Owl2Rl),
    ));
    let pipeline = crate::MutationPipeline::new(Arc::new(store.clone()), Arc::new(reasoner));
    let supports = store.supports();
    let compilation = Compilation {
        hide_unnamed_classes: false,
        by_representatives: false,
        compact: false,
        cap: 16,
        replica: false,
    };
    let working = Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: None,
    };
    let before = store.read_snapshot(None).unwrap();
    let (_, generation) = supports.cell_for(&before).unwrap();
    let earlier = supports
        .compute(&before, &generation, compilation, &working)
        .unwrap()
        .unwrap();
    let members: String = (0..n).map(|i| format!("<{EX}x{i}> a <{EX}C> . ")).collect();
    pipeline
        .execute_update(&crate::SparqlUpdateRequest::new(format!(
            "INSERT DATA {{ GRAPH <{EX}hidden> {{ {members} }} }}"
        )))
        .unwrap();
    let after = store.read_snapshot(None).unwrap();
    let (_, generation) = supports.cell_for(&after).unwrap();
    let sets = supports
        .compute(&after, &generation, compilation, &working)
        .unwrap()
        .unwrap();
    let changed = sets.since.as_ref().map_or(0, |(_, changed)| changed.len());
    assert!(
        changed >= n,
        "{changed} facts changed: the sets weren't updated"
    );
    let access = GraphAccess {
        patterns: GraphPatterns {
            graphs: vec![format!("{EX}g16")],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    };
    let asks = std::sync::atomic::AtomicUsize::new(0);
    let stop = || {
        asks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        false
    };
    let changes = sets
        .changes_since(&after, &earlier, &before, &access, &working, &stop)
        .expect("never stopped");
    assert!(changes.is_some(), "the view is brought to the commit");
    // Its poller's creation asks once; then each fact's decision and its four probes.
    let asked = asks.load(std::sync::atomic::Ordering::Relaxed) - 1;
    let (work, run) = (5 * changed, interval);
    assert!(
        asked >= work / (interval + run),
        "{asked} asks of the stop for {changed} changed facts ({work} decisions and probes): more \
         than {interval} plus one run of {run} between two of them"
    );
}

/// REAS-2, SW109. Spec (a stop is an error the
/// consumer has to handle, never an answer): the re-derived facts of a snapshot, brought to it
/// from the earlier ones through the commit's touched facts (`compute_rederived`'s fallback),
/// end once the reading query is cancelled while their closure is asked about. The earlier
/// re-derived facts computed, then one commit of 4 × `POLL_UNITS` memberships of `C`, then the
/// next snapshot's, the query cancelled at the first touched fact asked about: no more than
/// `POLL_UNITS` touched facts asked about (the poller sees the cancellation at its next ask),
/// and the read fails as cancelled. A stopped ask read as "not in the closure", and every later
/// touched fact was asked about and kept as removed. A run without cancellation, after it,
/// asks about every touched fact: the fallback is the path taken.
#[test]
fn a_cached_rederived_fallback_ends_at_its_cancellation() {
    use crate::witness::{self, Site};
    let interval = nrese_exec::POLL_UNITS as usize;
    let n = 4 * interval;
    let store = past_the_cap();
    let reasoner = nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::for_mode(
        nrese_reasoner::ReasoningMode::for_ruleset(nrese_reasoner::rulesets::Ruleset::Owl2Rl),
    ));
    let pipeline = crate::MutationPipeline::new(Arc::new(store.clone()), Arc::new(reasoner));
    let supports = store.supports();
    let compilation = Compilation {
        hide_unnamed_classes: false,
        by_representatives: false,
        compact: false,
        cap: 16,
        replica: false,
    };
    let unlimited = || Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: None,
    };
    let before = store.read_snapshot(None).unwrap();
    let (_, generation) = supports.cell_for(&before).unwrap();
    supports
        .compute_rederived(&before, &generation, compilation, &unlimited())
        .unwrap();
    let members: String = (0..n).map(|i| format!("<{EX}x{i}> a <{EX}C> . ")).collect();
    pipeline
        .execute_update(&crate::SparqlUpdateRequest::new(format!(
            "INSERT DATA {{ {members} }}"
        )))
        .unwrap();
    let after = store.read_snapshot(None).unwrap();
    let (_, generation) = supports.cell_for(&after).unwrap();
    let token = nrese_sparql::CancellationToken::new();
    let cancelled = Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: Some(token.clone()),
    };
    let start = witness::get(Site::FallbackProbe);
    witness::on_first(Site::FallbackProbe, Box::new(move || token.cancel()));
    let stopped = supports.compute_rederived(&after, &generation, compilation, &cancelled);
    let asked = witness::get(Site::FallbackProbe) - start;
    let whole = {
        let start = witness::get(Site::FallbackProbe);
        supports
            .compute_rederived(&after, &generation, compilation, &unlimited())
            .unwrap();
        witness::get(Site::FallbackProbe) - start
    };
    assert!(
        whole >= n as u64,
        "{whole} touched facts asked about uncancelled: the fallback wasn't taken"
    );
    assert!(
        asked <= interval as u64 + 1,
        "{asked} touched facts asked about once cancelled at the first, of {whole}: more than \
         {interval} plus the one that saw it"
    );
    assert!(
        matches!(stopped, Err(Unavailable::Cancelled)),
        "a cancelled read fails as cancelled"
    );
}

const PATIENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// Holds the caller until `event`; past `PATIENCE` the test fails with `what`.
fn until(event: impl Fn() -> bool, what: &str) {
    let started = std::time::Instant::now();
    while !event() {
        assert!(started.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Holds the build that reaches `point` next, until the returned sender is dropped (at most
/// 20 s); the receiver hears once it is held.
fn hold(
    supports: &Supports,
    point: gate::Point,
) -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
    let (held, holding) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    supports.gate.set(point, move || {
        let _ = held.send(());
        let _ = released.recv_timeout(std::time::Duration::from_secs(20));
    });
    (release, holding)
}

/// A reader of `graph` who sees what its graphs support (`by_support`), or every inference.
fn reader_of(graph: &str, by_support: bool) -> Arc<GraphAccess> {
    Arc::new(GraphAccess {
        patterns: GraphPatterns {
            graphs: vec![format!("{EX}{graph}")],
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: by_support,
        ..GraphAccess::default()
    })
}

/// `access`'s read of `snapshot` through its view, on a thread of its own, under `token`:
/// what it answers, sent once it returns.
fn read(
    store: &crate::StoreService,
    snapshot: &Snapshot,
    access: &Arc<GraphAccess>,
    token: &CancellationToken,
) -> std::sync::mpsc::Receiver<Result<Snapshot, Unavailable>> {
    let supports = Arc::clone(store.supports());
    let (snapshot, access, token) = (snapshot.clone(), Arc::clone(access), token.clone());
    let (compilation, memory) = (store.support_compilation(), store.envelope(None));
    let (answer, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let made = supports.view(&snapshot, &access, compilation, &memory, Some(&token));
        let _ = answer.send(made.map(|(view, _)| view));
    });
    answered
}

/// Holds the caller until a reader waits on the latch at `point` (for a view, `access`'s):
/// polled, as a waiter's count dips between its sleeps.
fn until_joined(supports: &Supports, point: gate::Point, access: Option<&GraphAccess>) {
    until(
        || supports.waiting(point, access) >= 1,
        "no reader waited on the latch",
    );
}

/// Spec (`Supports::view`: `Err` when the reading query is cancelled): a reader waiting on a
/// build another started leaves at its own cancellation, `Cancelled`, while that build is
/// held; the build goes on, is kept, and answers the next read. Three latches, a case each:
/// the sets, built by the background thread (D16-1046, row 12); the re-derived facts, built
/// by reader A for a reader of other graphs B; a view, built by A for B of the same access.
/// Before, B waited in the latch's `get_or_init` until the build ended.
#[test]
fn a_reader_waiting_on_anothers_build_leaves_at_its_cancellation_and_the_build_goes_on() {
    // The latches whose cancelled reader stayed: every case runs, then the test answers.
    let mut stayed = Vec::new();
    // Case 1: the sets, held in the background build.
    {
        let store = past_the_cap();
        let supports = store.supports();
        let snapshot = store.read_snapshot(None).unwrap();
        let (release, holding) = hold(supports, gate::Point::Sets);
        supports.prepare(
            snapshot.clone(),
            store.support_compilation(),
            store.envelope(None),
        );
        holding
            .recv_timeout(PATIENCE)
            .expect("the background build is held");
        let g16 = reader_of("g16", true);
        let token = CancellationToken::new();
        let answered = read(&store, &snapshot, &g16, &token);
        until_joined(supports, gate::Point::Sets, None);
        token.cancel();
        let left = answered.recv_timeout(std::time::Duration::from_secs(10));
        drop(release);
        if !matches!(left, Ok(Err(Unavailable::Cancelled))) {
            stayed.push("the sets");
        }
        until(
            || store.support_statistics().computed == 1,
            "the background build never ended",
        );
        let (view, _) = supports
            .view(
                &snapshot,
                &g16,
                store.support_compilation(),
                &store.envelope(None),
                None,
            )
            .expect("g16's read after the build");
        assert!(view.contains_in(ReadModel::Inferred, &w_a_d(&snapshot)));
        assert_eq!(
            store.support_statistics().computed,
            1,
            "the sets computed again"
        );
    }
    // Case 2: the re-derived facts, held in A's build.
    {
        let store = past_the_cap();
        let supports = store.supports();
        let snapshot = store.read_snapshot(None).unwrap();
        let (release, holding) = hold(supports, gate::Point::Rederived);
        let a = read(
            &store,
            &snapshot,
            &reader_of("g16", false),
            &CancellationToken::new(),
        );
        holding
            .recv_timeout(PATIENCE)
            .expect("A's re-derived facts are held");
        let token = CancellationToken::new();
        let b = read(&store, &snapshot, &reader_of("g15", false), &token);
        until_joined(supports, gate::Point::Rederived, None);
        token.cancel();
        let left = b.recv_timeout(std::time::Duration::from_secs(10));
        drop(release);
        if !matches!(left, Ok(Err(Unavailable::Cancelled))) {
            stayed.push("the re-derived facts");
        }
        assert!(
            a.recv_timeout(PATIENCE).is_ok_and(|made| made.is_ok()),
            "A's read, its build let go"
        );
    }
    // Case 3: a view, held in A's build, B of the same access.
    {
        let store = past_the_cap();
        let supports = store.supports();
        let snapshot = store.read_snapshot(None).unwrap();
        let (release, holding) = hold(supports, gate::Point::View);
        let g16 = reader_of("g16", true);
        let a = read(&store, &snapshot, &g16, &CancellationToken::new());
        holding.recv_timeout(PATIENCE).expect("A's view is held");
        let token = CancellationToken::new();
        let b = read(&store, &snapshot, &g16, &token);
        until_joined(supports, gate::Point::View, Some(&g16));
        token.cancel();
        let left = b.recv_timeout(std::time::Duration::from_secs(10));
        drop(release);
        if !matches!(left, Ok(Err(Unavailable::Cancelled))) {
            stayed.push("a view");
        }
        assert!(
            a.recv_timeout(PATIENCE).is_ok_and(|made| made.is_ok()),
            "A's read, its build let go"
        );
    }
    assert!(
        stayed.is_empty(),
        "a cancelled reader stayed for another's build, at: {stayed:?}"
    );
}

/// Spec (`get_or_build`: a kept value is answered; `None` once `stop` has fired, the caller
/// then building nothing): with a slot's build held by the test, a reader whose stop has
/// fired builds nothing where that build is busy to its pool thread, or ends with no value
/// while it waits; and a kept value is answered without joining a build under way. On a
/// cold slot, a reader whose stop fired before its claim, or once it claimed, builds and
/// keeps nothing. Five cases, each run before the test answers.
#[test]
fn a_reader_whose_stop_fired_builds_nothing_and_a_kept_value_joins_no_build() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let mut wrong = Vec::new();
    // Case 1: on a pool thread, its stop fired: the build under way is busy to it.
    {
        let slot: Slot<u64> = Slot::default();
        let Claim::Build(_held) = slot.build.claim((), Kind::Opaque, || None) else {
            panic!("the first claim builds");
        };
        let built = AtomicUsize::new(0);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let got = pool.install(|| {
            get_or_build(&slot, &|| true, || {
                built.fetch_add(1, SeqCst);
                3
            })
        });
        if got.is_some() || built.load(SeqCst) > 0 {
            wrong.push("busy to a pool thread");
        }
    }
    // Case 2: off the pool, the build it waits for ends with no value (abandoned), and its
    // stop fires with it: the stop reads the cell, so no timing tells the two apart.
    {
        let slot: Arc<Slot<u64>> = Arc::default();
        let built = Arc::new(AtomicUsize::new(0));
        let Claim::Build(held) = slot.build.claim((), Kind::Opaque, || None) else {
            panic!("the first claim builds");
        };
        let (answer, answered) = std::sync::mpsc::channel();
        {
            let (slot, built) = (Arc::clone(&slot), Arc::clone(&built));
            std::thread::spawn(move || {
                let stop = || slot.build.is_idle();
                let got = get_or_build(&slot, &stop, || {
                    built.fetch_add(1, SeqCst);
                    3
                });
                let _ = answer.send(got);
            });
        }
        until(|| slot.build.waiting(&()) >= 1, "the reader never waited");
        drop(held);
        let got = answered.recv_timeout(PATIENCE);
        if !matches!(got, Ok(None)) || built.load(SeqCst) > 0 {
            wrong.push("abandoned while it waited");
        }
    }
    // Case 3: a value kept while its build is still under way (kept, not yet ended), off
    // the pool, its stop fired: the kept value.
    {
        let slot: Slot<u64> = Slot::default();
        let Claim::Build(_held) = slot.build.claim((), Kind::Opaque, || None) else {
            panic!("the first claim builds");
        };
        let _ = slot.kept.set(Arc::new(5));
        if get_or_build(&slot, &|| true, || 3) != Some(5) {
            wrong.push("kept, a build under way");
        }
    }
    // Case 4: a cold slot, its stop fired before the claim: nothing built, kept or claimed
    // (a claim let go at once would end abandoned).
    {
        let slot: Slot<u64> = Slot::default();
        let built = AtomicUsize::new(0);
        let got = get_or_build(&slot, &|| true, || {
            built.fetch_add(1, SeqCst);
            3
        });
        if got.is_some()
            || built.load(SeqCst) > 0
            || slot.get().is_some()
            || !slot.build.is_idle()
            || slot.build.ends().abandoned != 0
        {
            wrong.push("cold, stopped before the claim");
        }
    }
    // Case 5: a cold slot, its stop firing once the claim is made: the claimed build is let
    // go unrun, nothing kept, and it ends abandoned (its waiters claim again).
    {
        let slot: Slot<u64> = Slot::default();
        let (asked, built) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let stop = || asked.fetch_add(1, SeqCst) >= 1;
        let got = get_or_build(&slot, &stop, || {
            built.fetch_add(1, SeqCst);
            3
        });
        if got.is_some()
            || built.load(SeqCst) > 0
            || slot.get().is_some()
            || !slot.build.is_idle()
            || slot.build.ends().abandoned != 1
        {
            wrong.push("cold, stopped once claimed");
        }
    }
    assert!(wrong.is_empty(), "wrong at: {wrong:?}");
}

/// Spec (`Supports::view`: a computation it waited for that another reader's cancellation
/// stopped is made again, by this read): B, joined to A's build of the re-derived facts,
/// reads again once A's cancellation ends that build, and answers.
#[test]
fn a_reader_whose_builder_was_cancelled_builds_again_and_answers() {
    let store = past_the_cap();
    let supports = store.supports();
    let snapshot = store.read_snapshot(None).unwrap();
    let (release, holding) = hold(supports, gate::Point::Rederived);
    let token = CancellationToken::new();
    let a = read(&store, &snapshot, &reader_of("g16", false), &token);
    holding
        .recv_timeout(PATIENCE)
        .expect("A's re-derived facts are held");
    let b = read(
        &store,
        &snapshot,
        &reader_of("g15", false),
        &CancellationToken::new(),
    );
    until_joined(supports, gate::Point::Rederived, None);
    token.cancel();
    drop(release);
    assert!(
        matches!(a.recv_timeout(PATIENCE), Ok(Err(Unavailable::Cancelled))),
        "A, cancelled, fails as cancelled"
    );
    let view = b
        .recv_timeout(PATIENCE)
        .expect("B returned")
        .expect("B read again and answered");
    assert!(
        view.contains_in(ReadModel::Inferred, &w_a_d(&snapshot)),
        "g15's reader derives w a D"
    );
}

/// What a build answered under a reading query cancelled before it began, and the support
/// groundings it ran to their end on this thread, then those it ran under no cancellation.
type StoppedThenWhole = (Result<(), Unavailable>, u64, u64);

/// `build` run under a reading query cancelled before it began, then under none (which must
/// answer): [`StoppedThenWhole`].
fn stopped_then_whole<T>(build: impl Fn(&Work) -> Result<T, Unavailable>) -> StoppedThenWhole {
    use crate::witness::{self, Site};
    let token = CancellationToken::new();
    token.cancel();
    let cancelled = Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: Some(token),
    };
    let uncancelled = Work {
        budget: Arc::new(Budget::unlimited()),
        cancellation: None,
    };
    let start = witness::get(Site::SupportGrounding);
    let stopped = build(&cancelled).map(drop);
    let between = witness::get(Site::SupportGrounding);
    let whole = build(&uncancelled).map(drop);
    let end = witness::get(Site::SupportGrounding);
    assert!(whole.is_ok(), "an uncancelled build answers: {whole:?}");
    (stopped, between - start, end - between)
}

/// What is wrong with `case`'s [`StoppedThenWhole`]: the cancelled build answered other than
/// `Cancelled` or grounded, or the uncancelled one didn't ground exactly once.
fn judged(case: &str, (stopped, cancelled, whole): StoppedThenWhole) -> Vec<String> {
    let mut wrong = Vec::new();
    if !matches!(stopped, Err(Unavailable::Cancelled)) {
        wrong.push(format!("{case}: answered {stopped:?} once cancelled"));
    }
    if cancelled > 0 {
        wrong.push(format!("{case}: grounded {cancelled} times once cancelled"));
    }
    if whole != 1 {
        wrong.push(format!(
            "{case}: grounded {whole} times uncancelled, not once"
        ));
    }
    wrong
}

/// Spec (`Supports::view`: `Err` when the reading query is cancelled; `Work`: what polls it
/// stops there, before it charges or keeps more): a support build whose reading query was
/// cancelled before it grounds the rule program answers `Cancelled` and grounds nothing.
/// Four builds, each with a grounding of its own: the sets computed afresh, the sets updated
/// from the revision before's, the re-derived facts, and a reader's closure. Each runs again
/// uncancelled, which grounds once (the count is on its path); the sets' second runs are
/// counted as computed, then as updated (the path taken). Every case runs, then the test
/// answers.
#[test]
fn a_support_build_whose_stop_fired_grounds_nothing() {
    let store = past_the_cap();
    let reasoner = nrese_reasoner::ReasonerService::new(nrese_reasoner::ReasonerConfig::for_mode(
        nrese_reasoner::ReasoningMode::for_ruleset(nrese_reasoner::rulesets::Ruleset::Owl2Rl),
    ));
    let pipeline = crate::MutationPipeline::new(Arc::new(store.clone()), Arc::new(reasoner));
    let supports = store.supports();
    let compilation = Compilation {
        hide_unnamed_classes: false,
        by_representatives: false,
        compact: false,
        cap: 16,
        replica: false,
    };
    let mut wrong = Vec::new();
    // The sets computed afresh: none computed before.
    let before = store.read_snapshot(None).unwrap();
    let (_, generation) = supports.cell_for(&before).unwrap();
    let computed = supports.statistics().computed;
    wrong.extend(judged(
        "the sets computed",
        stopped_then_whole(|work| supports.compute(&before, &generation, compilation, work)),
    ));
    if supports.statistics().computed != computed + 1 {
        wrong.push("the sets computed: not counted as computed".to_owned());
    }
    // The sets updated: those of the revision before, a commit since.
    pipeline
        .execute_update(&crate::SparqlUpdateRequest::new(format!(
            "INSERT DATA {{ <{EX}x> a <{EX}C> }}"
        )))
        .unwrap();
    let after = store.read_snapshot(None).unwrap();
    let (_, generation) = supports.cell_for(&after).unwrap();
    let updated = supports.statistics().updated;
    wrong.extend(judged(
        "the sets updated",
        stopped_then_whole(|work| supports.compute(&after, &generation, compilation, work)),
    ));
    if supports.statistics().updated != updated + 1 {
        wrong.push("the sets updated: not counted as updated".to_owned());
    }
    // The re-derived facts.
    wrong.extend(judged(
        "the re-derived facts",
        stopped_then_whole(|work| {
            supports.compute_rederived(&after, &generation, compilation, work)
        }),
    ));
    // A reader's closure.
    let rules = generation.rules.as_ref().expect("the rules in place");
    let access = reader_of("g00", true);
    wrong.extend(judged(
        "a reader's closure",
        stopped_then_whole(|work| supports.within(&after, &access, rules, compilation, work)),
    ));
    assert!(wrong.is_empty(), "{wrong:#?}");
}
