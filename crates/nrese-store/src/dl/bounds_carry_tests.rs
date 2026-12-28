//! Spec: after each commit, the retained rules decision and kinds equal
//! a fresh map of the same asserted revision, and a commit that changes neither keeps them
//! without reading the store; a view's gap read from U1's carried summary equals its scan.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_rdf::NamedNodeRef;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use super::seam::{self, Point};
use super::{Kinds, keeps_record, lock, route_kept, routed_to_rules_within};
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig,
    StoreService,
};

const PREFIXES: &str = "PREFIX : <urn:case:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX sh: <http://www.w3.org/ns/shacl#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";
const SENTINEL: &str = ":Sentinel a owl:Class . :marker a :Sentinel .";

fn open() -> (Arc<StoreService>, MutationPipeline) {
    open_with(StoreConfig::in_memory())
}

fn open_with(config: StoreConfig) -> (Arc<StoreService>, MutationPipeline) {
    let store = Arc::new(StoreService::new(config).unwrap());
    let reasoner = Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
        ReasoningMode::Owl2Dl,
    )));
    let pipeline = MutationPipeline::new(Arc::clone(&store), reasoner);
    (store, pipeline)
}

fn update(pipeline: &MutationPipeline, text: &str) {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{text}"))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .unwrap_or_else(|error| panic!("{text}: {error}"));
}

/// Commits the update `text`: whether its commit read the ontology again.
fn reads(store: &StoreService, pipeline: &MutationPipeline, text: &str) -> bool {
    let read = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&read);
    seam::set(&store.dl().bounds, Point::Read, move || {
        seen.store(true, Ordering::SeqCst)
    });
    update(pipeline, text);
    let read = read.load(Ordering::SeqCst);
    // An unfired hook would fire at a later commit's read.
    seam::set(&store.dl().bounds, Point::Read, || {});
    read
}

/// A store whose commits aren't checked for DL consistency (`dl.consistency = off`), so a
/// commit's only DL work is the bounds' own.
fn unchecked() -> (Arc<StoreService>, MutationPipeline) {
    let mut config = StoreConfig::in_memory();
    config.dl.consistency = super::super::config::DlConsistency::Off;
    open_with(config)
}

/// Leaves the current revision's U1, off the RL route, as a build stopped at its deadline
/// leaves it: given up, so the next commit carries it as unavailable.
fn give_up(store: &StoreService) {
    let mut state = lock(&store.dl().bounds.state);
    if let Some(off_route) = state.get_mut().filter(|s| s.kinds.is_none()) {
        off_route.upper = Err(super::GaveUp::new(
            "the upper bound's preparation was stopped",
        ));
    }
}

fn record_difference(store: &StoreService) -> Option<String> {
    let snapshot = store.engine().snapshot();
    let retained = {
        let state = lock(&store.dl().bounds.state);
        state
            .as_ref()
            .filter(|state| state.revision == snapshot.revision())
            .expect("the commit installed a record at its own revision")
            .kinds
            .clone()
    };
    // As the bounds read it.
    let ontology =
        super::super::source::fold_snapshot(&snapshot, &Default::default(), None, &|| false)
            .unwrap()
            .ontology;
    let mut poll = nrese_owl::Poll::unstopped();
    let rules =
        routed_to_rules_within(&ontology, &mut poll).unwrap() && !store.lists_left_out(&snapshot);
    if retained.is_some() != rules {
        return Some(format!(
            "rules: carried {}, fresh {rules}",
            retained.is_some()
        ));
    }
    let carried = retained?;
    let lookup = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    let fresh = Kinds::of(&ontology, &lookup, &mut poll).unwrap();
    let a = &carried.signature;
    let b = &fresh.signature;
    if a.classes != b.classes
        || a.objects != b.objects
        || a.data != b.data
        || a.annotations != b.annotations
        || a.names != b.names
        || a.declared_data != b.declared_data
        || carried.shacl != fresh.shacl
        || carried.rdf_type != fresh.rdf_type
        || carried.same_as != fresh.same_as
        || carried.first != fresh.first
    {
        return Some(format!(
            "signature: carried {a:?}, fresh {b:?}; SHACL: carried {:?}, fresh {:?}",
            carried.shacl, fresh.shacl
        ));
    }
    None
}

