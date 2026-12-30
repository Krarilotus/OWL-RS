//! An update of several operations under rules. SPARQL 1.1 Update (section 3): each operation of a
//! request is applied to the state the ones before it left. Under an entailment regime that state
//! holds what follows from it, and nothing that no longer does. So a request leaves the store that
//! its operations leave when they are sent one by one, each as a request of its own.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_store::{
    MutationCommand, MutationError, MutationPipeline, SparqlQueryRequest, SparqlUpdateRequest,
    StatementOp, StatementsRequest, StoreConfig, StoreService,
};

const HEAD: &str = "PREFIX : <http://e/> PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
    PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";
const MODES: [ReasoningMode; 4] = [
    ReasoningMode::Rdfs,
    ReasoningMode::Owl2Ql,
    ReasoningMode::Owl2Rl,
    ReasoningMode::Owl2Dl,
];

/// Forty things with a second name each, more than any request here changes, stated before the
/// rest: which terms of a change are equal to others is then asked for each, not read at once.
fn other_equal_names() -> String {
    (0..40)
        .map(|i| format!(":one{i} owl:sameAs :two{i} . "))
        .collect()
}

fn pipeline(config: StoreConfig, mode: ReasoningMode) -> MutationPipeline {
    MutationPipeline::new(
        Arc::new(StoreService::new(config).unwrap()),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(mode))),
    )
}

fn open(mode: ReasoningMode, compact: bool, setup: &str) -> MutationPipeline {
    let config = StoreConfig {
        equality_by_representatives: compact,
        equality_compact: compact,
        ..StoreConfig::in_memory()
    };
    let pipeline = pipeline(config, mode);
    if !setup.is_empty() {
        update(&pipeline, &format!("INSERT DATA {{ {setup} }}")).unwrap();
    }
    pipeline
}

fn update(pipeline: &MutationPipeline, text: &str) -> Result<u64, MutationError> {
    (pipeline.execute_update_str(&format!("{HEAD}{text}"))).map(|report| report.revision)
}

/// Every statement, the inferred ones included, as sorted rows of the store's JSON results.
fn statements(pipeline: &MutationPipeline) -> Vec<String> {
    let query = SparqlQueryRequest::all(
        "SELECT ?s ?p ?o ?g { { ?s ?p ?o } UNION { GRAPH ?g { ?s ?p ?o } } }",
    );
    let answer = pipeline.store().execute_query(&query).unwrap();
    let text = String::from_utf8(answer.payload.to_vec()).unwrap();
    let mut rows: Vec<String> = text
        .split("},{\"s\"")
        .map(|row| row.trim_end_matches(['}', ']', '\n']).to_owned())
        .collect();
    let first = rows[0].find("\"s\":").map_or(0, |at| at + 3);
    rows[0].drain(..first);
    rows.sort();
    rows
}

/// The statements, and those after one more write: it works from what the request left behind for
/// it beside them.
fn statements_now_and_after(pipeline: &MutationPipeline) -> Vec<String> {
    let mut rows = statements(pipeline);
    let next = "INSERT DATA { :i1 a :C1 ; :p1 :i2 . :b :wrote :w } ; DELETE DATA { :i2 a :C2 }";
    rows.push(format!(
        "the next write is taken: {}",
        update(pipeline, next).is_ok()
    ));
    rows.extend(statements(pipeline));
    rows
}

/// The store that `steps` leave in one request, or its refusal; and one by one, `None` where one
/// of them is refused alone.
fn both(
    (mode, compact, setup): (ReasoningMode, bool, &str),
    steps: &[String],
) -> (Result<Vec<String>, String>, Option<Vec<String>>) {
    let one = open(mode, compact, setup);
    let whole = update(&one, &steps.join(" ;\n"));
    let whole = whole
        .map(|_| statements_now_and_after(&one))
        .map_err(|error| error.to_string());
    let each = open(mode, compact, setup);
    let taken = steps.iter().all(|step| update(&each, step).is_ok());
    (whole, taken.then(|| statements_now_and_after(&each)))
}

