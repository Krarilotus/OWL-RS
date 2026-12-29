use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::{
    ConsistencyStatus, InvalidStatements, MutationCommand, MutationCommitReport, MutationError,
    MutationPipeline, MutationTicket, QlRewritingMode, ReadModel, ReadScope, Requester,
    SparqlQueryRequest, SparqlUpdateRequest, StoreConfig, StoreError, StoreService,
};
use serde_json::Value;

use crate::support::{in_memory_store_config, load_past_the_pipeline};

const PREFIXES: &str = "PREFIX : <http://example.com/> \
    PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> ";

const INTERSECTIONS: [(&str, &str, u64); 4] = [
    ("rdf:nil", ":C owl:intersectionOf rdf:nil . :x a :D .", 1),
    (
        "rdf:nil, classes declared",
        ":C a owl:Class ; owl:intersectionOf rdf:nil . :D a owl:Class . :x a :D .",
        1,
    ),
    (
        "sameAs rdf:nil",
        ":C owl:intersectionOf :l . :l owl:sameAs rdf:nil . :x a :D .",
        2,
    ),
    (
        "sameAs rdf:nil with union",
        ":C owl:intersectionOf :l . :l owl:sameAs rdf:nil . \
         :U owl:unionOf :l . :x a :D . :y a :U .",
        3,
    ),
];

const LIST: &str = ":C owl:intersectionOf :l . \
    :l rdf:first :A ; rdf:rest :tail . :tail rdf:first :B ; rdf:rest rdf:nil .";
const INSTANCES: &str = ":x a :A, :B .";
const EMPTY_AFTER_EDIT: &str = ":C owl:intersectionOf rdf:nil . :x a :A, :B .";

fn check_cells(mut check: impl FnMut(&str, ReasoningMode, &mut Vec<String>)) {
    let mut failures = Vec::new();
    for equality in ["representatives", "replicate", "compact"] {
        for mode in [ReasoningMode::Owl2Rl, ReasoningMode::Owl2Dl] {
            check(equality, mode, &mut failures);
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

fn cell(failures: &mut Vec<String>, label: &str, check: impl FnOnce()) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(check)) {
        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown panic");
        failures.push(format!("{label}: {message}"));
    }
}

fn config(equality: &str, storage: StoreConfig) -> StoreConfig {
    StoreConfig {
        equality_by_representatives: equality != "replicate",
        equality_compact: equality == "compact",
        invalid_statements: InvalidStatements::Strict,
        ..storage
    }
}

fn pipeline(store: StoreService, mode: ReasoningMode) -> MutationPipeline {
    MutationPipeline::new(
        Arc::new(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    )
}

fn update(
    pipeline: &MutationPipeline,
    update: &str,
) -> Result<MutationCommitReport, MutationError> {
    pipeline.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{update}"))),
        &Requester::all(),
        &MutationTicket::new(),
    )
}

fn insert(pipeline: &MutationPipeline, data: &str) -> Result<MutationCommitReport, MutationError> {
    update(pipeline, &format!("INSERT DATA {{ {data} }}"))
}

fn rebuild(store: &StoreService, mode: ReasoningMode) -> Result<(), StoreError> {
    let program = ReasonerConfig::for_mode(mode)
        .materialised_program()
        .expect("materialised program");
    store.rematerialise(program).map(|_| ())
}

fn answer(store: &StoreService, query: &str, read_model: Option<ReadModel>) -> Value {
    let mut request = SparqlQueryRequest::all(format!("{PREFIXES}{query}"));
    request.read_model = read_model;
    let result = store.execute_query(&request).expect("query");
    serde_json::from_slice(&result.payload).expect("SPARQL JSON")
}

fn ask(store: &StoreService, pattern: &str, read_model: Option<ReadModel>) -> bool {
    answer(store, &format!("ASK {{ {pattern} }}"), read_model)["boolean"]
        .as_bool()
        .expect("ASK answer")
}

fn assert_list_input(store: &StoreService, data: &str, pattern: &str, count: u64) {
    let answer = answer(
        store,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ {pattern} }}"),
        Some(ReadModel::Asserted),
    );
    assert_eq!(
        answer["results"]["bindings"][0]["n"]["value"]
            .as_str()
            .and_then(|value| value.parse::<u64>().ok()),
        Some(count),
        "asserted list statements: {answer}"
    );
    assert!(ask(store, data, Some(ReadModel::Asserted)), "{data}");
}