#[test]
fn the_carry_traces_match_a_fresh_read() {
    let cases = [
        (
            "directional",
            r#":d a owl:DatatypeProperty . :a :d "ok"@en ."#,
            r#"INSERT DATA { :b :d "x"@ar--rtl . }"#,
        ),
        (
            "triple-term",
            ":d a owl:DatatypeProperty . :a a :C .",
            "INSERT DATA { :a :d <<( :s :p :o )>> . }",
        ),
        (
            "last SHACL",
            ":a sh:path :b .",
            "DELETE DATA { :a sh:path :b . }",
        ),
        ("last class", ":a a :C .", "DELETE DATA { :a a :C . }"),
        (
            "first label",
            ":a a :C .",
            "INSERT DATA { :a <http://www.w3.org/2000/01/rdf-schema#label> \"a\" . }",
        ),
        (
            "last object property",
            ":a :p :b .",
            "DELETE DATA { :a :p :b . }",
        ),
    ];
    let mut wrong = Vec::new();
    for (name, base, change) in cases {
        let (store, pipeline) = open();
        update(&pipeline, &format!("INSERT DATA {{ {SENTINEL} {base} }}"));
        assert_eq!(record_difference(&store), None, "{name}, seed");
        update(&pipeline, change);
        if let Some(difference) = record_difference(&store) {
            wrong.push(format!("{name}: {difference}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn generated_commits_match_a_fresh_read() {
    let values = [
        ":o",
        "\"plain\"",
        "\"tagged\"@en",
        "\"directed\"@ar--rtl",
        "\"42\"^^xsd:int",
        "\"2020-01-01\"^^xsd:date",
        "<<( :t :q :u )>>",
    ];
    // Each of the profile's kinds of reason to be off the RL route comes and goes: a date
    // (above), a class assertion of `owl:Thing`, a pun (`:C` a class and an individual), and,
    // on the odd sequences, a reifier's main triple (`:a :k :b`).
    let prefix = [
        ":a a :C .",
        ":a sh:path :b .",
        ":a sh:targetClass :C .",
        ":a :q sh:path .",
        ":q a owl:AnnotationProperty .",
        ":p a owl:DatatypeProperty .",
        ":a a owl:Thing .",
        "owl:Thing a owl:Class .",
        ":C a :D .",
        ":D a owl:Class .",
    ];
    let mut random: u64 = 1327;
    for sequence in 0..8 {
        // Odd sequences: off the route, every base's U1 has given up, and a blank reifier
        // (seeded once: `DELETE DATA` takes no blank node) whose main triple comes and goes.
        let unavailable = sequence % 2 == 1;
        let (store, pipeline) = if unavailable { unchecked() } else { open() };
        let mut feed = prefix.map(str::to_owned).to_vec();
        let graph = [":g0", ":g1"];
        for g in graph {
            feed.extend(values.map(|v| format!("GRAPH {g} {{ :a :p {v} . }}")));
        }
        let mut present = vec![false; feed.len()];
        let reifier = ":k a owl:ObjectProperty . _:r a owl:Axiom ; owl:annotatedSource :a ; \
                       owl:annotatedProperty :k ; owl:annotatedTarget :b .";
        let mut change = format!(
            "INSERT DATA {{ {SENTINEL} {} }}",
            if unavailable { reifier } else { "" }
        );
        let mut main = false;
        for step in 0..=48 {
            update(&pipeline, &change);
            assert_eq!(
                record_difference(&store),
                None,
                "sequence {sequence}, step {step}: {change}"
            );
            if unavailable {
                give_up(&store);
            }
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let slot = ((random >> 32) as usize) % feed.len();
            change = match (step % 12, present[slot]) {
                (0, _) => "INSERT DATA { GRAPH :g0 { :blank :p [] . } }".into(),
                (1, _) => "DELETE WHERE { GRAPH :g0 { :blank :p ?value } }".into(),
                (2, _) => {
                    "INSERT DATA { :cancelled :p \"cancelled\" }; DELETE DATA { :cancelled :p \"cancelled\" }".into()
                }
                (3, _) if unavailable => {
                    main = !main;
                    let verb = if main { "INSERT" } else { "DELETE" };
                    format!("{verb} DATA {{ :a :k :b . }}")
                }
                (_, before) => {
                    present[slot] = !before;
                    let verb = if before { "DELETE" } else { "INSERT" };
                    format!("{verb} DATA {{ {} }}", feed[slot])
                }
            };
        }
    }
}

/// An undeclared property known by its IRI values alone, more of them than any sample of
/// values would look through: a commit inserting another IRI value, or deleting one that
/// isn't the last, leaves its kind as it was, so it keeps the route without a read, and the
/// carried record is still a fresh read's.
#[test]
fn a_property_with_many_node_values_keeps_the_route_without_a_read() {
    let (store, pipeline) = open();
    let values: String = (0..40).map(|i| format!(":a :p :o{i} . ")).collect();
    update(&pipeline, &format!("INSERT DATA {{ {SENTINEL} {values} }}"));
    assert_eq!(record_difference(&store), None, "seed");
    for change in [
        "INSERT DATA { :b :p :o40 . }",
        "DELETE DATA { :a :p :o0 . }",
    ] {
        assert!(!reads(&store, &pipeline, change), "{change} read the store");
        assert_eq!(record_difference(&store), None, "{change}");
    }
}

/// Spec: the carry-over's kind of a property, by index seeks, is the whole
/// reader's on the same pending state, across graphs, past any sample's count, and back.
#[test]
fn indexed_property_kind_matches_the_pending_mapper() {
    use nrese_owl::Axiom;
    use nrese_rdf::{Literal, NamedNode, Quad};

    let iri = |local: &str| NamedNode::new_unchecked(format!("urn:case:{local}"));
    let (store, pipeline) = open();
    update(
        &pipeline,
        &format!(
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
             INSERT DATA {{ {SENTINEL} :p rdfs:domain :C . }}"
        ),
    );
    let mut tx = store.engine().transaction();
    let property = tx.lookup(iri("p").as_ref().into()).unwrap();
    let check = |tx: &nrese_engine::Transaction<'_>, expected| {
        let pending = tx.pending_snapshot();
        let ontology =
            super::super::source::read_snapshot(&pending, &Default::default(), &|| false).unwrap();
        assert!(ontology.axioms.iter().any(|axiom| match axiom {
            Axiom::DataPropertyDomain(p, _) => expected && *p == property.raw(),
            Axiom::ObjectPropertyDomain(p, _) => !expected && p.named() == property.raw(),
            _ => false,
        }));
        assert_eq!(
            super::carry::Probe::of(&pending, &|| false).property_kind(&pending, property),
            Some(expected)
        );
    };
    let literal = Quad::new(
        iri("a"),
        iri("p"),
        Literal::new_simple_literal("value"),
        iri("g1"),
    );
    let ordinary = |i| Quad::new(iri("a"), iri("p"), iri(&format!("object{i}")), iri("g2"));
    check(&tx, false);
    assert!(tx.insert(literal.as_ref()));
    check(&tx, true);
    for i in 0..40 {
        assert!(tx.insert(ordinary(i).as_ref()));
    }
    check(&tx, false);
    for i in 0..39 {
        assert!(tx.remove(ordinary(i).as_ref()));
    }
    check(&tx, false);
    assert!(tx.remove(ordinary(39).as_ref()));
    check(&tx, true);
    assert!(tx.remove(literal.as_ref()));
    check(&tx, false);
}

/// The route follows the profile both ways, for each kind of reason it gives to be off the
/// RL route: an undeclared property's date value, a class assertion of `owl:Thing`
/// (`RlSuper` excludes it), and a pun, `:C` a class and an individual. Deleting the last
/// such statement brings the store back to the route; inserting one on the route takes it
/// off. Each record equals a fresh read's.
#[test]
fn the_route_follows_the_profile_when_an_excluded_value_comes_or_goes() {
    let date = r#""2020-01-01"^^xsd:date"#;
    let thing = "owl:Thing a owl:Class . :C a owl:Class . :a a :C .";
    let pun = ":C a owl:Class . :D a owl:Class . :b a :D .";
    let mut wrong = Vec::new();
    for (name, base, change) in [
        (
            "date deleted",
            format!(r#":a :p "kept" , {date} ."#),
            format!("DELETE DATA {{ :a :p {date} . }}"),
        ),
        (
            "date inserted",
            r#":a :p "kept" ."#.to_owned(),
            format!("INSERT DATA {{ :a :p {date} . }}"),
        ),
        (
            "owl:Thing assertion deleted",
            format!("{thing} :a a owl:Thing ."),
            "DELETE DATA { :a a owl:Thing . }".to_owned(),
        ),
        (
            "owl:Thing assertion inserted",
            thing.to_owned(),
            "INSERT DATA { :a a owl:Thing . }".to_owned(),
        ),
        (
            "pun's individual deleted",
            format!("{pun} :C a :D ."),
            "DELETE DATA { :C a :D . }".to_owned(),
        ),
        (
            "pun's individual inserted",
            pun.to_owned(),
            "INSERT DATA { :C a :D . }".to_owned(),
        ),
    ] {
        let (store, pipeline) = open();
        update(&pipeline, &format!("INSERT DATA {{ {SENTINEL} {base} }}"));
        assert_eq!(record_difference(&store), None, "{name}, seed");
        update(&pipeline, &change);
        if let Some(difference) = record_difference(&store) {
            wrong.push(format!("{name}: {difference}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: a cached upper bound that gave up carries the route by the same
/// reason as any other. With DL consistency checking off and the seed's U1 given up, a commit
/// deleting the date, the store's one reason to be off the RL route, takes the route a fresh
/// read takes.
#[test]
fn an_unavailable_upper_bound_keeps_the_route_only_by_its_reason() {
    let date = r#""2020-01-01"^^xsd:date"#;
    let (store, pipeline) = unchecked();
    update(
        &pipeline,
        &format!(r#"INSERT DATA {{ {SENTINEL} :a :p "kept" , {date} . }}"#),
    );
    assert_eq!(record_difference(&store), None, "seed");
    give_up(&store);
    update(&pipeline, &format!("DELETE DATA {{ :a :p {date} . }}"));
    assert_eq!(record_difference(&store), None, "date deleted");
}

/// Spec: an unavailable upper bound carries the route only through the
/// guards every carry-over takes. The seed's one reason to be off the RL route is a reifier
/// whose main triple is missing, which the reader reports; with DL consistency checking off
/// and the seed's U1 given up, a commit inserting only that main triple, a plain assertion,
/// takes the route a fresh read takes.
#[test]
fn an_unavailable_upper_bound_reads_for_a_reified_triple_inserted() {
    let (store, pipeline) = unchecked();
    update(
        &pipeline,
        &format!(
            "INSERT DATA {{ {SENTINEL} :p a owl:ObjectProperty . \
             _:r a owl:Axiom ; owl:annotatedSource :a ; owl:annotatedProperty :p ; \
             owl:annotatedTarget :b . }}"
        ),
    );
    assert_eq!(record_difference(&store), None, "seed");
    let off_route = lock(&store.dl().bounds.state)
        .as_ref()
        .is_some_and(|s| s.kinds.is_none());
    assert!(
        off_route,
        "setup: the dangling reifier keeps the seed off the RL route"
    );
    give_up(&store);
    update(&pipeline, "INSERT DATA { :a :p :b . }");
    assert_eq!(record_difference(&store), None, "main triple inserted");
}

/// The carry-over's work on one commit is bounded by the commit's size, not by its square:
/// deleting all but the last of an undeclared property's many IRI values in one commit
/// passes each deleted key a bounded number of times (the engine's scan steps, counted on
/// this thread), whatever the carry-over then decides.
#[cfg(debug_assertions)]
#[test]
fn deleting_many_values_in_one_commit_does_bounded_carry_over_work() {
    use nrese_engine::witness::{Site, get};
    use nrese_rdf::{NamedNode, Quad};

    const VALUES: usize = 2000;
    let iri = |local: &str| NamedNode::new_unchecked(format!("urn:case:{local}"));
    let value = |i: usize| Quad::new(iri("a"), iri("p"), iri(&format!("o{i:05}")), iri("g"));
    let (store, pipeline) = open();
    let values: String = (0..=VALUES)
        .map(|i| format!("GRAPH :g {{ :a :p :o{i:05} . }} "))
        .collect();
    update(&pipeline, &format!("INSERT DATA {{ {SENTINEL} {values} }}"));
    assert_eq!(record_difference(&store), None, "seed");
    let mut tx = store.engine().transaction();
    for i in 0..VALUES {
        assert!(tx.remove(value(i).as_ref()));
    }
    let before = get(Site::ScanSteps);
    let _ = store.dl().bounds.keeps_route(&tx, false, &|| false);
    let steps = get(Site::ScanSteps) - before;
    assert!(
        steps <= 20 * VALUES as u64,
        "{steps} scan steps for {VALUES} deleted values"
    );
}

/// An engine that merges no runs: what a commit cancels stays in its base as tombstones, as
/// it does until a compaction reaches it.
fn uncompacted() -> nrese_engine::Engine {
    nrese_engine::Engine::new(nrese_engine::EngineConfig {
        background_maintenance: false,
        compaction: nrese_engine::CompactionPolicy {
            fanout: 0,
            inline_entry_limit: 0,
        },
        ..nrese_engine::EngineConfig::default()
    })
    .unwrap()
}

fn commit(engine: &nrese_engine::Engine, change: impl FnOnce(&mut nrese_engine::Transaction<'_>)) {
    let mut tx = engine.transaction();
    change(&mut tx);
    tx.commit().unwrap();
}

/// `owl:` and `rdf:` names, any other under `urn:case:`.
fn node(name: &str) -> nrese_rdf::NamedNode {
    let iri = match name.split_once(':') {
        Some(("owl", local)) => format!("http://www.w3.org/2002/07/owl#{local}"),
        Some(("rdf", local)) => format!("http://www.w3.org/1999/02/22-rdf-syntax-ns#{local}"),
        _ => format!("urn:case:{name}"),
    };
    nrese_rdf::NamedNode::new_unchecked(iri)
}

fn quad(s: &str, p: &str, o: &str, graph: &str) -> nrese_rdf::Quad {
    nrese_rdf::Quad::new(node(s), node(p), node(o), node(graph))
}

/// The kinds a fresh read of `snapshot` gives the RL route.
fn kinds_at(snapshot: &nrese_engine::Snapshot) -> Arc<Kinds> {
    // As the bounds read it.
    let ontology =
        super::super::source::fold_snapshot(snapshot, &Default::default(), None, &|| false)
            .unwrap()
            .ontology;
    let lookup = |iri: &str| snapshot.lookup(NamedNodeRef::new_unchecked(iri).into());
    Kinds::of(&ontology, &lookup, &mut nrese_owl::Poll::unstopped()).unwrap()
}

/// Spec: the carry-over's search for a reified triple is a bounded probe. A
/// subject whose `owl:annotatedSource` row at the base holds many statements inserted and
/// deleted again, not yet compacted away, costs a commit about it a bounded number of scan
/// steps (counted on this thread), not one per cancelled statement, and the search stopped
/// there declines the route.
#[cfg(debug_assertions)]
#[test]
fn a_cancelled_annotation_row_is_searched_in_bounded_work() {
    use nrese_engine::witness::{Site, get};

    const SOURCES: usize = 20_000;
    let engine = uncompacted();
    let source = |i: usize| quad(&format!("r{i:05}"), "owl:annotatedSource", "a", "g");
    commit(&engine, |tx| {
        for q in [
            quad("p", "rdf:type", "owl:ObjectProperty", "g"),
            quad("x", "owl:annotatedProperty", "p", "g"),
            quad("x", "owl:annotatedTarget", "b", "g"),
        ] {
            assert!(tx.insert(q.as_ref()));
        }
        for i in 0..SOURCES {
            assert!(tx.insert(source(i).as_ref()));
        }
    });
    commit(&engine, |tx| {
        for i in 0..SOURCES {
            assert!(tx.remove(source(i).as_ref()));
        }
    });
    let kinds = kinds_at(&engine.snapshot());
    let mut tx = engine.transaction();
    assert!(tx.insert(quad("a", "p", "b", "g").as_ref()));
    let pending = tx.pending_snapshot();
    let before = get(Site::ScanSteps);
    let kept = route_kept(&kinds, &tx, &pending, &|| false);
    let steps = get(Site::ScanSteps) - before;
    assert!(
        steps <= (SOURCES / 4) as u64,
        "{steps} scan steps past {SOURCES} cancelled sources"
    );
    assert!(!kept, "a reification search that stopped kept the route");
}

/// Spec: whether a read keeps its base's record is asked in bounded work. A subject whose row
/// of reifiers at the base (`owl:annotatedSource`) holds many statements inserted and deleted
/// again, not yet compacted away, costs a pending insert about it a bounded number of scan steps
/// (counted on this thread), not one per cancelled statement.
#[cfg(debug_assertions)]
#[test]
fn a_cancelled_row_of_reifiers_is_asked_for_a_plain_change_in_bounded_work() {
    use nrese_engine::witness::{Site, get};

    const SOURCES: usize = 20_000;
    let engine = cancelled_reifiers(SOURCES);
    let mut tx = engine.transaction();
    assert!(tx.insert(quad("a", "p", "b", "g").as_ref()));
    let before = get(Site::ScanSteps);
    let _ = transaction_keeps_record(&tx);
    let steps = get(Site::ScanSteps) - before;
    assert!(
        steps <= (SOURCES / 4) as u64,
        "{steps} scan steps past {SOURCES} cancelled reifiers"
    );
}

/// Spec: a lookup for a plain change that can't tell declines. Past more cancelled statements in
/// a subject's row of reifiers than the probe's allowance reads (a unit for each word of 64
/// tombstones), the search for a reifier can't tell, and the change isn't taken for plain; the
/// same change about a subject without such a row is.
#[test]
fn an_undecided_row_of_reifiers_declines_a_plain_change() {
    let engine = cancelled_reifiers(131_072);
    let base = engine.snapshot();
    let id = |name: &str| base.lookup(node(name).as_ref().into()).unwrap();
    let probe = super::carry::Probe::of(&base, &|| false);
    assert_eq!(
        probe.subjects(&base, id("owl:annotatedSource"), id("a"), 1),
        None,
        "setup: the probe can't tell"
    );
    let keeps = ["a", "c"].map(|subject| {
        let mut tx = engine.transaction();
        assert!(tx.insert(quad(subject, "p", "b", "g").as_ref()));
        transaction_keeps_record(&tx)
    });
    assert_eq!(
        keeps,
        [false, true],
        "about the row's subject, about another"
    );
}

/// [`keeps_record`] of what `tx` has changed so far, never stopped.
pub(crate) fn transaction_keeps_record(tx: &impl nrese_engine::PendingView) -> bool {
    let unlimited = std::sync::Arc::new(nrese_exec::Budget::unlimited());
    let after = tx.pending_snapshot_within(&unlimited).unwrap();
    let changed: Vec<_> = tx.inserted().chain(tx.deleted()).collect();
    keeps_record(tx.base(), &after, &changed, &|| false)
}

/// An engine that merges no runs, `:p` declared an object property, the roles of a reifier
/// known, and `sources` statements `:r… owl:annotatedSource :a` inserted and deleted again.
fn cancelled_reifiers(sources: usize) -> nrese_engine::Engine {
    let engine = uncompacted();
    let source = |i: usize| quad(&format!("r{i:06}"), "owl:annotatedSource", "a", "g");
    commit(&engine, |tx| {
        for q in [
            quad("p", "rdf:type", "owl:ObjectProperty", "g"),
            quad("x", "owl:annotatedProperty", "p", "g"),
            quad("x", "owl:annotatedTarget", "b", "g"),
        ] {
            assert!(tx.insert(q.as_ref()));
        }
        for i in 0..sources {
            assert!(tx.insert(source(i).as_ref()));
        }
    });
    commit(&engine, |tx| {
        for i in 0..sources {
            assert!(tx.remove(source(i).as_ref()));
        }
    });
    engine
}

/// Spec: a deleted assertion keeps its class's or property's kind only by what
/// the carry-over proves. Where the declaration probe can't tell, past a declaration inserted
/// and deleted again in more graphs than its allowance passes, the commit reads, whatever
/// other assertion of that kind is left.
#[test]
fn an_unknown_declaration_probe_declines_whatever_assertion_is_left() {
    use nrese_owl::EntityKind;

    // A declaration probe counts a word of 64 tombstones a unit (`nrese_engine::visit`).
    const GRAPHS: usize = 131_072;
    let mut wrong = Vec::new();
    for (name, term, kind, declaring, deleted, left) in [
        (
            "class",
            "C",
            EntityKind::Class,
            "owl:Class",
            quad("a", "rdf:type", "C", "g"),
            quad("b", "rdf:type", "C", "g"),
        ),
        (
            "object property",
            "p",
            EntityKind::ObjectProperty,
            "owl:ObjectProperty",
            quad("a", "p", "o", "g"),
            quad("b", "p", "o", "g"),
        ),
    ] {
        let engine = uncompacted();
        let declaration = |i: usize| quad(term, "rdf:type", declaring, &format!("g{i:06}"));
        commit(&engine, |tx| {
            assert!(tx.insert(deleted.as_ref()) && tx.insert(left.as_ref()));
            for i in 0..GRAPHS {
                assert!(tx.insert(declaration(i).as_ref()));
            }
        });
        commit(&engine, |tx| {
            for i in 0..GRAPHS {
                assert!(tx.remove(declaration(i).as_ref()));
            }
        });
        let kinds = kinds_at(&engine.snapshot());
        let mut tx = engine.transaction();
        assert!(tx.remove(deleted.as_ref()));
        let pending = tx.pending_snapshot();
        let id = pending.lookup(node(term).as_ref().into()).unwrap();
        let probe = super::carry::Probe::of(&pending, &|| false);
        assert_eq!(
            probe.is_declared(&pending, id, kind),
            None,
            "{name}: the declaration probe can tell"
        );
        if route_kept(&kinds, &tx, &pending, &|| false) {
            wrong.push(format!("{name}: kept after an unknown declaration probe"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The arms of [`super::parts`] `read` took: `summary` ([`Point::GapSummary`]), `scan`
/// ([`Point::GapScan`]); none where it built no view (one built already was read).
fn gap_arms<T>(store: &StoreService, read: impl FnOnce() -> T) -> (T, Vec<&'static str>) {
    let taken = Arc::new(std::sync::Mutex::new(Vec::new()));
    for (point, arm) in [(Point::GapSummary, "summary"), (Point::GapScan, "scan")] {
        let taken = Arc::clone(&taken);
        seam::set(&store.dl().bounds, point, move || {
            taken.lock().unwrap().push(arm)
        });
    }
    let read = read();
    // An unfired hook would fire at a later view.
    for point in [Point::GapSummary, Point::GapScan] {
        seam::set(&store.dl().bounds, point, || {});
    }
    let arms = taken.lock().unwrap().clone();
    (read, arms)
}

const RDFS: &str = "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";

/// Spec (`parts`: a view reads its gap from U1's summary where L adds no memberships beyond the
/// RL closure and U1 has no equality classes, and scans U1's facts otherwise), on the stores of
/// `dl::query`'s delete and insert shapes, at both revisions: shape 1 scans while L's taxonomy
/// puts `a` in D (A ⊑ D, A(a)) and reads the summary once A(a) is deleted and L adds nothing;
/// shape 2 and the reverse store, where no named subsumption gives L a membership, read the
/// summary at both, the reverse store's U1 changed by its delta.
#[test]
fn the_shapes_views_read_their_gap_by_the_arm_their_lower_bound_allows() {
    let shapes = [
        (
            ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . :B rdfs:subClassOf :D . \
             :C rdfs:subClassOf :D . :E rdfs:subClassOf [ owl:unionOf ( :B :F ) ] . :a a :A, :E .",
            "DELETE DATA { :a a :A . }",
            ["scan", "summary"],
        ),
        (
            ":A rdfs:subClassOf [ owl:unionOf ( :B :C ) ] . \
             [ owl:intersectionOf ( :C :D ) ] rdfs:subClassOf :B . :a a :A, :D . \
             :G a owl:Class . :b a :G .",
            "DELETE DATA { :a a :D . }",
            ["summary", "summary"],
        ),
        (
            ":H rdfs:subClassOf [ owl:unionOf ( :G :K ) ] . \
             [ owl:intersectionOf ( :K :M ) ] rdfs:subClassOf :G . :c a :N .",
            "INSERT DATA { :c a :H, :M . }",
            ["summary", "summary"],
        ),
    ];
    for (data, change, expected) in shapes {
        let (store, pipeline) = open();
        update(&pipeline, &format!("{RDFS}INSERT DATA {{ {data} }}"));
        let before = gap_arms(&store, || super::view(&store)).1;
        update(&pipeline, change);
        let after = gap_arms(&store, || super::view(&store)).1;
        let last = super::report(&store).last;
        println!("{change}: {before:?} then {after:?}, U1 {last}");
        assert_eq!([before, after], expected.map(|arm| vec![arm]), "{change}");
        if change.starts_with("INSERT") {
            assert_eq!(last, "delta", "{change}: U1 changed by its delta");
        }
    }
}

/// Spec (`parts`: the summary's arm stands for the scan's): at every revision of a history that
/// inserts members of an existential's class (U1's Skolem facts), asserts an eligible program
/// fact and retracts it, drains the class to no member and inserts one again, the four gap sets
/// a view reads from U1's summary are those the scan of U1's stack and eligible facts finds, the
/// named halves included (smaller where the gap is Skolem-only).
#[test]
fn a_views_gap_from_the_summary_is_the_gap_its_scan_finds() {
    let (store, pipeline) = open();
    let gap_sets = |label: &str| {
        let snapshot = store.engine().snapshot();
        let mut upper = crate::service::PublicationBasis::upper(&snapshot)
            .expect("published upper")
            .upper
            .expect("upper version");
        assert!(
            upper.gap.is_some() && upper.classes().is_empty(),
            "{label}: premise: a summary, no equality classes"
        );
        let kept = Arc::new(nrese_exec::Budget::unlimited());
        let read = |upper: &super::UpperVersion| {
            let (parts, arms) = gap_arms(&store, || {
                // L's memberships none, as the summary's arm requires of them.
                let lower = nrese_exec::ChargedVec::new(Arc::clone(&kept));
                let key = seam::key(&store.dl().bounds);
                super::parts(
                    &snapshot,
                    snapshot.revision(),
                    Ok(upper),
                    false,
                    lower,
                    &kept,
                    key,
                )
            });
            let view = parts.expect("parts").view;
            let sets = [
                view.gap_classes,
                view.gap_predicates,
                view.named_gap_classes,
                view.named_gap_predicates,
            ];
            (arms, sets)
        };
        let summary = read(&upper);
        upper.gap = None;
        let scan = read(&upper);
        println!("{label}: {summary:?}");
        assert_eq!(
            (summary.0, scan.0),
            (vec!["summary"], vec!["scan"]),
            "{label}"
        );
        assert_eq!(
            summary.1, scan.1,
            "{label}: the summary's gap sets are the scan's"
        );
        summary.1
    };
    update(
        &pipeline,
        &format!(
            "{RDFS}INSERT DATA {{
               :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] .
               :M a owl:Class .
               :x a owl:NamedIndividual , [ owl:complementOf [ owl:complementOf :M ] ] .
               :a0 a :A .
             }}"
        ),
    );
    let built = gap_sets("built");
    assert!(
        built[2].len() < built[0].len(),
        "premise: a Skolem-only class in the gap: {built:?}"
    );
    for change in [
        "INSERT DATA { :a1 a :A . }",
        "INSERT DATA { :x a :M . }",
        "DELETE DATA { :x a :M . }",
        "DELETE DATA { :a0 a :A . :a1 a :A . }",
        "INSERT DATA { :a2 a :A . }",
    ] {
        update(&pipeline, change);
        gap_sets(change);
    }
}
