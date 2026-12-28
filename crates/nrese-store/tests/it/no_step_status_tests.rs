//! A path that can match no step pairs each name with itself (SPARQL 1.1 Query §18.4,
//! ZeroLengthPath). To OWL 2 a name is also every name equal to it, and the store gives only the
//! first. So where an equality can matter to such a path, its answer isn't told `complete`
//! (`docs/spec/reasoning-semantics.md`, "What may be `complete`"). The rows stay as they are.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    CancellationToken, MutationPipeline, QlRewritingMode, ReadScope, SparqlQueryRequest,
    StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX : <http://example.com/> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";
const REASON: &str = "the query has a path that can match no step, and ";

const DECLARED: &str = ":p a owl:ObjectProperty . :q a owl:ObjectProperty . \
     :a a owl:NamedIndividual . :b a owl:NamedIndividual . :c a owl:NamedIndividual . \
     :x a owl:NamedIndividual . :y a owl:NamedIndividual .";

/// `data` committed under `ruleset` (`owl2-rl` with the QL rewriting on), its equality kept as
/// `form` says.
fn store(data: &str, ruleset: ReasoningMode, form: &str) -> MutationPipeline {
    let config = StoreConfig {
        ql_rewriting: match ruleset {
            ReasoningMode::Owl2Rl => QlRewritingMode::On,
            _ => QlRewritingMode::Auto,
        },
        equality_by_representatives: form != "replication",
        equality_compact: form.starts_with("compact"),
        equality_canonical_answers: form.ends_with("canonical answers"),
        ..StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::new(config).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ruleset));
    let pipeline = MutationPipeline::new(store, Arc::new(reasoner));
    let data = format!("{PREFIXES}INSERT DATA {{ {DECLARED} {data} }}");
    pipeline.execute_update_str(&data).unwrap();
    pipeline
}

/// The word on `query`'s answer and whether [`REASON`] is among its reasons, as the run and the
/// plan give them, and the run's reasons.
fn told(store: &StoreService, query: &str, scope: ReadScope) -> ([(String, bool); 2], Vec<String>) {
    let request = SparqlQueryRequest::new(format!("{PREFIXES}{query}"), scope);
    let prepared = store.prepare_query(&request).unwrap();
    let plan = store.plan_query(&prepared, &CancellationToken::new());
    let run = store.execute_query(&request).unwrap().completeness.unwrap();
    let plan = plan.unwrap().completeness.unwrap();
    let said = [&run, &plan].map(|claim| {
        let ours = claim.reasons.iter().any(|r| r.text.starts_with(REASON));
        (claim.as_str().to_owned(), ours)
    });
    let reasons = run.reasons.iter().map(|r| r.text.clone()).collect();
    (said, reasons)
}

const EQUAL: &str = ":a owl:sameAs :b . :x :p :y . :c :q :a .";

