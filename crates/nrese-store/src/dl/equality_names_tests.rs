//! Which names an equality makes OWL 2 DL read otherwise than the rules ([`by_ontology_within`]):
//! asked from the smaller side, the store's equalities or the names, and told the same by both.

use super::cancellation_tests::{Draw, MARK_PREFIXES};
use super::*;
use crate::{MutationCommand, MutationTicket, Requester, SparqlUpdateRequest};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use std::cell::Cell;

thread_local! {
    /// How often this thread looked `owl:sameAs` up for one term, and how many of all such
    /// statements it walked.
    static ASKED: Cell<[usize; 2]> = const { Cell::new([0; 2]) };
    /// Whether this thread asks of every name, however few the equalities.
    pub(super) static OF_EVERY_NAME: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn asked_of_a_term() {
    let [of_a_term, walked] = ASKED.get();
    ASKED.set([of_a_term + 1, walked]);
}

pub(super) fn walked_an_equality() {
    let [of_a_term, walked] = ASKED.get();
    ASKED.set([of_a_term, walked + 1]);
}

/// A store under `owl2-dl` with `data` committed, its consistency not checked; `compact`:
/// equality by representatives. `None` where the commit is refused, or given up after ten
/// seconds, which it says: equalities among OWL's own names can keep one busy for minutes.
fn store(data: &str, compact: bool) -> Option<Arc<StoreService>> {
    let config = crate::StoreConfig {
        equality_by_representatives: compact,
        equality_compact: compact,
        dl: crate::DlConfig {
            consistency: crate::DlConsistency::Off,
            ..crate::DlConfig::default()
        },
        ..crate::StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::new(config).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Dl));
    let pipeline = crate::MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    let insert = SparqlUpdateRequest::new(format!("{MARK_PREFIXES}INSERT DATA {{ {data} }}"));
    let command = MutationCommand::Update(insert);
    let (requester, ticket) = (Requester::all(), &MutationTicket::new());
    let (committed, waits) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let over = waits.recv_timeout(std::time::Duration::from_secs(10));
            if over == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                eprintln!("a commit given up after 10 s (compact {compact}): {data}");
                ticket.cancel();
            }
        });
        let applied = pipeline.apply(command, &requester, ticket);
        drop(committed);
        applied.ok()
    })?;
    Some(store)
}

/// What the whole ontology at the store's latest revision tells, the terms looked up for it
/// and the equalities walked.
fn told(store: &StoreService) -> (Option<String>, [usize; 2]) {
    told_at(store, &store.engine().snapshot())
}

/// [`told`] of `snapshot`, a pending one too.
fn told_at(store: &StoreService, snapshot: &Snapshot) -> (Option<String>, [usize; 2]) {
    let ontology = read_ontology(store, snapshot, &|| false).unwrap();
    ASKED.set([0; 2]);
    let equal = equal_terms(snapshot, None);
    let why = by_ontology_within(snapshot, ontology.value(), equal, &|| false);
    (why.expect("never stopped"), ASKED.get())
}

/// The state `store`'s latest revision has with `equalities` pending, each of two names and a
/// graph's, all under `urn:test:` (no graph: the default one).
fn pending(store: &StoreService, equalities: &[(&str, &str, Option<&str>)]) -> Snapshot {
    let node = |name: &str| nrese_rdf::NamedNode::new_unchecked(format!("urn:test:{name}"));
    let mut tx = store.engine().transaction();
    for &(a, b, graph) in equalities {
        let graph = graph.map_or(nrese_rdf::GraphName::DefaultGraph, |g| node(g).into());
        let same_as = nrese_rdf::NamedNode::new_unchecked(OWL_SAME_AS);
        tx.insert(nrese_rdf::Quad::new(node(a), same_as, node(b), graph).as_ref());
    }
    tx.pending_snapshot()
}