fn assert_intersection_input(store: &StoreService, data: &str, count: u64) {
    assert_list_input(
        store,
        data,
        "VALUES ?p { owl:intersectionOf owl:unionOf owl:sameAs } ?s ?p ?o",
        count,
    );
}

/// The answers about `:x a :C`. Under `owl2-dl` an empty intersection written as
/// `rdf:nil` is `owl:Thing` (OWL 2 Mapping to RDF, Tables 15 and 18), so `:x` is a `:C`;
/// the reader takes an undeclared `:C` as a class by its use, as it does elsewhere. Reached
/// through `owl:sameAs` it is no list the mapping reads, and nothing follows. The partial
/// rules (`owl2-rl`) derive no such type.
fn assert_intersection_answers(
    store: &StoreService,
    mode: ReasoningMode,
    data: &str,
    asserted_type: &str,
) {
    let thing = mode == ReasoningMode::Owl2Dl && data.contains("owl:intersectionOf rdf:nil");
    assert_eq!(
        ask(store, ":x a :C", None),
        thing,
        "ASK over the empty intersection"
    );
    let result = answer(store, "SELECT ?c { :x a ?c }", None);
    let rows = result["results"]["bindings"].as_array().expect("types");
    assert_eq!(
        rows.iter()
            .any(|row| row["c"]["value"] == "http://example.com/C"),
        thing,
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|row| row["c"]["value"] == asserted_type),
        "{rows:?}"
    );
}

/// Spec: OWL 2 Profiles §4.3 tables 6 and 9 give no grounded `cls-int1` conclusion
/// for a list with no members. Its partial rules leave the asserted type readable.
/// OWL 2 Structural Specification §8.1.1 requires at least two intersection operands, and
/// OWL 2 Mapping to RDF Tables 15 and 18 read an empty intersection list as `owl:Thing`, so
/// under `owl2-dl` `:x` is a `:C`. A commit and the following ordinary commit leave the
/// store usable.
#[test]
fn an_empty_intersection_can_be_committed() {
    check_cells(|equality, mode, failures| {
        for (name, data, count) in INTERSECTIONS {
            let label = format!("commit, {mode:?}, {equality}, {name}");
            cell(failures, &label, || {
                let store =
                    StoreService::new(config(equality, in_memory_store_config())).expect("store");
                let writer = pipeline(store, mode);
                let outcome = insert(&writer, data);
                assert_intersection_input(writer.store(), data, count);
                assert_intersection_answers(writer.store(), mode, data, "http://example.com/D");
                assert!(
                    matches!(
                        insert(&writer, ":z a :D ."),
                        Ok(MutationCommitReport::Applied { .. })
                    ),
                    "following commit after {outcome:?}"
                );
                assert!(ask(writer.store(), ":z a :D", None));
            });
        }

        let label = format!("edit to rdf:nil, {mode:?}, {equality}");
        cell(failures, &label, || {
            let store =
                StoreService::new(config(equality, in_memory_store_config())).expect("store");
            let writer = pipeline(store, mode);
            let initial = format!("{LIST} {INSTANCES}");
            insert(&writer, &initial).expect("write a nonempty intersection");
            assert_intersection_input(writer.store(), &initial, 1);
            assert!(ask(writer.store(), ":x a :C", None));

            let edit = format!(
                "DELETE DATA {{ {LIST} }}; INSERT DATA {{ :C owl:intersectionOf rdf:nil . }}"
            );
            update(&writer, &edit).expect("empty the intersection");
            assert_intersection_input(writer.store(), EMPTY_AFTER_EDIT, 1);
            assert_intersection_answers(
                writer.store(),
                mode,
                EMPTY_AFTER_EDIT,
                "http://example.com/A",
            );
        });
    });
}