#[test]
fn a_path_of_no_step_is_complete_only_where_no_equality_matters_to_it() {
    let lowered = [
        "SELECT ?y { :a :p* ?y }",
        "SELECT ?y { :b :p? ?y }",
        "SELECT ?y { ?y :p* :b }",
        "ASK { :a :p* :b }",
        "ASK { :b :p* :a }",
        "SELECT ?x ?y { ?x :p* ?y }",
        "SELECT ?x ?y { ?x :p? ?y }",
        "SELECT ?x ?y { ?x (:p|:q)* ?y }",
        "SELECT ?x ?y { ?x :p?/:q* ?y }",
        "SELECT ?y { :a :p?/:q*/:p? ?y }",
        "SELECT ?m ?y { ?x :q ?m . ?m :p* ?y }",
    ];
    // A path that takes a step, and one from a name that is equal to no other.
    let steps = [
        "SELECT ?x ?y { ?x :p+ ?y }",
        "SELECT ?x ?y { ?x :p/:q* ?y }",
        "SELECT ?x ?y { ?x :p*/:q?/:p ?y }",
        "SELECT ?x ?y { ?x :p?/:q/:p* ?y }",
        "SELECT ?x ?z { ?x :p/:q* ?y . ?y :q ?z }",
        "SELECT ?y { :a :q+ ?y }",
    ];
    let others = [
        "SELECT ?y { :x :p* ?y }",
        "SELECT ?y { :x :p?/:q* ?y }",
        "ASK { :x :p? :y }",
    ];
    let mut wrong = Vec::new();
    let mut check = |store: &MutationPipeline, data: &str, query: &str, word: &str| {
        let (said, reasons) = told(store.store(), query, ReadScope::All);
        let want = (word.to_owned(), word != "complete");
        if said != [want.clone(), want] {
            wrong.push(format!("{data}: {query}: {said:?} {reasons:?}"));
        }
    };
    for ruleset in [ReasoningMode::Owl2Rl, ReasoningMode::Owl2Dl] {
        for form in ["replication", "representatives", "compact"] {
            let name = format!("{ruleset:?}, {form}");
            let equal = store(EQUAL, ruleset, form);
            for query in lowered {
                check(&equal, &name, query, "sound-only");
            }
            let negated = "SELECT ?x { ?x :p ?z FILTER NOT EXISTS { ?x :q* :a } }";
            check(&equal, &name, negated, "unsound");
            for query in steps.iter().chain(&others) {
                check(&equal, &name, query, "complete");
            }
            for data in [
                ":a owl:sameAs :a . :x :p :y . :c :q :a .",
                ":x :p :y . :c :q :a .",
            ] {
                let store = store(data, ruleset, form);
                for query in lowered.iter().chain(&steps).chain(&others) {
                    check(&store, &format!("{name}, {data}"), query, "complete");
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The class whose one member is `:b`.
const ONLY_B: &str = ":C a owl:Class ; owl:equivalentClass [ a owl:Class ; owl:oneOf ( :b ) ] .";

/// Spec: OWL 2 Direct Semantics §2.2: the one member of `ObjectOneOf(:b)` is `:b`, so `:a` in that
/// class is `:b`. No OWL 2 RL rule derives it, so the closure doesn't hold it. An equality of
/// individuals that no name stands for pairs no names.
#[test]
fn owl2_dl_tells_of_an_equality_the_rules_do_not_derive() {
    let some = |class: &str| {
        format!("[ a owl:Restriction ; owl:onProperty :q ; owl:someValuesFrom {class} ]")
    };
    let one = format!("{ONLY_B} :a a :C . :x :p :y .");
    // With the class of `:b` alone the upper bound has an equality to be asked for, `:b` with itself.
    let unnamed = format!(
        "{ONLY_B} :D a owl:Class . :E a owl:Class . :F a owl:Class . :q a owl:FunctionalProperty . \
         :D rdfs:subClassOf {} , {} . :a a :D . :x :p :y .",
        some(":E"),
        some(":F")
    );
    let paths = [
        "SELECT ?y { :a :p* ?y }",
        "SELECT ?y { ?y :p? :b }",
        "SELECT ?x ?y { ?x :p* ?y }",
        "ASK { :a :p* :b }",
    ];
    let mut wrong = Vec::new();
    let mut check = |store: &MutationPipeline, case: &str, query: &str, word: &str| {
        let (said, reasons) = told(store.store(), query, ReadScope::All);
        let want = (word.to_owned(), word != "complete");
        if said != [want.clone(), want] {
            wrong.push(format!("{case}: {query}: {said:?} {reasons:?}"));
        }
    };
    let equal = store(&one, ReasoningMode::Owl2Dl, "representatives");
    for query in paths {
        check(&equal, "one of", query, "sound-only");
    }
    for query in ["SELECT ?y { :x :p* ?y }", "SELECT ?y { :a :p+ ?y }"] {
        check(&equal, "one of", query, "complete");
    }
    let left = format!("{PREFIXES}DELETE DATA {{ :a a :C }}");
    equal.execute_update_str(&left).unwrap();
    let unnamed = store(&unnamed, ReasoningMode::Owl2Dl, "representatives");
    for query in paths {
        check(&equal, "no longer one of", query, "complete");
        check(&unnamed, "only unnamed ones equal", query, "complete");
    }
    // A value no name stands for is in the class of `:b`: alone with it, and with `:c`.
    let beside = format!(
        "{ONLY_B} :D a owl:Class ; rdfs:subClassOf {} . :a a :D . :x :p :y .",
        some(":C")
    );
    let alone = store(&beside, ReasoningMode::Owl2Dl, "representatives");
    let named = store(
        &format!("{beside} :c a :C ."),
        ReasoningMode::Owl2Dl,
        "representatives",
    );
    for query in paths {
        check(&alone, "an unnamed one equal to :b", query, "complete");
    }
    check(&named, "with :c", "SELECT ?y { ?y :p? :b }", "sound-only");
    check(
        &named,
        "with :c",
        "SELECT ?x ?y { ?x :p* ?y }",
        "sound-only",
    );
    check(&named, "with :c", "SELECT ?y { :a :p* ?y }", "complete");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: docs/ops/config-reference.md, `reasoner.equality_answers = "canonical"`: equal names are one
/// name, whichever of them the query writes, so with no step nothing is missing.
#[test]
fn canonical_answers_miss_no_name_with_no_step() {
    let compact = store(EQUAL, ReasoningMode::Owl2Rl, "compact, canonical answers");
    let rows = |query: &str| {
        let request = SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
        let result = compact.store().execute_query(&request).unwrap();
        serde_json::from_slice::<serde_json::Value>(&result.payload).unwrap()
    };
    for ask in ["ASK { :a :p* :b }", "ASK { :b :p* :a }"] {
        assert_eq!(rows(ask)["boolean"], true, "{ask}");
    }
    let [from_a, from_b] = ["SELECT ?y { :a :p* ?y }", "SELECT ?y { :b :p* ?y }"].map(rows);
    assert_eq!(from_a["results"], from_b["results"]);
    assert_eq!(from_a["results"]["bindings"].as_array().unwrap().len(), 1);
    let (said, _) = told(compact.store(), "SELECT ?y { :a :p* ?y }", ReadScope::All);
    assert!(said.iter().all(|(_, ours)| !ours), "{said:?}");
    // The setting alone collapses nothing: it takes compact storage.
    let form = "representatives, canonical answers";
    let apart = store(EQUAL, ReasoningMode::Owl2Rl, form);
    let (said, _) = told(apart.store(), "ASK { :a :p* :b }", ReadScope::All);
    assert!(said.iter().all(|(_, ours)| *ours), "{said:?}");
}

/// Spec: as above, under `owl2-dl`: names that the closure equates are one name there. Two that
/// only OWL 2 DL equates stay two, and an answer can miss one.
#[test]
fn canonical_answers_under_owl2_dl_tell_only_of_what_the_rules_do_not_derive() {
    for (data, told_of) in [
        (EQUAL.to_owned(), false),
        (format!("{ONLY_B} {EQUAL}"), false),
        (format!("{ONLY_B} :a a :C . :x :p :y ."), true),
    ] {
        let store = store(&data, ReasoningMode::Owl2Dl, "compact, canonical answers");
        // With `:a` in `{ :b }` the ASK is true to OWL 2 DL, and answered false.
        let queries = [
            "ASK { :a :p* :b }",
            "SELECT ?y { :a :p* ?y }",
            "SELECT ?x ?y { ?x :p* ?y }",
        ];
        for query in queries {
            let (said, reasons) = told(store.store(), query, ReadScope::All);
            let ours = said.each_ref().map(|(_, ours)| *ours);
            assert_eq!(ours, [told_of; 2], "{data}: {query}: {reasons:?}");
        }
    }
}

/// Spec: "Marked lower on purpose" there: the status of a reader of some graphs says nothing about
/// the others, so an equality changes no word and no reason of theirs.
#[test]
fn a_reader_of_some_graphs_is_told_of_no_equality() {
    let access = GraphAccess {
        patterns: GraphPatterns {
            default_graph: true,
            ..GraphPatterns::default()
        },
        inferred: true,
        inferred_by_support: true,
        ..GraphAccess::default()
    };
    let scope = ReadScope::Graphs(Arc::new(access));
    let hidden = ":x :p :y . :c :q :a . GRAPH :hidden { :a owl:sameAs :b }";
    let stores = [hidden, ":x :p :y . :c :q :a ."]
        .map(|data| store(data, ReasoningMode::Owl2Rl, "representatives"));
    for query in ["SELECT ?y { :a :p* ?y }", "SELECT ?x ?y { ?x :p* ?y }"] {
        let [one, other] = [0, 1].map(|n| told(stores[n].store(), query, scope.clone()));
        assert_eq!(one, other, "{query}");
        assert_eq!(one.0[0], ("sound-only".to_owned(), false), "{query}");
    }
}