/// Each case: what the store holds, the steps, and under which rules a flag is set at the end
/// (`R`: RDFS and OWL 2 QL, `O`: OWL 2 RL and DL), worked out by hand.
#[test]
fn a_where_reads_what_follows_from_the_operations_before_it() {
    let flag = "INSERT { :s :flag :yes } WHERE";
    let cases: [(&str, &str, Vec<String>, &str); 25] = [
        (
            "a fact of an axiom that an earlier clause was told of",
            ":c :wrote :w",
            vec![
                "INSERT DATA { :wrote rdfs:domain :Doc }".into(),
                "INSERT { :s :one :yes } WHERE { :c a :Doc }".into(),
                "INSERT DATA { :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "RO",
        ),
        (
            "inferred, then stated in a named graph alone",
            ":wrote rdfs:domain :Doc . :a :wrote :w",
            vec![
                "INSERT DATA { GRAPH :g { :a a :Doc } }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "",
        ),
        (
            "stated in a named graph after a run",
            ":wrote rdfs:domain :Doc . :a :wrote :w . :p rdfs:subPropertyOf :q",
            vec![
                "INSERT DATA { :x :p :y }".into(),
                format!("{flag} {{ :x :q :y }}"),
                "INSERT DATA { GRAPH :g { :a a :Doc } }".into(),
            ],
            "RO",
        ),
        (
            "a path of no step, over a node that only an inference held",
            ":wrote rdfs:domain :Doc . :a :wrote :w . :s :p :s",
            vec![
                "DELETE DATA { :a :wrote :w }".into(),
                format!("{flag} {{ ?x :p* ?y FILTER(?x = :a) }}"),
            ],
            "",
        ),
        (
            "inferred, then stated beside a new one, then both taken back",
            ":wrote rdfs:domain :Doc",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                "INSERT { :s :one :yes } WHERE { :a a :Doc }".into(),
                "INSERT DATA { :a a :Doc . :b :wrote :w }".into(),
                "INSERT { ?x :two :yes } WHERE { ?x a :Doc }".into(),
                "DELETE DATA { :a a :Doc . :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "",
        ),
        (
            "inferred in the store, then stated beside a new one, then both taken back",
            ":wrote rdfs:domain :Doc . :a :wrote :w",
            vec![
                "INSERT DATA { :a a :Doc . :b :wrote :w }".into(),
                "INSERT { ?x :one :yes } WHERE { ?x a :Doc }".into(),
                "DELETE DATA { :a a :Doc . :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "",
        ),
        (
            "through a transitive property",
            ":p a owl:TransitiveProperty . :a :p :b",
            vec![
                "INSERT DATA { :b :p :c }".into(),
                format!("{flag} {{ :a :p :c }}"),
            ],
            "O",
        ),
        (
            "its ground was deleted",
            ":wrote rdfs:domain :Doc . :a :wrote :w",
            vec![
                "DELETE DATA { :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "",
        ),
        (
            "its ground is new",
            ":wrote rdfs:domain :Doc",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "RO",
        ),
        (
            "the axiom is new",
            ":a :wrote :w",
            vec![
                "INSERT DATA { :wrote rdfs:domain :Doc }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "RO",
        ),
        (
            "there and gone again",
            ":wrote rdfs:domain :Doc",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                "INSERT { :s :one :yes } WHERE { :a a :Doc }".into(),
                "DELETE DATA { :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "",
        ),
        (
            "stated and inferred, the statement taken back",
            ":wrote rdfs:domain :Doc . :a :wrote :w ; a :Doc",
            vec![
                "DELETE DATA { :a a :Doc }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "RO",
        ),
        (
            "inferred, then stated, then both taken back",
            ":wrote rdfs:domain :Doc",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                "INSERT { :s :one :yes } WHERE { :a a :Doc }".into(),
                "INSERT DATA { :a a :Doc }".into(),
                "INSERT { :s :two :yes } WHERE { :a a :Doc }".into(),
                "DELETE DATA { :a a :Doc . :a :wrote :w }".into(),
                format!("{flag} {{ :a a :Doc }}"),
            ],
            "",
        ),
        (
            "the store's first equality",
            ":a :p :b",
            vec![
                "INSERT DATA { :a owl:sameAs :c }".into(),
                format!("{flag} {{ :c :p :b }}"),
            ],
            "O",
        ),
        (
            "an equality taken apart",
            ":a owl:sameAs :c . :a :p :b",
            vec![
                "DELETE DATA { :a owl:sameAs :c }".into(),
                format!("{flag} {{ :c :p :b }}"),
            ],
            "",
        ),
        (
            "a fact of a term with an equal one",
            ":a owl:sameAs :c",
            vec![
                "INSERT DATA { :a :p :b }".into(),
                format!("{flag} {{ :c :p :b }}"),
            ],
            "O",
        ),
        (
            "the same among more facts than the store has equal names",
            ":a owl:sameAs :c",
            vec![
                "INSERT DATA { :a :p :b . :d :r 1, 2, 3, 4, 5, 6, 7, 8, 9 }".into(),
                format!("{flag} {{ :c :p :b }}"),
            ],
            "O",
        ),
        (
            "a fact whose object has an equal one",
            ":b owl:sameAs :c",
            vec![
                "INSERT DATA { :a :p :b }".into(),
                format!("{flag} {{ :a :p :c }}"),
            ],
            "O",
        ),
        (
            "a functional property makes equal",
            ":f a owl:FunctionalProperty . :a :f :b . :b :age 1",
            vec![
                "INSERT DATA { :a :f :c }".into(),
                format!("{flag} {{ :c :age 1 }}"),
            ],
            "O",
        ),
        (
            "through EXISTS and a path",
            ":wrote rdfs:domain :Doc . :p rdfs:subPropertyOf :q",
            vec![
                "INSERT DATA { :a :wrote :w ; :age 3 . :x :p :a }".into(),
                format!("{flag} {{ ?x :q/:age 3 FILTER EXISTS {{ :a a :Doc }} }}"),
            ],
            "RO",
        ),
        (
            "any predicate",
            ":p rdfs:subPropertyOf :q",
            vec![
                "INSERT DATA { :a :p :b }".into(),
                format!("{flag} {{ :a ?p :b FILTER(?p = :q) }}"),
            ],
            "RO",
        ),
        (
            "not inferred, and asked whether it is absent",
            ":wrote rdfs:domain :Doc . :a :wrote :w",
            vec![
                "DELETE DATA { :a :wrote :w }".into(),
                format!("{flag} {{ FILTER NOT EXISTS {{ :a a :Doc }} }}"),
            ],
            "RO",
        ),
        (
            "in a named graph, where nothing is inferred",
            ":wrote rdfs:domain :Doc . GRAPH :g { :a :age 3 }",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                format!("{flag} {{ GRAPH :g {{ :a a :Doc }} }}"),
            ],
            "",
        ),
        (
            "in the default graph, under another store's name for it",
            ":wrote rdfs:domain :Doc . GRAPH :g { :a :age 3 }",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                format!(
                    "{flag} {{ GRAPH :g {{ :a :age 3 \
                     GRAPH <urn:x-arq:DefaultGraph> {{ :a a :Doc }} }} }}"
                ),
            ],
            "RO",
        ),
        (
            "in the default graph, by a variable for that name",
            ":wrote rdfs:domain :Doc",
            vec![
                "INSERT DATA { :a :wrote :w }".into(),
                format!(
                    "{flag} {{ VALUES ?g {{ <urn:x-arq:DefaultGraph> }} \
                     LATERAL {{ GRAPH ?g {{ :a a :Doc }} }} }}"
                ),
            ],
            "RO",
        ),
    ];
    let others = other_equal_names();
    for (mode, others) in (MODES.iter()).flat_map(|&mode| [(mode, ""), (mode, others.as_str())]) {
        for compact in [false, true] {
            for (name, setup, steps, under) in &cases {
                let setup = &format!("{others}{setup}");
                let rules = match mode {
                    ReasoningMode::Rdfs | ReasoningMode::Owl2Ql => 'R',
                    _ => 'O',
                };
                let (whole, apart) = both((mode, compact, setup), steps);
                let whole = whole.unwrap();
                let flagged = whole.iter().any(|row| row.contains("http://e/flag"));
                assert_eq!(
                    flagged,
                    under.contains(rules),
                    "{name}, {mode:?}, compact {compact}"
                );
                assert_eq!(Some(whole), apart, "{name}, {mode:?}, compact {compact}");
            }
        }
    }
}

/// Only the state a request ends in is judged: a contradiction between two operations is no
/// refusal, one at the end is, and then nothing of the request stays.
#[test]
fn a_request_is_judged_by_the_state_it_ends_in() {
    let steps = [
        "INSERT DATA { :x a :A , :B }",
        "INSERT { ?x :flag :yes } WHERE { ?x a :C }",
        "DELETE DATA { :x a :B }",
    ];
    let values = ":v1 a owl:DatatypeProperty . :v2 a owl:DatatypeProperty . ";
    // More than the pairwise rules are written out for.
    let many = |write: &dyn Fn(usize) -> String| (1..130).map(write).collect::<String>();
    let declared = many(&|i| format!(":v{i} a owl:DatatypeProperty . "));
    let members = many(&|i| format!(":v{i} "));
    // What may not hold together, and what the last operation says that breaks it.
    let clashes = [
        (":A owl:disjointWith :B".to_owned(), ":y a :B"),
        (
            format!("{values} :v1 owl:propertyDisjointWith :v2"),
            ":y :v1 1 ; :v2 01",
        ),
        (
            format!("{values} [] a owl:AllDisjointProperties ; owl:members (:v1 :v2)"),
            ":y :v1 1 ; :v2 01",
        ),
        (
            format!("{declared} [] a owl:AllDisjointProperties ; owl:members ({members})"),
            ":y :v1 1 ; :v2 01",
        ),
        (":v1 rdfs:range xsd:integer".to_owned(), ":y :v1 \"one\""),
    ];
    for mode in [ReasoningMode::Owl2Rl, ReasoningMode::Owl2Dl] {
        for (axiom, last) in &clashes {
            let pipeline = open(mode, false, &format!(":A rdfs:subClassOf :C . {axiom}"));
            let before = statements(&pipeline);
            // The clause reads what the first operation moved; the clash comes after it.
            let request = format!(
                "INSERT DATA {{ :y a :A }} ; INSERT {{ ?x :flag :yes }} WHERE {{ ?x a :C }} ; \
                 INSERT DATA {{ {last} }}"
            );
            let refused = update(&pipeline, &request);
            let rejected = matches!(refused, Err(MutationError::Rejected(_)));
            assert!(rejected, "{mode:?}, {axiom}: {refused:?}");
            assert_eq!(statements(&pipeline), before, "{mode:?}, {axiom}");
        }
        let pipeline = open(mode, false, ":A rdfs:subClassOf :C ; owl:disjointWith :B");
        let before = statements(&pipeline);
        let refused = update(&pipeline, &steps[..2].join(" ; "));
        let rejected = matches!(refused, Err(MutationError::Rejected(_)));
        assert!(rejected, "{mode:?}: {refused:?}");
        assert_eq!(statements(&pipeline), before, "{mode:?}");
        update(&pipeline, &steps.join(" ; ")).unwrap();
    }
}

/// A user may write some of the rules of equality without the others: they are rules as any.
#[test]
fn a_request_reads_and_keeps_what_one_rule_of_equality_gives() {
    let rules = "@prefix owl: <http://www.w3.org/2002/07/owl#> .
        { ?x owl:sameAs ?y } => { ?y owl:sameAs ?x } .
        { ?x owl:sameAs <http://e/no> } => false .";
    let setup = "INSERT DATA { :p rdfs:subPropertyOf :q }";
    let read = "INSERT DATA { :x :p :y } ; INSERT { :s :one :yes } WHERE { :x :q :y }";
    let pipeline = crate::user_rules_tests::pipeline(ReasoningMode::Rdfs, rules);
    update(&pipeline, setup).unwrap();
    let request = format!(
        "{read} ; INSERT DATA {{ :a owl:sameAs :b }} ; \
         INSERT {{ :s :flag :yes }} WHERE {{ :b owl:sameAs :a }}"
    );
    update(&pipeline, &request).unwrap();
    let rows = statements(&pipeline);
    assert!(
        rows.iter().any(|row| row.contains("http://e/flag")),
        "{rows:#?}"
    );
    let refused = update(
        &pipeline,
        &format!("{read} ; INSERT DATA {{ :no owl:sameAs :c }}"),
    );
    assert!(
        matches!(refused, Err(MutationError::Rejected(_))),
        "{refused:?}"
    );
}

/// What a request leaves is what its net change leaves, whatever a clause within it had to be told:
/// also where an inference rests on a fact no store holds (here: that `1` is an integer), which can't
/// be derived again. So with a change taken back, a fact moved to another graph, and a second ground
/// that came and went.
#[test]
fn a_request_leaves_what_its_net_change_leaves() {
    let restriction = ":p rdfs:range xsd:integer . \
        :R owl:onProperty :p ; owl:someValuesFrom xsd:integer ; rdfs:subClassOf :C . :x :p 1";
    let clash = ":p rdfs:domain :C ; rdfs:range :A . :q rdfs:range :B . :A owl:disjointWith :B";
    let there_and_back = [
        (
            vec![restriction],
            "INSERT DATA { :x a :R }",
            "DELETE { :x a :R } WHERE { :x a :C }",
        ),
        // A clash the store holds unseen, through two commits.
        (
            vec![clash, ":x :p 1", ":x :q 1"],
            "DELETE DATA { :x :p 1 ; :q 1 }",
            "INSERT { :x :p 1 ; :q 1 } WHERE { FILTER NOT EXISTS { :x a :C } }",
        ),
    ];
    for (setup, there, back) in &there_and_back {
        for beside in ["", "INSERT DATA { :z :note 1 } ; "] {
            let pipeline = open(ReasoningMode::Owl2Rl, false, "");
            for facts in setup {
                update(&pipeline, &format!("INSERT DATA {{ {facts} }}")).unwrap();
            }
            let before = statements(&pipeline);
            assert!(
                before
                    .iter()
                    .any(|row| row.contains("http://e/C\"") && row.contains("e/x\""))
            );
            update(&pipeline, &format!("{beside}{there} ; {back}")).unwrap();
            let mut after = statements(&pipeline);
            after.retain(|row| !row.contains("http://e/note"));
            assert_eq!(after, before, "{beside}{there}");
        }
    }
    // The fact moves to `:g`; the intersection it is a premise of stays.
    let pipeline = open(ReasoningMode::Owl2Rl, false, "");
    let both = ":H owl:intersectionOf (:R :F) . :x a :F";
    update(
        &pipeline,
        &format!("INSERT DATA {{ {restriction} . {both} }}"),
    )
    .unwrap();
    let moved = "DELETE DATA { :x a :F } ; \
        INSERT { GRAPH :g { :x a :F } } WHERE { OPTIONAL { :x a :H } }";
    update(&pipeline, moved).unwrap();
    let rows = statements(&pipeline);
    for class in ["R", "H"] {
        let held =
            |row: &String| row.contains(&format!("http://e/{class}\"")) && row.contains("e/x\"");
        assert!(rows.iter().any(held), "{class}: {rows:#?}");
    }
    // `:x a :R` holds without the domain that came to say it too, and so the clash.
    let axioms = ":R owl:disjointWith :B . :q rdfs:domain :R";
    let pipeline = open(ReasoningMode::Owl2Rl, false, "");
    update(
        &pipeline,
        &format!("INSERT DATA {{ {restriction} . {axioms} }}"),
    )
    .unwrap();
    let clash = "INSERT DATA { :x :q :y } ; \
        DELETE { :q rdfs:domain :R } INSERT { :x a :B } WHERE { :x a :R }";
    let refused = update(&pipeline, clash);
    assert!(
        matches!(refused, Err(MutationError::Rejected(_))),
        "{refused:?}"
    );
}

/// A literal's class is a fact no store holds: one that an operation derives still clashes with what
/// a later one says, as when all are said at once.
#[test]
fn a_clash_through_a_literal_s_class_is_found_across_operations() {
    let setup = ":p rdfs:domain :C ; rdfs:range :A . :q rdfs:range :B . :A owl:disjointWith :B";
    for steps in [
        vec!["INSERT DATA { :x :p 1 ; :q 1 }"],
        vec![
            "INSERT DATA { :x :p 1 }",
            "INSERT { ?x :flag :yes } WHERE { ?x a :C }",
            "INSERT DATA { :x :q 1 }",
        ],
    ] {
        let pipeline = open(ReasoningMode::Owl2Rl, false, setup);
        let refused = update(&pipeline, &steps.join(" ; "));
        assert!(
            matches!(refused, Err(MutationError::Rejected(_))),
            "{steps:?}: {refused:?}"
        );
    }
}

/// A user's rule may name a class that is equal to another: what it gives belongs to both.
#[test]
fn a_where_reads_what_a_rule_gives_of_an_equal_class() {
    let rule = "{ ?x <http://e/p> ?y } => { ?x a <http://e/D> } .";
    for mode in [ReasoningMode::Owl2Rl, ReasoningMode::Owl2Dl] {
        let pipeline = crate::user_rules_tests::pipeline(mode, rule);
        update(&pipeline, "INSERT DATA { :D owl:sameAs :E }").unwrap();
        let request = "INSERT DATA { :a :p :b } ; INSERT { :s :flag :yes } WHERE { :a a :E }";
        update(&pipeline, request).unwrap();
        let rows = statements(&pipeline);
        assert!(
            rows.iter().any(|row| row.contains("http://e/flag")),
            "{mode:?}: {rows:#?}"
        );
    }
}

/// The record of a request's reasoning tells what it changed as a whole: the same as of its net
/// change, sent as statements alone.
#[test]
fn the_reasoning_of_a_request_is_told_as_that_of_its_net_change() {
    let cases = [
        (
            ":wrote rdfs:domain :Doc",
            "INSERT DATA { :a :wrote :w } ; INSERT { :s :one :yes } WHERE { :a a :Doc } ; \
             INSERT DATA { :a a :Doc }",
            "INSERT DATA { :a :wrote :w ; a :Doc . :s :one :yes }",
        ),
        (
            ":wrote rdfs:domain :Doc . :a :wrote :w",
            "INSERT DATA { :a a :Doc . :b :wrote :w } ; \
             INSERT { ?x :one :yes } WHERE { ?x a :Doc } ; DELETE DATA { :b :wrote :w }",
            "INSERT DATA { :a a :Doc . :a :one :yes . :b :one :yes }",
        ),
        (
            ":wrote rdfs:domain :Doc . :a :wrote :w",
            "INSERT DATA { :b :wrote :w } ; INSERT { :s :one :yes } WHERE { :b a :Doc } ; \
             DELETE DATA { :a :wrote :w } ; INSERT { :s :two :yes } WHERE { :a a :Doc }",
            "INSERT DATA { :b :wrote :w . :s :one :yes } ; DELETE DATA { :a :wrote :w }",
        ),
    ];
    for mode in MODES {
        for (setup, request, net) in cases {
            let told = [request, net].map(|text| {
                let pipeline = open(mode, false, setup);
                update(&pipeline, text).unwrap();
                let run = pipeline.last_reasoning_run().unwrap();
                (
                    run.inferred_triples,
                    run.inferred_inserted,
                    run.inferred_deleted,
                    run.consistency_violations,
                    run.diagnostics_total,
                )
            });
            assert_eq!(told[0], told[1], "{mode:?}: {request}");
        }
    }
}

/// A request whose operations take each other back publishes nothing, whatever a `WHERE` between
/// them had to be told.
#[test]
fn a_request_that_ends_where_it_began_publishes_nothing() {
    for mode in MODES {
        let pipeline = open(mode, false, ":wrote rdfs:domain :Doc");
        let (before, held) = (pipeline.store().current_revision(), statements(&pipeline));
        let there_and_back = "INSERT DATA { :a :wrote :w } ; \
            INSERT { ?x :flag :yes } WHERE { ?x a :Doc } ; \
            DELETE { ?x :flag ?y } WHERE { ?x a :Doc ; :flag ?y } ; DELETE DATA { :a :wrote :w }";
        assert_eq!(
            update(&pipeline, there_and_back).unwrap(),
            before,
            "{mode:?}"
        );
        assert_eq!(pipeline.store().current_revision(), before, "{mode:?}");
        assert_eq!(statements(&pipeline), held, "{mode:?}");
    }
}

/// The operations of a client's transaction are one request when it commits.
#[test]
fn a_transaction_s_operations_read_what_follows_from_the_ones_before() {
    for mode in MODES {
        let pipeline = open(mode, false, ":wrote rdfs:domain :Doc . :a :wrote :w");
        let ops = [
            "DELETE DATA { :a :wrote :w }",
            "INSERT { :s :flag :yes } WHERE { :a a :Doc }",
        ]
        .map(|text| StatementOp::Update(SparqlUpdateRequest::new(format!("{HEAD}{text}"))));
        let request = StatementsRequest::new(ops.to_vec());
        (pipeline.apply_as_owner(MutationCommand::Statements(request))).unwrap();
        let rows = statements(&pipeline);
        assert!(
            !rows.iter().any(|row| row.contains("http://e/flag")),
            "{mode:?}: {rows:?}"
        );
    }
}

/// What the runs between two operations copy and keep is charged to the request: under a limit of
/// any size it is either refused whole, leaving nothing, or done whole.
#[test]
fn a_request_past_its_memory_leaves_nothing() {
    let facts = |from: usize| -> String {
        (from..from + 600)
            .map(|i| format!(":i{i} :wrote :w . "))
            .collect()
    };
    let request = format!(
        "INSERT DATA {{ {} }} ; INSERT {{ ?x :one :yes }} WHERE {{ ?x a :Doc }} ; \
         INSERT DATA {{ {} }} ; INSERT {{ ?x :two :yes }} WHERE {{ ?x a :Doc }}",
        facts(0),
        facts(600)
    );
    let (mut refused, mut done, mut limit) = (0, 0, 96 << 10);
    while done < 2 {
        let config = StoreConfig {
            total_query_memory_bytes: limit,
            ..StoreConfig::in_memory()
        };
        let pipeline = pipeline(config, ReasoningMode::Rdfs);
        update(&pipeline, "INSERT DATA { :wrote rdfs:domain :Doc }").unwrap();
        let held = || {
            let store = pipeline.store();
            (store.current_revision(), store.stats().unwrap().quad_count)
        };
        let before = held();
        match update(&pipeline, &request) {
            Ok(_) => {
                done += 1;
                // Stated: 1,200 facts, 600 flags of the first clause, 1,200 of the second.
                assert_eq!(held().1, before.1 + 3_000, "limit {limit}");
            }
            Err(MutationError::Store { source, .. }) if source.is_memory_limit() => {
                refused += 1;
                assert_eq!(held(), before, "limit {limit}");
                update(&pipeline, "INSERT DATA { :a :wrote :w }").unwrap();
            }
            Err(other) => panic!("limit {limit}: {other}"),
        }
        limit += limit / 8;
    }
    assert!(refused > 0, "no limit was too small");
}

struct Draw(u64);

impl Draw {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn fact(&mut self, data_alone: bool) -> String {
        let (i, j, k) = (self.below(5), self.below(5), self.below(3));
        let (c, d, p, q) = (self.below(4), self.below(4), self.below(3), self.below(3));
        match self.below(if data_alone { 10 } else { 21 }) {
            0..=2 => format!(":i{k} a :C{c}"),
            3 | 4 => format!(":i{i} :p{p} :i{j}"),
            5 => format!(":i{i} :t{p} :i{j}"),
            6 => format!(":i{i} a :D{c}"),
            7 => format!(":i{k} :v{p} {j}"),
            8 => format!(":i{k} :v{p} \"{j}\""),
            9 => format!("GRAPH :g {{ :i{k} a :C{c} }}"),
            10 | 11 => format!(":C{c} rdfs:subClassOf :C{d}"),
            12 => format!(":p{p} rdfs:subPropertyOf :p{q}"),
            13 => format!(":p{p} rdfs:domain :C{c}"),
            14 => format!(":p{p} rdfs:range :C{c}"),
            15 => format!(":p{p} a owl:TransitiveProperty"),
            16 => format!(":p{p} a owl:FunctionalProperty"),
            17 => format!(":p{p} owl:inverseOf :p{q}"),
            18 => format!(":v{p} owl:propertyDisjointWith :v{q}"),
            19 => format!(":C{c} owl:disjointWith :D{d}"),
            _ => format!(":i{i} owl:sameAs :i{j}"),
        }
    }

    fn step(&mut self, n: usize, data_alone: bool) -> String {
        let (c, d, p) = (self.below(4), self.below(4), self.below(3));
        let (one, two) = (self.fact(data_alone), self.fact(data_alone));
        match self.below(11) {
            0..=2 => format!("INSERT DATA {{ {one} . {two} }}"),
            3 | 4 => format!("DELETE DATA {{ {one} . {two} }}"),
            5 => format!("INSERT {{ ?x :flag{n} :yes }} WHERE {{ ?x a :C{c} }}"),
            6 => format!(
                "DELETE {{ ?x :p{p} ?y }} INSERT {{ ?y a :C{c} }} \
                 WHERE {{ ?x :p{p} ?y . ?y a :C{d} }}"
            ),
            7 => format!("INSERT {{ ?x :to{n} ?y }} WHERE {{ ?x :t{p} ?y }}"),
            8 => format!("INSERT {{ ?x :in{n} ?y }} WHERE {{ GRAPH :g {{ ?x a ?y }} }}"),
            9 => format!("INSERT {{ ?x :any{n} ?y }} WHERE {{ GRAPH ?g {{ ?x ?p ?y }} }}"),
            _ => format!(
                "INSERT {{ ?x :to{n} ?y }} \
                 WHERE {{ ?x :p{p} ?y FILTER NOT EXISTS {{ ?y a :C{c} }} }}"
            ),
        }
    }
}

/// Random scripts leave what their steps leave one by one, wherever each step is taken alone.
/// Half of them change data alone, over a store without an equality or with one.
#[test]
fn seeded_a_request_leaves_what_its_steps_leave_one_by_one() {
    let scripts = if nrese_seed::is_given() { 60 } else { 10 };
    let (mut compared, base) = (0, nrese_seed::varied(2));
    for mode in MODES {
        for compact in [false, true] {
            for script in 1..=scripts {
                let mut draw = Draw(
                    base.wrapping_add(script)
                        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                        | 1,
                );
                let mut setup: Vec<String> = (0..12).map(|_| draw.fact(false)).collect();
                if script % 4 > 1 {
                    setup.retain(|fact| !fact.contains("sameAs") && !fact.contains("Functional"));
                }
                if script % 5 == 0 {
                    setup.insert(0, other_equal_names().trim_end_matches(" . ").to_owned());
                }
                setup.push(":i0 :t0 :i1".to_owned());
                let count = 2 + draw.below(if script % 3 == 0 { 14 } else { 5 }) as usize;
                let steps: Vec<String> =
                    (0..count).map(|n| draw.step(n, script % 2 == 0)).collect();
                // A store that starts in contradiction refuses its setup: another script.
                let setup = setup.join(" . ");
                let probe = open(mode, compact, "");
                if update(&probe, &format!("INSERT DATA {{ {setup} }}")).is_err() {
                    continue;
                }
                let (whole, apart) = both((mode, compact, &setup), &steps);
                if let Some(apart) = apart {
                    compared += 1;
                    assert_eq!(
                        whole,
                        Ok(apart),
                        "{mode:?}, compact {compact}: {setup}\n{steps:#?}"
                    );
                }
            }
        }
    }
    assert!(
        compared >= scripts,
        "too few scripts were compared: {compared}"
    );
}
