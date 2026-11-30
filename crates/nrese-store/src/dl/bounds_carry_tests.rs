//! Spec (D16-1327): after each commit, the retained rules decision and kinds equal
//! a fresh map of the same asserted revision, and a commit that changes neither keeps them
//! without reading the store.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nrese_rdf::NamedNodeRef;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use super::seam::{self, Point};
use super::{Kinds, lock, routed_to_rules_within};
use crate::{
    MutationCommand, MutationPipeline, MutationTicket, Requester, SparqlUpdateRequest, StoreConfig,
    StoreService,
};

const PREFIXES: &str = "PREFIX : <urn:case:> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX sh: <http://www.w3.org/ns/shacl#> PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";
const SENTINEL: &str = ":Sentinel a owl:Class . :marker a :Sentinel .";

fn open() -> (Arc<StoreService>, MutationPipeline) {
    let store = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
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
    let ontology = super::super::source::read_snapshot(
        &snapshot,
        Arc::new(nrese_exec::Budget::unlimited()),
        &Default::default(),
    )
    .unwrap();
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
fn the_five_carry_traces_match_a_fresh_read() {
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
    let prefix = [
        ":a a :C .",
        ":a sh:path :b .",
        ":a sh:targetClass :C .",
        ":a :q sh:path .",
        ":q a owl:AnnotationProperty .",
        ":p a owl:DatatypeProperty .",
    ];
    let mut random: u64 = 1327;
    for sequence in 0..8 {
        let (store, pipeline) = open();
        let mut feed = prefix.map(str::to_owned).to_vec();
        let graph = [":g0", ":g1"];
        for g in graph {
            feed.extend(values.map(|v| format!("GRAPH {g} {{ :a :p {v} . }}")));
        }
        let mut present = vec![false; feed.len()];
        let mut change = format!("INSERT DATA {{ {SENTINEL} }}");
        for step in 0..=48 {
            update(&pipeline, &change);
            assert_eq!(
                record_difference(&store),
                None,
                "sequence {sequence}, step {step}: {change}"
            );
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            let slot = ((random >> 32) as usize) % feed.len();
            change = match (step % 12, present[slot]) {
                (0, _) => "INSERT DATA { GRAPH :g0 { :blank :p [] . } }".into(),
                (1, _) => "DELETE WHERE { GRAPH :g0 { :blank :p ?value } }".into(),
                (2, _) => {
                    "INSERT DATA { :cancelled :p \"cancelled\" }; DELETE DATA { :cancelled :p \"cancelled\" }".into()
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

/// Spec (D16-1327 C1): the carry-over's kind of a property, by index seeks, is the whole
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
        let ontology = super::super::source::read_snapshot(
            &pending,
            Arc::new(nrese_exec::Budget::unlimited()),
            &Default::default(),
        )
        .unwrap();
        assert!(ontology.axioms.iter().any(|axiom| match axiom {
            Axiom::DataPropertyDomain(p, _) => expected && *p == property.raw(),
            Axiom::ObjectPropertyDomain(p, _) => !expected && p.named() == property.raw(),
            _ => false,
        }));
        assert_eq!(
            super::carry::property_kind(&pending, &super::carry::Ids::of(&pending), property),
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

/// The route follows the profile both ways: an undeclared property's date value keeps the
/// store off the RL route, and deleting the date, its last reason to be off it, brings it
/// back; inserting a date on the route takes it off. Each record equals a fresh read's.
#[test]
fn the_route_follows_the_profile_when_an_excluded_value_comes_or_goes() {
    let date = r#""2020-01-01"^^xsd:date"#;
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
    ] {
        let (store, pipeline) = open();
        update(&pipeline, &format!("INSERT DATA {{ {SENTINEL} {base} }}"));
        assert_eq!(record_difference(&store), None, "{name}, seed");
        update(&pipeline, &change);
        assert_eq!(record_difference(&store), None, "{name}");
    }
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
    let _ = store.dl().bounds.keeps_route(&tx, false);
    let steps = get(Site::ScanSteps) - before;
    assert!(
        steps <= 20 * VALUES as u64,
        "{steps} scan steps for {VALUES} deleted values"
    );
}