/// Spec (D16's row on the cost beside an equality; the smaller side): a store with one equality
/// and many names asks of that equality's terms alone: no name is looked up, and no more
/// equalities are walked than there are. A name among the terms is told, one of the store's
/// own, of OWL's vocabulary, or a datatype; two individuals are told nothing.
#[test]
fn one_equality_beside_many_names_asks_of_its_terms_alone() {
    let classes: String = (0..400).map(|i| format!(":C{i} a owl:Class . ")).collect();
    let linked = ":f a owl:ObjectProperty , owl:InverseFunctionalProperty . ";
    // The reader calls no member of an unused enumeration an individual; the rules equate them.
    let listed = |names: &str| {
        format!(
            "{linked}owl:Thing rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :f ; \
             owl:hasValue :o ] . [] a owl:Class ; owl:oneOf ( {names} ) ."
        )
    };
    let cases = [
        (":a owl:sameAs :b .".to_owned(), None),
        (":C7 owl:sameAs :b .".to_owned(), Some("<urn:test:C7>")),
        (":b owl:sameAs :C7 .".to_owned(), Some("<urn:test:C7>")),
        (
            ":T a rdfs:Datatype ; owl:sameAs :b .".to_owned(),
            Some("<urn:test:T>"),
        ),
        (
            listed("owl:Restriction :e"),
            Some("<http://www.w3.org/2002/07/owl#Restriction>"),
        ),
        (
            listed("<http://www.w3.org/2001/XMLSchema#integer> :e"),
            Some("<http://www.w3.org/2001/XMLSchema#integer>"),
        ),
        (
            listed("rdfs:comment :e"),
            Some("<http://www.w3.org/2000/01/rdf-schema#comment>"),
        ),
        (
            format!(
                "{linked}:C1 rdfs:subClassOf _:r . _:r owl:unionOf ( :C2 :C3 ) ; :f :o . \
                 :z :f :o ."
            ),
            Some("a blank node that describes a class"),
        ),
    ];
    let mut wrong = Vec::new();
    for (equality, due) in cases {
        for compact in [false, true] {
            let store = store(&format!("{classes}{equality}"), compact).expect("committed");
            let (why, [looked_up, walked]) = told(&store);
            let right = match (due, &why) {
                (None, None) => true,
                (Some(due), Some(why)) => why.starts_with(due),
                _ => false,
            };
            if !right || looked_up > 0 || walked > 40 {
                wrong.push(format!(
                    "{equality} (compact {compact}): {looked_up} terms looked up, {walked} \
                     equalities walked; due {due:?}, told {why:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the same, the other side): more equalities than names are asked of by name, and no more
/// of them walked than there are names.
#[test]
fn many_equalities_beside_few_names_are_asked_by_name() {
    let pairs: String = (0..3000)
        .map(|i| format!(":a{i} owl:sameAs :b{i} . "))
        .collect();
    for compact in [false, true] {
        let store = store(&format!("{pairs}:C a owl:Class ."), compact).expect("committed");
        let (why, [looked_up, walked]) = told(&store);
        assert_eq!(why, None, "compact {compact}");
        assert!(
            (1..1000).contains(&looked_up) && walked <= looked_up + 100,
            "compact {compact}: {looked_up} terms looked up, {walked} equalities walked"
        );
    }
}

/// Spec (the same; the review of 28 December): where equality is kept by representatives, the
/// check asks the classes. A read of all equalities would make every pair of a class before it
/// gives the first. A class after another one, committed and pending, either side asking: no
/// copy is made.
#[test]
fn a_class_of_equal_terms_is_never_written_out_in_pairs() {
    let copies = || nrese_engine::witness::get(nrese_engine::witness::Site::ExpandCopies);
    let more: String = (1..6).map(|i| format!(":m0 owl:sameAs :m{i} . ")).collect();
    let store =
        store(&format!(":a owl:sameAs :b . {more}:C a owl:Class ."), true).expect("committed");
    let committed = store.engine().snapshot();
    let inside = pending(&store, &[("n0", "n1", None), ("n0", "n2", None)]);
    // The count sees a read of the pairs: two of the first class, six of the second.
    let before = copies();
    let same_as = committed.lookup(NamedNodeRef::new_unchecked(OWL_SAME_AS).into());
    let pairs = any_graph(None, same_as, None);
    let read = committed.quads_for_pattern_in(ReadModel::Materialised, &pairs);
    assert_eq!(
        (read.count(), copies() - before),
        (2 * 2 + 6 * 6, 2 * 2 + 6 * 6)
    );
    for (state, snapshot) in [("committed", &committed), ("pending", &inside)] {
        for every_name in [false, true] {
            OF_EVERY_NAME.set(every_name);
            let before = copies();
            let (why, _) = told_at(&store, snapshot);
            OF_EVERY_NAME.set(false);
            assert_eq!(
                (why, copies() - before),
                (None, 0),
                "{state}, every name {every_name}"
            );
        }
    }
}

/// Spec (the same; the second look of 28 December): once a store holds any named graph, an
/// index scan for a named graph's equalities passes every equality of the default graph. So the
/// index is asked for their number first. One equality beside 20,000 reflexive statements and
/// one other statement in a named graph: either side passes few keys. With an equality in the
/// named graph the scan is needed, and it asks the stop by the keys it passes: a stop that fires
/// inside it ends it within two polls, and nothing is told as known.
#[test]
fn equalities_beside_a_named_graph_are_counted_before_they_are_looked_for() {
    let passed = || nrese_engine::witness::get(nrese_engine::witness::Site::ScanSteps);
    let store = store(
        ":C a owl:Class . :a owl:sameAs :b . GRAPH :g { :x a :C . }",
        true,
    )
    .expect("committed");
    let names: Vec<String> = (0..20_000).map(|i| format!("r{i}")).collect();
    let reflexive: Vec<_> = names
        .iter()
        .map(|r| (r.as_str(), r.as_str(), None))
        .collect();
    let told_by =
        |equalities: &[(&str, &str, Option<&str>)], every_name, stop: &dyn Fn(u64) -> bool| {
            let snapshot = pending(&store, equalities);
            let ontology = read_ontology(&store, &snapshot, &|| false).unwrap();
            // The classes are built here, before the keys are counted.
            assert!(equal_terms(&snapshot, None));
            OF_EVERY_NAME.set(every_name);
            let before = passed();
            let ends = || stop(passed() - before);
            let why = by_ontology_within(&snapshot, ontology.value(), true, &ends);
            OF_EVERY_NAME.set(false);
            (why, passed() - before)
        };
    for every_name in [false, true] {
        let (why, keys) = told_by(&reflexive, every_name, &|_| false);
        assert_eq!(why, Some(None), "every name {every_name}");
        assert!(keys < 1000, "every name {every_name}: {keys} keys passed");
    }
    let mut named = reflexive.clone();
    named.push(("C", "b", Some("g")));
    let (why, keys) = told_by(&named, false, &|_| false);
    let why = why
        .expect("never stopped")
        .expect("a class is equal to an individual");
    assert!(
        why.starts_with("<urn:test:C>") && keys > 20_000,
        "{why}, {keys} keys"
    );
    let (why, keys) = told_by(&named, false, &|passed| passed > 5000);
    assert_eq!(why, None, "a stopped search tells nothing");
    assert!(
        keys < 5000 + 3 * 4096,
        "{keys} keys passed, the stop fired after 5,000"
    );
}

/// Spec (the same): an equality is asked of wherever it stands: in the default graph or in a
/// named one, committed or pending, under both kinds of equality. A class's name equal to an
/// individual is told in each; two individuals are told nothing.
#[test]
fn an_equality_is_asked_of_in_every_graph_and_inside_a_transaction() {
    let mut wrong = Vec::new();
    for compact in [false, true] {
        for graph in [None, Some("g")] {
            for (equated, due) in [("C", Some("<urn:test:C>")), ("a", None)] {
                let statement = format!(":{equated} owl:sameAs :b .");
                let statement = match graph {
                    None => statement,
                    Some(g) => format!("GRAPH :{g} {{ {statement} }}"),
                };
                let committed = store(&format!(":C a owl:Class . {statement}"), compact);
                let committed = committed.expect("committed");
                let base = store(":C a owl:Class .", compact).expect("committed");
                let inside = pending(&base, &[(equated, "b", graph)]);
                for (state, (why, _)) in [
                    ("committed", told(&committed)),
                    ("pending", told_at(&base, &inside)),
                ] {
                    let right = match (due, &why) {
                        (None, None) => true,
                        (Some(due), Some(why)) => why.starts_with(due),
                        _ => false,
                    };
                    if !right {
                        wrong.push(format!(
                            "{equated} (compact {compact}, graph {graph:?}, {state}): {why:?}"
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec (the same): the two sides tell the same words. Random stores of classes, properties,
/// datatypes, blank nodes that describe something, lists, individuals and statements of OWL's
/// own names, with equalities between any of them in the default graph or a named one, under
/// both kinds of equality, committed and with one more pending: what the equalities' terms tell
/// is what asking of every name tells, and both kinds of equality tell the same kind of reason.
/// `NRESE_FUZZ_SEED` (default 0) varies them; each run prints how many stores told a name, a
/// blank node, and another reason or none.
#[test]
fn seeded_asking_of_the_equalities_tells_what_asking_of_every_name_tells() {
    const STORES: usize = 75;
    let fuzz = nrese_seed::seed().unwrap_or(0);
    let mut r = Draw(fuzz.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x6571_6e61);
    let terms = [
        ":a",
        ":b",
        ":c",
        ":d",
        ":A",
        ":B",
        ":p",
        ":q",
        ":n",
        ":T",
        "_:x",
        "_:y",
        "_:z",
        "owl:Thing",
        "owl:Class",
        "owl:Restriction",
        "rdfs:label",
        "rdfs:Datatype",
        "owl:versionIRI",
        "<http://www.w3.org/2001/XMLSchema#integer>",
        "<http://www.w3.org/2001/XMLSchema#minInclusive>",
    ];
    let schema = [
        ":A a owl:Class .",
        ":B a owl:Class ; rdfs:subClassOf :A .",
        ":p a owl:ObjectProperty .",
        ":q a owl:DatatypeProperty ; rdfs:range :T .",
        ":T a rdfs:Datatype .",
        ":n a owl:AnnotationProperty . :a :n :b .",
        "_:x owl:unionOf ( :A :B ) .",
        ":A rdfs:subClassOf _:y . _:y a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B .",
        "_:z owl:inverseOf :p .",
        ":a a :A . :b :p :c . :d :q 3 .",
        ":h a owl:Ontology ; :n \"h\" .",
        ":f a owl:ObjectProperty , owl:InverseFunctionalProperty . _:y :f :o . :a :f :o .",
        ":g a owl:ObjectProperty , owl:InverseFunctionalProperty . owl:Thing rdfs:subClassOf \
         [ a owl:Restriction ; owl:onProperty :g ; owl:hasValue :o ] .",
        "[] a owl:Class ; owl:oneOf ( owl:Restriction :a ) .",
        "[] a owl:Class ; owl:oneOf ( <http://www.w3.org/2001/XMLSchema#integer> :b ) .",
        "[] a owl:Class ; owl:oneOf ( rdfs:label owl:versionIRI ) .",
    ];
    let (mut wrong, mut judged, mut found) = (Vec::new(), 0, [0usize; 3]);
    let kind = |why: &Option<String>| match why {
        // Its words hold a name's too.
        Some(why) if why.starts_with("a blank node") => 1,
        Some(why) if why.contains("an individual equal to another") => 0,
        _ => 2,
    };
    let names = ["a", "b", "A", "B", "p", "q", "T"];
    let mut drawn = 0;
    // More stores while a kind of reason has none: of the first ones alone, about one seed in twenty has no blank node's.
    for case in 0..STORES * 4 {
        if case >= STORES && (found.iter().all(|&n| n > 0) || !wrong.is_empty()) {
            break;
        }
        drawn += 1;
        let mut data = String::new();
        for statement in schema {
            if r.below(2) == 0 {
                data += statement;
                data += " ";
            }
        }
        for _ in 0..1 + r.below(4) {
            let equality = format!("{} owl:sameAs {} . ", r.pick(&terms), r.pick(&terms));
            data += &match r.below(3) {
                0 => format!("GRAPH :g {{ {equality}}} "),
                _ => equality,
            };
        }
        let graph = (r.below(2) == 0).then_some("g");
        let more = [(r.pick(&names), r.pick(&names), graph)];
        let mut kinds = Vec::new();
        for compact in [false, true] {
            let Some(store) = store(&data, compact) else {
                continue;
            };
            judged += 1;
            let committed = store.engine().snapshot();
            let inside = pending(&store, &more);
            for (state, snapshot) in [("committed", &committed), ("pending", &inside)] {
                let (few, _) = told_at(&store, snapshot);
                OF_EVERY_NAME.set(true);
                let (every, _) = told_at(&store, snapshot);
                OF_EVERY_NAME.set(false);
                found[kind(&every)] += 1;
                if state == "committed" {
                    kinds.push(every.clone());
                }
                if few != every {
                    wrong.push(format!(
                        "store {case} (compact {compact}, {state}, {more:?}): {few:?}, by every \
                         name {every:?}\n  {data}"
                    ));
                }
            }
        }
        if let [stored, classes] = &kinds[..]
            && kind(stored) != kind(classes)
        {
            wrong.push(format!(
                "store {case}: as stored {stored:?}, by representatives {classes:?}\n  {data}"
            ));
        }
    }
    eprintln!(
        "NRESE_FUZZ_SEED={fuzz}: {judged} of {} stores judged, each with and without a pending \
         equality; [a name, a blank node, another reason or none]: {found:?}",
        2 * drawn
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // More judged than drawn: some store was judged under both kinds of equality.
    assert!(
        judged > drawn && found.iter().all(|&n| n > 0),
        "{judged} judged of {drawn} drawn, {found:?}"
    );
}