/// Spec: OWL 2 Profiles §4.3 tables 6 and 9 leave `cls-int1` without a binding
/// for its subject at zero members, so the partial rules derive no such type on rebuild.
/// OWL 2 Structural Specification §8.1.1 requires at least two intersection operands, and
/// OWL 2 Mapping to RDF Tables 15 and 18 read an empty intersection list as `owl:Thing`, so
/// under `owl2-dl` `:x` is a `:C`.
#[test]
fn an_empty_intersection_can_be_rebuilt_after_reopening() {
    check_cells(|equality, mode, failures| {
        for (name, data, count) in
            INTERSECTIONS
                .into_iter()
                .chain([("final state of the edit", EMPTY_AFTER_EDIT, 1)])
        {
            let label = format!("rebuild, {mode:?}, {equality}, {name}");
            cell(failures, &label, || {
                let dir = tempfile::tempdir().expect("directory");
                let config = || config(equality, StoreConfig::on_disk(dir.path()));
                let store = StoreService::new(config()).expect("store");
                load_past_the_pipeline(&store, &format!("{PREFIXES}{data}"));
                drop(store);
                let writer = pipeline(StoreService::new(config()).expect("reopen"), mode);
                assert_intersection_input(writer.store(), data, count);
                rebuild(writer.store(), mode).expect("rebuilt");
                let asserted_type = if data == EMPTY_AFTER_EDIT {
                    "http://example.com/A"
                } else {
                    "http://example.com/D"
                };
                assert_intersection_answers(writer.store(), mode, data, asserted_type);
            });
        }
    });
}

/// Spec: OWL 2 Profiles §4.3 tables 4–7 and 9 give no conclusions or violations
/// from absent list members or pairs. A key has at least one property (OWL 2
/// Structural Specification §9.5), so an empty one equates nothing. As with the empty
/// intersection in table 6 and §8.1.1 there, the expected answers are those of the
/// partial rules, including when equality reaches the empty list.
#[test]
fn other_empty_list_rules_keep_their_answers() {
    let cases = [
        ("unionOf", ":C owl:unionOf", ":x a :D .", ":x a :C", false),
        (
            "propertyChainAxiom",
            ":p owl:propertyChainAxiom",
            ":x :q :y .",
            ":x :p ?y",
            false,
        ),
        (
            "hasKey",
            ":C owl:hasKey",
            ":x a :C . :y a :C .",
            ":x owl:sameAs :y",
            false,
        ),
        ("oneOf", ":C owl:oneOf", ":x a :D .", ":x a :C", false),
        (
            "AllDifferent members",
            ":d owl:members",
            ":d a owl:AllDifferent . :x owl:sameAs :y .",
            ":x owl:sameAs :y",
            true,
        ),
        (
            "AllDifferent distinctMembers",
            ":d owl:distinctMembers",
            ":d a owl:AllDifferent . :x owl:sameAs :y .",
            ":x owl:sameAs :y",
            true,
        ),
        (
            "AllDisjointClasses",
            ":d owl:members",
            ":d a owl:AllDisjointClasses . :x a :C, :D .",
            ":x a :C, :D",
            true,
        ),
        (
            "AllDisjointProperties",
            ":d owl:members",
            ":d a owl:AllDisjointProperties . :x :p :y ; :q :y .",
            ":x :p :y ; :q :y",
            true,
        ),
    ];
    check_cells(|equality, mode, failures| {
        for (name, axiom, facts, pattern, expected) in cases {
            for (head, alias) in [("rdf:nil", ""), (":l", ":l owl:sameAs rdf:nil .")] {
                let data = format!("{axiom} {head} . {alias} {facts}");
                let lists = format!("{{ {axiom} ?list }} UNION {{ :l owl:sameAs ?list }}");
                for rematerialise in [false, true] {
                    let path = if rematerialise { "rebuild" } else { "commit" };
                    let label = format!("{path}, {mode:?}, {equality}, {name} with {head}");
                    cell(failures, &label, || {
                        let store = StoreService::new(config(equality, in_memory_store_config()))
                            .expect("store");
                        let writer = pipeline(store, mode);
                        let store = writer.store();
                        if rematerialise {
                            load_past_the_pipeline(store, &format!("{PREFIXES}{data}"));
                        } else {
                            insert(&writer, &data).expect("commit list");
                        }
                        assert_list_input(store, &data, &lists, 1 + u64::from(!alias.is_empty()));
                        if rematerialise {
                            rebuild(store, mode).expect("rematerialise");
                        }
                        assert_eq!(ask(store, pattern, None), expected, "{pattern}");
                        assert_eq!(store.consistency(), ConsistencyStatus::Consistent);
                    });
                }
            }
        }
    });
}

