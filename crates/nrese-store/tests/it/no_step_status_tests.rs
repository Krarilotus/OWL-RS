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

const PREFIXES: &str =
    "PREFIX : <http://example.com/> PREFIX owl: <http://www.w3.org/2002/07/owl#> ";
const REASON: &str = "the query has a path that can match no step, and the data read holds \
                      `owl:sameAs` between two names";

const DECLARED: &str = ":p a owl:ObjectProperty . :q a owl:ObjectProperty . \
     :a a owl:NamedIndividual . :b a owl:NamedIndividual . :c a owl:NamedIndividual . \
     :x a owl:NamedIndividual . :y a owl:NamedIndividual .";

/// `data` committed under `ruleset` (`owl2-rl` with the QL rewriting on), its equality kept as
/// `form` says.
fn store(data: &str, ruleset: ReasoningMode, form: &str) -> Arc<StoreService> {
    let config = StoreConfig {
        ql_rewriting: match ruleset {
            ReasoningMode::Owl2Rl => QlRewritingMode::On,
            _ => QlRewritingMode::Auto,
        },
        equality_by_representatives: form != "replication",
        equality_compact: form.starts_with("compact"),
        equality_canonical_answers: form == "compact, canonical answers",
        ..StoreConfig::in_memory()
    };
    let store = Arc::new(StoreService::new(config).unwrap());
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ruleset));
    MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner))
        .execute_update_str(&format!("{PREFIXES}INSERT DATA {{ {DECLARED} {data} }}"))
        .unwrap();
    store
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
    let mut check = |store: &StoreService, data: &str, query: &str, word: &str| {
        let (said, reasons) = told(store, query, ReadScope::All);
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

/// Spec: docs/ops/config-reference.md, `reasoner.equality_answers = "canonical"`: equal names are one
/// name, whichever of them the query writes, so with no step nothing is missing.
#[test]
fn canonical_answers_miss_no_name_with_no_step() {
    let store = store(EQUAL, ReasoningMode::Owl2Rl, "compact, canonical answers");
    let rows = |query: &str| {
        let request = SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
        let result = store.execute_query(&request).unwrap();
        serde_json::from_slice::<serde_json::Value>(&result.payload).unwrap()
    };
    for ask in ["ASK { :a :p* :b }", "ASK { :b :p* :a }"] {
        assert_eq!(rows(ask)["boolean"], true, "{ask}");
    }
    let [from_a, from_b] = ["SELECT ?y { :a :p* ?y }", "SELECT ?y { :b :p* ?y }"].map(rows);
    assert_eq!(from_a["results"], from_b["results"]);
    assert_eq!(from_a["results"]["bindings"].as_array().unwrap().len(), 1);
    let (said, _) = told(&store, "SELECT ?y { :a :p* ?y }", ReadScope::All);
    assert!(said.iter().all(|(_, ours)| !ours), "{said:?}");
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
        let [one, other] = [0, 1].map(|n| told(&stores[n], query, scope.clone()));
        assert_eq!(one, other, "{query}");
        assert_eq!(one.0[0], ("sound-only".to_owned(), false), "{query}");
    }
}