/// The reasons in a read of `:x :p ?o` that name a key without a property, and the read's word.
fn told_of_a_key(store: &StoreService, scope: ReadScope) -> (Vec<String>, String) {
    let query = format!("{PREFIXES}SELECT ?o {{ :x :p ?o }}");
    let result = store.execute_query(&SparqlQueryRequest::new(query, scope));
    let status = result.expect("read").completeness.expect("a status");
    let texts = status.reasons.iter().map(|r| r.text.clone());
    let named = texts.filter(|t| t.contains("a key without a property"));
    (named.collect(), status.as_str().to_owned())
}

/// Spec: a key has at least one property (OWL 2 Structural Specification §9.5). An answer over
/// the plain `owl2-rl` closure says once that the data holds one without, naming its class: by
/// a commit and after a rebuild, the list written as `rdf:nil` or equal to it. With the OWL 2
/// QL rewriting on, whose report names what OWL 2 leaves out, no answer is `complete`, and the
/// key written as `rdf:nil` is named once too. A key with a property isn't named; neither is
/// any under `rdfs`, or under `owl2-ql` with the rewriting off, whose rules read no keys.
#[test]
fn an_answer_over_the_owl2_rl_closure_names_a_key_without_a_property() {
    use QlRewritingMode::{Off, On};
    let (rl, nil) = (ReasoningMode::Owl2Rl, ":C owl:hasKey rdf:nil .");
    let equal = ":C owl:hasKey :l . :l owl:sameAs rdf:nil .";
    let mut cases = vec![
        ("representatives", ReasoningMode::Owl2Ql, Off, nil, 0),
        ("representatives", ReasoningMode::Rdfs, Off, nil, 0),
    ];
    for equality in ["representatives", "replicate", "compact"] {
        cases.extend([
            (equality, rl, Off, nil, 1),
            (equality, rl, Off, equal, 1),
            (equality, rl, Off, ":C owl:hasKey ( :k ) .", 0),
            (equality, rl, On, nil, 1),
            (equality, rl, On, equal, 0),
        ]);
    }
    let mut wrong = Vec::new();
    for (equality, mode, ql_rewriting, key, times) in cases {
        for rebuilt in [false, true] {
            let store = StoreService::new(StoreConfig {
                ql_rewriting,
                ..config(equality, in_memory_store_config())
            });
            let writer = pipeline(store.expect("store"), mode);
            let data = format!("{key} :x a :C ; :p :v .");
            if rebuilt {
                load_past_the_pipeline(writer.store(), &format!("{PREFIXES}{data}"));
                rebuild(writer.store(), mode).expect("rebuilt");
            } else {
                insert(&writer, &data).expect("committed");
            }
            let (named, word) = told_of_a_key(writer.store(), ReadScope::All);
            let class = "a key without a property: <http://example.com/C>";
            if named.len() != times
                || named.iter().any(|t| !t.contains(class))
                || (mode == rl && !key.contains(":k") && word == "complete")
            {
                wrong.push(format!(
                    "{equality}, {mode:?}, {ql_rewriting:?}, {key} rebuilt {rebuilt}: {named:?}, \
                     {word}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec (docs/spec/reasoning-semantics.md, "Graph scope"): what a reader of some graphs is told
/// depends on the graphs they read alone, whether they see every inference or those their
/// graphs support. They are told of a key a graph they read states with `rdf:nil`; of several,
/// the class whose name sorts first, whatever the store met first. A list equal to `rdf:nil`
/// is told to a reader of every graph alone: the equality may stand in a graph they can't
/// read. By support such a list is one the rules can't build ("List limits" there), and the
/// read is told `not-certified`, without reasons.
#[test]
fn a_reader_of_some_graphs_is_told_of_the_keys_their_graphs_state() {
    let two = "GRAPH :open { :A owl:hasKey rdf:nil . :B owl:hasKey rdf:nil }";
    let (a, c) = ("<http://example.com/A>", "<http://example.com/C>");
    let unnamed = "an unnamed class";
    // The commits, the class named to a reader of every graph, and to one of some graphs.
    let cases: [(&[&str], &str, Option<&str>); 8] = [
        (&["GRAPH :open { :C owl:hasKey rdf:nil }"], c, Some(c)),
        (&["GRAPH :hidden { :C owl:hasKey rdf:nil }"], c, None),
        (
            &["GRAPH :open { :C owl:hasKey :l . :l owl:sameAs rdf:nil }"],
            c,
            None,
        ),
        (
            &["GRAPH :open { :C owl:hasKey :l } GRAPH :hidden { :l owl:sameAs rdf:nil }"],
            c,
            None,
        ),
        (&[two], a, Some(a)),
        (&["GRAPH :hidden { :B :seen :g }", two], a, Some(a)),
        (
            &["GRAPH :hidden { :A owl:hasKey rdf:nil } GRAPH :open { :B owl:hasKey rdf:nil }"],
            a,
            Some("<http://example.com/B>"),
        ),
        (
            &["GRAPH :open { [] owl:hasKey rdf:nil }"],
            unnamed,
            Some(unnamed),
        ),
    ];
    let mut wrong = Vec::new();
    for (commits, every, some) in cases {
        let store = StoreService::new(in_memory_store_config()).expect("store");
        let writer = pipeline(store, ReasoningMode::Owl2Rl);
        for data in commits.iter().chain(&[":x a :C ; :p :v ."]) {
            insert(&writer, data).expect("committed");
        }
        let reader = |inferred_by_support| {
            ReadScope::Graphs(Arc::new(GraphAccess {
                patterns: GraphPatterns {
                    graphs: vec!["http://example.com/open".to_owned()],
                    default_graph: true,
                    ..GraphPatterns::default()
                },
                inferred: true,
                inferred_by_support,
                ..GraphAccess::default()
            }))
        };
        let by_support = match commits.iter().any(|data| data.contains(":l")) {
            true => "not-certified",
            false => "sound-only",
        };
        for (scope, class, told) in [
            (ReadScope::All, Some(every), "sound-only"),
            (reader(false), some, "sound-only"),
            (reader(true), some, by_support),
        ] {
            let text = |class| {
                format!("the data holds a key without a property: {class}; OWL 2 has no such key")
            };
            let (named, word) = told_of_a_key(writer.store(), scope.clone());
            if named != Vec::from_iter(class.map(text)) || word != told {
                wrong.push(format!("{commits:?}, {scope:?}: {word} {named:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Spec: an answer tells of the key the data holds when it is asked: after a commit that adds
/// one, one whose class sorts first, or takes them away, and after a rebuild under `owl2-rl` of
/// data the rules hadn't read. Each status is read twice, as the second may be kept.
#[test]
fn the_next_answer_names_the_key_the_data_holds_then() {
    let mode = ReasoningMode::Owl2Rl;
    let store = StoreService::new(in_memory_store_config()).expect("store");
    let writer = pipeline(store, mode);
    insert(&writer, ":x a :C ; :p :v .").expect("committed");
    let mut wrong = Vec::new();
    let mut check = |after: &str, class: Option<&str>| {
        for read in ["first", "second"] {
            let (named, _) = told_of_a_key(writer.store(), ReadScope::All);
            let class = class.map(|c| format!("property: <http://example.com/{c}>;"));
            if named.len() != class.iter().len()
                || !named.iter().zip(&class).all(|(n, c)| n.contains(c))
            {
                wrong.push(format!("{after}, {read} read: {named:?}"));
            }
        }
    };
    check("no key", None);
    for (change, class) in [
        ("INSERT DATA { :C owl:hasKey rdf:nil }", Some("C")),
        ("INSERT DATA { :A owl:hasKey rdf:nil }", Some("A")),
        ("DELETE DATA { :A owl:hasKey rdf:nil }", Some("C")),
        ("DELETE DATA { :C owl:hasKey rdf:nil }", None),
    ] {
        update(&writer, change).expect("committed");
        check(change, class);
    }
    load_past_the_pipeline(
        writer.store(),
        &format!("{PREFIXES} :B owl:hasKey rdf:nil ."),
    );
    rebuild(writer.store(), mode).expect("rebuilt");
    check("a load and a rebuild", Some("B"));
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// What a short list's question is, under `owl2-dl` by the OWL 2 Mapping to RDF, under
/// `owl2-rl` by its partial rules.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Expect {
    /// It holds.
    Holds,
    /// The data is inconsistent: a commit is refused, a rebuild reports it.
    Inconsistent,
    /// The data's meaning entails it: the read gives it, or is not told complete.
    Follows,
    /// It is not derived, and the read is not told complete: the meaning is left open.
    NotTold,
}

/// Spec: OWL 2 Mapping to RDF, Section 3.2.4 Table 15 and Section 3.2.5 Table 18, the rows
/// for OWL 1 DL compatibility: for a class `:C`, `owl:intersectionOf T(SEQ)` gives
/// `EquivalentClasses(:C owl:Thing)`, `owl:unionOf T(SEQ)` and `owl:oneOf T(SEQ)` give
/// `EquivalentClasses(:C owl:Nothing)`, and `owl:intersectionOf T(SEQ y)` and
/// `owl:unionOf T(SEQ y)` give `EquivalentClasses(:C y)`. So under `owl2-dl` `:x a :C`
/// follows from `owl:Thing` and from `:x a :D` with a one-member list `( :D )`, and an
/// instance of an empty union or enumeration is a contradiction, from which
/// `:x a owl:Nothing` follows; the same holds where the empty intersection is a filler
/// (`∃:p.owl:Thing ⊑ :C`, or `≤ 0 :p.owl:Thing`, which `:x :p :y` breaks). A list reached
/// through `owl:sameAs` is no list the mapping reads, so nothing about it is certain. Under
/// `owl2-rl` the rules of OWL 2 Profiles §4.3 table 6 (cls-int1, cls-uni) give `:x a :C`
/// for one member and nothing for none; they are sound and incomplete, and so is the OWL 2
/// QL rewriting over their closure, so where the data means more, a read that doesn't
/// give it must not be told complete.
#[test]
fn short_lists_mean_what_the_mapping_says() {
    use Expect::*;
    let declared = ":C a owl:Class . :D a owl:Class .";
    // (name, data, list statements, the question, under owl2-dl, under owl2-rl)
    let cases: [(&str, &str, u64, &str, Expect, Expect); 10] = [
        (
            "empty intersection",
            ":C owl:intersectionOf rdf:nil . :x a :D .",
            1,
            ":x a :C",
            Holds,
            Follows,
        ),
        (
            "empty union",
            ":C owl:unionOf rdf:nil . :x a :C .",
            1,
            ":x a :D",
            Inconsistent,
            Follows,
        ),
        (
            "empty enumeration",
            ":C owl:oneOf rdf:nil . :x a :C .",
            1,
            ":x a :D",
            Inconsistent,
            Follows,
        ),
        (
            "one-member intersection",
            ":C owl:intersectionOf ( :D ) . :x a :D .",
            1,
            ":x a :C",
            Holds,
            Holds,
        ),
        (
            "one-member union",
            ":C owl:unionOf ( :D ) . :x a :D .",
            1,
            ":x a :C",
            Holds,
            Holds,
        ),
        // The other direction: the rules (cls-uni) give a union's members' instances only.
        (
            "one-member union, its member",
            ":C owl:unionOf ( :D ) . :x a :C .",
            1,
            ":x a :D",
            Holds,
            Follows,
        ),
        (
            "empty intersection through an alias",
            ":C owl:intersectionOf :l . :l owl:sameAs rdf:nil . :x a :D .",
            2,
            ":x a :C",
            NotTold,
            NotTold,
        ),
        // Inside another expression: `∃:p.⊤ ⊑ :C`, and `≤ 0 :p.⊤`, which `:x :p :y` breaks.
        (
            "empty intersection as a filler",
            "[ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom \
             [ a owl:Class ; owl:intersectionOf rdf:nil ] ] \
             <http://www.w3.org/2000/01/rdf-schema#subClassOf> :C . :x :p :y .",
            1,
            ":x a :C",
            Holds,
            Follows,
        ),
        (
            "empty intersection as a qualified maximum's class",
            ":x a [ a owl:Restriction ; owl:onProperty :p ; owl:maxQualifiedCardinality \
             \"0\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> ; owl:onClass \
             [ a owl:Class ; owl:intersectionOf rdf:nil ] ] ; :p :y .",
            1,
            ":x a :D",
            Inconsistent,
            Follows,
        ),
        // `≤ 1 :p.⊤`: the two successors are one.
        (
            "empty intersection as a qualified maximum of one's class",
            ":x a [ a owl:Restriction ; owl:onProperty :p ; owl:maxQualifiedCardinality \
             \"1\"^^<http://www.w3.org/2001/XMLSchema#nonNegativeInteger> ; owl:onClass \
             [ a owl:Class ; owl:intersectionOf rdf:nil ] ] ; :p :y, :z . :y a :D .",
            1,
            ":z a :D",
            Holds,
            Follows,
        ),
    ];
    let lists = "VALUES ?p { owl:intersectionOf owl:unionOf owl:oneOf owl:sameAs } ?s ?p ?o";
    check_cells(|equality, mode, failures| {
        for (name, list, count, question, dl, rl) in cases {
            let expect = if mode == ReasoningMode::Owl2Dl {
                dl
            } else {
                rl
            };
            let data = format!("{declared} {list}");
            // Under owl2-rl, also with the OWL 2 QL rewriting over its closure.
            let rewritings: &[bool] = if mode == ReasoningMode::Owl2Rl {
                &[false, true]
            } else {
                &[false]
            };
            for (rebuilt, &ql) in [false, true]
                .into_iter()
                .flat_map(|r| rewritings.iter().map(move |q| (r, q)))
            {
                let path = if rebuilt { "rebuild" } else { "commit" };
                let label = format!("{path}, {mode:?}, {equality}, ql {ql}, {name}");
                cell(failures, &label, || {
                    let ql_rewriting = if ql {
                        QlRewritingMode::On
                    } else {
                        QlRewritingMode::Auto
                    };
                    let store = StoreService::new(StoreConfig {
                        ql_rewriting,
                        ..config(equality, in_memory_store_config())
                    })
                    .expect("store");
                    let outcome = if rebuilt {
                        let off = pipeline(store.clone(), ReasoningMode::Disabled);
                        insert(&off, &data).expect("written with reasoning off");
                        let _on = pipeline(store.clone(), mode);
                        assert_list_input(&store, &data, lists, count);
                        rebuild(&store, mode)
                            .map(|_| ())
                            .map_err(|e| format!("{e:?}"))
                    } else {
                        let writer = pipeline(store.clone(), mode);
                        let outcome = insert(&writer, &data).map(|_| ());
                        if outcome.is_ok() {
                            assert_list_input(&store, &data, lists, count);
                        }
                        outcome.map_err(|e| format!("{e:?}"))
                    };
                    if expect == Inconsistent && !rebuilt {
                        assert!(
                            outcome.as_ref().is_err_and(|e| e.contains("Inconsistent")),
                            "{outcome:?}"
                        );
                        return;
                    }
                    outcome.expect("applied");
                    let request =
                        SparqlQueryRequest::all(format!("{PREFIXES}ASK {{ {question} }}"));
                    let result = store.execute_query(&request).expect("query");
                    let holds =
                        serde_json::from_slice::<Value>(&result.payload).expect("JSON")["boolean"]
                            .as_bool()
                            .expect("ASK");
                    let complete = result.completeness.as_ref().is_some_and(|c| c.complete);
                    match expect {
                        Holds => assert!(holds, "told {:?}", result.completeness),
                        // A rebuild of contradictory data: after a read, a verdict says so.
                        Inconsistent => {
                            let verdict = store.dl().status().map(|s| s.consistency.verdict);
                            let said = matches!(
                                store.consistency(),
                                ConsistencyStatus::Inconsistent { .. }
                            ) || verdict
                                .as_ref()
                                .is_some_and(|v| v.as_str() == "inconsistent");
                            assert!(
                                said,
                                "{:?}, {verdict:?}, {holds}, told {:?}",
                                store.consistency(),
                                result.completeness
                            );
                        }
                        Follows => assert!(
                            holds || !complete,
                            "{holds}, told {:?}",
                            result.completeness
                        ),
                        NotTold => assert!(
                            !holds && !complete,
                            "{holds}, told {:?}",
                            result.completeness
                        ),
                    }
                });
            }
        }
    });
}

/// Spec: as for [`short_lists_mean_what_the_mapping_says`], an empty intersection is
/// `owl:Thing` (OWL 2 Mapping to RDF, Tables 15 and 18), so `:x a :C` follows from
/// `:C owl:intersectionOf rdf:nil`, and from `∃:p.owl:Thing ⊑ :C` with `:x :p :y`. Under
/// `owl2-ql` the closure's rules name `owl:Thing` itself (OWL 2 Profiles §4.3 table 6,
/// cls-svf2) and the OWL 2 QL rewriting reads over it: a read that doesn't give it must not
/// be told complete.
#[test]
fn under_owl2_ql_an_empty_intersection_is_not_told_complete() {
    let declared = ":C a owl:Class . :D a owl:Class .";
    let cases = [
        (
            "empty intersection",
            ":C owl:intersectionOf rdf:nil . :x a :D .",
        ),
        (
            "empty intersection as a filler",
            "[ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom \
             [ a owl:Class ; owl:intersectionOf rdf:nil ] ] \
             <http://www.w3.org/2000/01/rdf-schema#subClassOf> :C . :x :p :y .",
        ),
    ];
    let mode = ReasoningMode::Owl2Ql;
    let mut failures = Vec::new();
    for equality in ["representatives", "replicate", "compact"] {
        for (name, list) in cases {
            let data = format!("{declared} {list}");
            for rebuilt in [false, true] {
                let path = if rebuilt { "rebuild" } else { "commit" };
                cell(
                    &mut failures,
                    &format!("{path}, {equality}, {name}"),
                    || {
                        let store = StoreService::new(config(equality, in_memory_store_config()))
                            .expect("store");
                        if rebuilt {
                            insert(&pipeline(store.clone(), ReasoningMode::Disabled), &data)
                                .expect("written with reasoning off");
                            let _on = pipeline(store.clone(), mode);
                            rebuild(&store, mode).expect("rebuilt");
                        } else {
                            insert(&pipeline(store.clone(), mode), &data).expect("applied");
                        }
                        assert_list_input(&store, &data, "?s owl:intersectionOf ?o", 1);
                        let request =
                            SparqlQueryRequest::all(format!("{PREFIXES}ASK {{ :x a :C }}"));
                        let result = store.execute_query(&request).expect("query");
                        let holds = serde_json::from_slice::<Value>(&result.payload).expect("JSON")
                            ["boolean"]
                            .as_bool()
                            .expect("ASK");
                        let complete = result.completeness.as_ref().is_some_and(|c| c.complete);
                        assert!(holds || !complete, "told {:?}", result.completeness);
                    },
                );
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
