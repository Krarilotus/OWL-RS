//! Spec (SHACL 1.0 §2.1.3: a shape's focus nodes are a set; the store's commit gate; design
//! 9a §5, §6.3): a shapes change reports each introduced result once, however many targets
//! reach it, whether or not the shapes before it compiled, a fresh value included; a
//! refusal's count limit then shows distinct results. A focus-node failure is the same
//! failure on both sides when its shape, focus node and source constraint are: one both
//! sides gave is not the change's and refuses nothing, on a shapes change and on a data
//! change that evaluated it, and one from another source, or one more copy, refuses. A
//! graph-wide failure (an unsupported `sh:entailment`) still refuses. A shapes change that
//! ran to completion is `Checked`, whatever it found.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::{
    BulkLoadRequest, DEFAULT_SHAPES_GRAPH, GateSeverity, GraphTarget, MutationCommand,
    MutationError, MutationPipeline, MutationTicket, ReceiptKind, RejectKind, Requester, ShaclGate,
    SparqlUpdateRequest, StoreConfig, StoreService, UndecidedPolicy,
};

const ENFORCE: ShaclGate = ShaclGate::Enforce(GateSeverity::Violation);
const POLICIES: [UndecidedPolicy; 2] = [UndecidedPolicy::Mark, UndecidedPolicy::Refuse];
/// The failure `FAILING` and the checks like it report at ex:n5.
const AT_N5: &str = "a SPARQL constraint at focus node <urn:ex:n5>: the query reported ?failure";

const PREFIXES: &str = "PREFIX ex: <urn:ex:> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// Two node shapes whose targets both reach ex:n3, where ex:Q forbids any ex:p0; ex:n4 is
/// reached from ex:n0 alone.
const SHARED: &str = "ex:A sh:targetNode ex:n0 ; sh:property ex:R .
    ex:B sh:targetNode ex:n1 ; sh:property ex:R .
    ex:R sh:path ex:p1 ; sh:property ex:Q .
    ex:Q sh:path ex:p0 ; sh:maxCount 0 .";
const SHARED_DATA: &str = "ex:n0 ex:p1 ex:n3 , ex:n4 . ex:n1 ex:p1 ex:n3 .
    ex:n3 ex:p0 ex:v1 . ex:n4 ex:p0 ex:v2 .";
/// A property shape whose path is a literal: it doesn't compile.
const BROKEN: &str = "ex:Bad a sh:PropertyShape ; sh:path \"bad\" .";
/// A SPARQL constraint that reports a failure at ex:n5 on every validation.
const FAILING: &str = "ex:T sh:targetNode ex:n5 ; sh:sparql ex:Check .
    ex:Check sh:select '''SELECT $this ?failure WHERE { BIND(true AS ?failure) }''' .";
const ENTAILMENT: &str = "ex:graph sh:entailment <http://www.w3.org/ns/entailment/RDFS> .";

/// A store under an enforcing gate that lists at most two results, holding `shapes` and
/// `data` loaded in bulk (no gate checks a load).
fn store_with(
    dir: &tempfile::TempDir,
    shapes: &str,
    data: &str,
) -> (Arc<StoreService>, MutationPipeline) {
    store_under(dir, ENFORCE, UndecidedPolicy::Mark, shapes, data)
}

/// [`store_with`] under `gate` and `policy`: seeded with the gate off (a load with shapes
/// under `refuse` is refused), then reopened under them.
fn store_under(
    dir: &tempfile::TempDir,
    gate: ShaclGate,
    policy: UndecidedPolicy,
    shapes: &str,
    data: &str,
) -> (Arc<StoreService>, MutationPipeline) {
    let mut config = StoreConfig::on_disk(dir.path().join("store"));
    config.shacl_reject_results = Some(2);
    let seeding = StoreService::new(config.clone()).expect("seeding store");
    let file = dir.path().join("seed.trig");
    std::fs::write(
        &file,
        format!(
            "@prefix ex: <urn:ex:> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{DEFAULT_SHAPES_GRAPH}> {{ {shapes} }}\n{data}"
        ),
    )
    .expect("seed file");
    seeding
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(crate::InvalidStatements::Strict),
        })
        .expect("seed load");
    drop(seeding);
    config.shacl_gate = gate;
    config.gates_undecided = policy;
    let store = Arc::new(StoreService::new(config).expect("store"));
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    (store, pipeline)
}

fn write(
    pipeline: &MutationPipeline,
    update: &str,
) -> Result<crate::MutationCommitReport, MutationError> {
    pipeline.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES} {update}"))),
        &Requester::all(),
        &MutationTicket::new(),
    )
}

fn in_shapes(statements: &str) -> String {
    format!("GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {statements} }}")
}

/// The refusal's listed results by focus node, and how many it left out.
fn refused_results(
    answer: Result<crate::MutationCommitReport, MutationError>,
) -> (Vec<String>, usize) {
    let Err(MutationError::Rejected(reject)) = answer else {
        panic!("not refused: {answer:?}");
    };
    assert_eq!(reject.kind, RejectKind::ShapesViolated, "{reject:?}");
    let shacl = reject.shacl.as_ref().expect("the SHACL refusal");
    let foci = shacl.results.iter().map(|r| r.focus_node.clone()).collect();
    (foci, shacl.results_omitted)
}

/// The refusal's failures.
fn refused_failures(answer: Result<crate::MutationCommitReport, MutationError>) -> Vec<String> {
    let Err(MutationError::Rejected(reject)) = answer else {
        panic!("not refused: {answer:?}");
    };
    reject
        .shacl
        .as_ref()
        .expect("the SHACL refusal")
        .failures
        .clone()
}

/// A SPARQL check `name` that fails once at each focus node with a value for `predicate`.
fn failing_where(name: &str, predicate: &str) -> String {
    format!(
        "{name} sh:select '''SELECT $this ?failure WHERE {{ $this <{predicate}> ?v BIND(true AS ?failure) }}''' ."
    )
}

/// Parent failure: the shared result at ex:n3 is listed once beside ex:n4's, within the
/// limit of two, when the shapes before compiled (an unrelated shape) and when they didn't.
#[test]
fn a_shapes_change_lists_a_result_reached_twice_once() {
    let other = "ex:O sh:targetNode ex:z ; sh:property [ sh:path ex:p9 ; sh:maxCount 0 ] .";
    for (case, before, update) in [
        (
            "shapes before compiled",
            other,
            format!("INSERT DATA {{ {} }}", in_shapes(SHARED)),
        ),
        (
            "shapes before didn't compile",
            BROKEN,
            format!(
                "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
                in_shapes(BROKEN),
                in_shapes(SHARED)
            ),
        ),
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_with(&dir, before, SHARED_DATA);
        let revision = store.current_revision();
        let (foci, omitted) = refused_results(write(&pipeline, &update));
        assert_eq!(
            foci,
            ["urn:ex:n3", "urn:ex:n4"],
            "{case}: omitted {omitted}"
        );
        assert_eq!(omitted, 0, "{case}");
        assert_eq!(store.current_revision(), revision, "{case}");
    }
}

/// Parent failure: a value the query makes fresh on each visit is one finding at ex:n3, as
/// a stored one is: listed once beside ex:n4's within the limit of two, against shapes
/// before that compiled and against shapes before that didn't.
#[test]
fn a_fresh_value_reached_twice_is_listed_once() {
    let fresh = SHARED.replace(
        "sh:maxCount 0 .",
        "sh:sparql ex:Fresh . ex:Fresh sh:select '''SELECT $this (BNODE() AS ?value) WHERE { }''' .",
    );
    let other = "ex:O sh:targetNode ex:z ; sh:property [ sh:path ex:p9 ; sh:maxCount 0 ] .";
    for (case, before, removed) in [
        ("shapes before compiled", other, String::new()),
        (
            "shapes before didn't compile",
            BROKEN,
            format!("DELETE DATA {{ {} }} ;", in_shapes(BROKEN)),
        ),
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_with(&dir, before, SHARED_DATA);
        let revision = store.current_revision();
        let update = format!("{removed} INSERT DATA {{ {} }}", in_shapes(&fresh));
        let (foci, omitted) = refused_results(write(&pipeline, &update));
        assert_eq!(
            foci,
            ["urn:ex:n3", "urn:ex:n4"],
            "{case}: omitted {omitted}"
        );
        assert_eq!(omitted, 0, "{case}");
        assert_eq!(store.current_revision(), revision, "{case}");
    }
}

/// Parent failure: a shapes change that leaves ex:T's failure at ex:n5 as it was, the shapes
/// before having been evaluated, is admitted and checked.
#[test]
fn a_failure_the_earlier_shapes_also_gave_refuses_nothing() {
    let dir = tempfile::tempdir().expect("dir");
    let (store, pipeline) = store_with(&dir, FAILING, "");
    let revision = store.current_revision();
    let answer = write(
        &pipeline,
        &format!("INSERT DATA {{ {} }}", in_shapes("ex:T sh:name \"kept\" .")),
    );
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(store.current_revision(), revision + 1);
    assert_eq!(store.published_receipt().kind(), ReceiptKind::Checked);
}

/// Parent failure: a shapes change that moves ex:T's check from ex:Check to ex:Other, the
/// same query with the same failure text, brings a failure of its own: refused under either
/// policy, with that failure.
#[test]
fn a_failure_from_another_source_refuses() {
    let other = "ex:T sh:sparql ex:Other .
        ex:Other sh:select '''SELECT $this ?failure WHERE { BIND(true AS ?failure) }''' .";
    let update = format!(
        "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
        in_shapes("ex:T sh:sparql ex:Check ."),
        in_shapes(other)
    );
    for policy in POLICIES {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_under(&dir, ENFORCE, policy, FAILING, "");
        let revision = store.current_revision();
        assert_eq!(
            refused_failures(write(&pipeline, &update)),
            [AT_N5],
            "{policy:?}"
        );
        assert_eq!(store.current_revision(), revision, "{policy:?}");
    }
}

/// Parent failure: a data change that takes ex:n5's value for ex:pa and gives it one for
/// ex:pb moves its failure from ex:CheckA to ex:CheckB: refused under either policy, with
/// that failure, where a shape cycle makes the whole store the comparison.
#[test]
fn a_data_change_that_moves_a_failure_to_another_source_refuses() {
    let shapes = format!(
        "ex:T sh:targetNode ex:n5 ; sh:sparql ex:CheckA , ex:CheckB ; sh:property ex:Loop .
        ex:Loop sh:path ex:q ; sh:node ex:T .
        {} {}",
        failing_where("ex:CheckA", "urn:ex:pa"),
        failing_where("ex:CheckB", "urn:ex:pb")
    );
    let update = "DELETE DATA { ex:n5 ex:pa ex:x } ; INSERT DATA { ex:n5 ex:pb ex:x }";
    for policy in POLICIES {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_under(&dir, ENFORCE, policy, &shapes, "ex:n5 ex:pa ex:x .");
        let revision = store.current_revision();
        assert_eq!(
            refused_failures(write(&pipeline, update)),
            [AT_N5],
            "{policy:?}"
        );
        assert_eq!(store.current_revision(), revision, "{policy:?}");
    }
}

/// Mutant check: a shapes change after which ex:Check, the same source, fails twice at
/// ex:n5 where it failed once brings one failure: refused, with it.
#[test]
fn one_more_copy_of_a_failure_refuses() {
    let twice = "ex:Check sh:select '''SELECT $this ?failure WHERE {
        { BIND(1 AS ?n) } UNION { BIND(2 AS ?n) } BIND(true AS ?failure) }''' .";
    let update = format!(
        "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
        in_shapes(
            "ex:Check sh:select '''SELECT $this ?failure WHERE { BIND(true AS ?failure) }''' ."
        ),
        in_shapes(twice)
    );
    let dir = tempfile::tempdir().expect("dir");
    let (store, pipeline) = store_with(&dir, FAILING, "");
    let revision = store.current_revision();
    assert_eq!(refused_failures(write(&pipeline, &update)), [AT_N5]);
    assert_eq!(store.current_revision(), revision);
}

/// Parent failure: a data change at ex:n5 that leaves its failure as it was refuses nothing
/// under either policy, beside an old class result that has the walk evaluate the state
/// before, and alone; the change is checked.
#[test]
fn a_data_change_that_leaves_a_failure_as_it_was_refuses_nothing() {
    for (case, shapes) in [
        (
            "beside a result",
            format!("{FAILING} ex:T sh:class ex:Missing ."),
        ),
        ("alone", FAILING.to_owned()),
    ] {
        for policy in POLICIES {
            let dir = tempfile::tempdir().expect("dir");
            let (store, pipeline) = store_under(&dir, ENFORCE, policy, &shapes, "");
            let revision = store.current_revision();
            let answer = write(&pipeline, "INSERT DATA { ex:n5 ex:p7 ex:v }");
            assert!(answer.is_ok(), "{case}, {policy:?}: {answer:?}");
            assert_eq!(store.current_revision(), revision + 1, "{case}, {policy:?}");
            assert_eq!(
                store.published_receipt().kind(),
                ReceiptKind::Checked,
                "{case}, {policy:?}"
            );
        }
    }
}

/// A custom component ex:C whose validator fails once at each focus node, with the parameters
/// `declarations` declares.
fn component(declarations: &str) -> String {
    format!(
        "ex:C a sh:ConstraintComponent ; {declarations} ;
            sh:nodeValidator [ a sh:SPARQLSelectValidator ;
                sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' ] ."
    )
}

/// Parent failure: a shapes change that gives ex:S's value for ex:C's optional parameter ex:p
/// to its optional parameter ex:q instead makes another constraint (SHACL §6.2), with a
/// failure of its own though its values are the same: refused under either policy, with it.
#[test]
fn a_switch_to_another_optional_parameter_refuses() {
    let shapes = format!(
        "{} ex:S a sh:NodeShape ; sh:targetNode ex:n5 ; ex:required ex:v ; ex:p ex:v .",
        component(
            "sh:parameter [ sh:path ex:required ] ,
                [ sh:path ex:p ; sh:optional true ] , [ sh:path ex:q ; sh:optional true ]"
        )
    );
    let update = format!(
        "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
        in_shapes("ex:S ex:p ex:v ."),
        in_shapes("ex:S ex:q ex:v .")
    );
    for policy in POLICIES {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_under(&dir, ENFORCE, policy, &shapes, "");
        let revision = store.current_revision();
        assert_eq!(
            refused_failures(write(&pipeline, &update)),
            [AT_N5],
            "{policy:?}"
        );
        assert_eq!(store.current_revision(), revision, "{policy:?}");
    }
}

/// Parent failure: a shapes change that swaps the predicates of ex:C's two parameter
/// declarations keeps the component's parameters and ex:S's values for them, so the same
/// constraint and its failure: admitted and checked under either policy.
#[test]
fn a_redeclaration_of_the_same_parameters_refuses_nothing() {
    let shapes = format!(
        "{} ex:D1 sh:path ex:a . ex:D2 sh:path ex:b .
        ex:S a sh:NodeShape ; sh:targetNode ex:n5 ; ex:a ex:v1 ; ex:b ex:v2 .",
        component("sh:parameter ex:D1 , ex:D2")
    );
    let update = format!(
        "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
        in_shapes("ex:D1 sh:path ex:a . ex:D2 sh:path ex:b ."),
        in_shapes("ex:D1 sh:path ex:b . ex:D2 sh:path ex:a .")
    );
    for policy in POLICIES {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_under(&dir, ENFORCE, policy, &shapes, "");
        let revision = store.current_revision();
        let answer = write(&pipeline, &update);
        assert!(answer.is_ok(), "{policy:?}: {answer:?}");
        assert_eq!(store.current_revision(), revision + 1, "{policy:?}");
        assert_eq!(
            store.published_receipt().kind(),
            ReceiptKind::Checked,
            "{policy:?}"
        );
    }
}

/// Parent failure: two node shapes reach ex:T, whose check fails at each focus node, from
/// the objects of ex:p and of ex:q; a data change that swaps ex:s's objects for them leaves
/// a failure at ex:x and one at ex:y on each side, so it refuses nothing, whichever shape
/// the walk takes first: admitted and checked under either policy.
#[test]
fn a_data_change_that_swaps_two_failures_routes_refuses_nothing() {
    let shapes = |first: &str, second: &str| {
        format!(
            "ex:A sh:targetObjectsOf {first} ; sh:property ex:T .
            ex:B sh:targetObjectsOf {second} ; sh:property ex:T .
            ex:T sh:path ex:r ; sh:sparql ex:Check .
            ex:Check sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' ."
        )
    };
    let update = "DELETE DATA { ex:s ex:p ex:x . ex:s ex:q ex:y } ;
        INSERT DATA { ex:s ex:p ex:y . ex:s ex:q ex:x }";
    for (order, shapes) in [
        ("ex:A first", shapes("ex:p", "ex:q")),
        ("ex:B first", shapes("ex:q", "ex:p")),
    ] {
        for policy in POLICIES {
            let dir = tempfile::tempdir().expect("dir");
            let (store, pipeline) = store_under(
                &dir,
                ENFORCE,
                policy,
                &shapes,
                "ex:s ex:p ex:x ; ex:q ex:y .",
            );
            let revision = store.current_revision();
            let answer = write(&pipeline, update);
            assert!(answer.is_ok(), "{order}, {policy:?}: {answer:?}");
            assert_eq!(
                store.current_revision(),
                revision + 1,
                "{order}, {policy:?}"
            );
            assert_eq!(
                store.published_receipt().kind(),
                ReceiptKind::Checked,
                "{order}, {policy:?}"
            );
        }
    }
}

/// Node shapes ex:A and ex:B that reach ex:T, whose check fails at each focus node, from the
/// objects of ex:p and of ex:q, and `more`.
fn routes_to_t(more: &str) -> String {
    format!(
        "ex:A sh:targetObjectsOf ex:p ; sh:property ex:T .
        ex:B sh:targetObjectsOf ex:q ; sh:property ex:T .
        ex:T sh:path ex:r ; sh:sparql ex:Check .
        ex:Check sh:select '''SELECT $this ?failure WHERE {{ BIND(true AS ?failure) }}''' .
        {more}"
    )
}

/// Parent failure: a data change that moves ex:s's object ex:x from ex:p to ex:q moves the
/// route to ex:T's failure at ex:x from ex:A to ex:B and keeps its count, beside ex:C's
/// route to it (two on each side) and alone (one): admitted and checked under either policy.
#[test]
fn a_data_change_that_moves_a_failure_s_route_refuses_nothing() {
    let update = "DELETE DATA { ex:s ex:p ex:x } ; INSERT DATA { ex:s ex:q ex:x }";
    for (case, more) in [
        (
            "beside a third target",
            "ex:C sh:targetNode ex:x ; sh:property ex:T .",
        ),
        ("alone", ""),
    ] {
        for policy in POLICIES {
            let dir = tempfile::tempdir().expect("dir");
            let shapes = routes_to_t(more);
            let (store, pipeline) = store_under(&dir, ENFORCE, policy, &shapes, "ex:s ex:p ex:x .");
            let revision = store.current_revision();
            let answer = write(&pipeline, update);
            assert!(answer.is_ok(), "{case}, {policy:?}: {answer:?}");
            assert_eq!(store.current_revision(), revision + 1, "{case}, {policy:?}");
            assert_eq!(
                store.published_receipt().kind(),
                ReceiptKind::Checked,
                "{case}, {policy:?}"
            );
        }
    }
}

/// Control: a data change that adds a route to ex:T's failure at ex:x, ex:B's beside
/// ex:A's, brings one more copy of it: refused under either policy, with it.
#[test]
fn a_data_change_that_adds_a_failure_s_route_refuses() {
    for policy in POLICIES {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) =
            store_under(&dir, ENFORCE, policy, &routes_to_t(""), "ex:s ex:p ex:x .");
        let revision = store.current_revision();
        assert_eq!(
            refused_failures(write(&pipeline, "INSERT DATA { ex:s ex:q ex:x }")),
            ["a SPARQL constraint at focus node <urn:ex:x>: the query reported ?failure"],
            "{policy:?}"
        );
        assert_eq!(store.current_revision(), revision, "{policy:?}");
    }
}

/// Control: a data change that gives ex:n5 its first value for ex:p0, where a check fails
/// once per value, brings that failure: refused under either policy, with it.
#[test]
fn a_data_change_that_brings_a_failure_refuses() {
    let shapes = format!(
        "ex:T sh:targetNode ex:n5 ; sh:sparql ex:Check . {}",
        failing_where("ex:Check", "urn:ex:p0")
    );
    for policy in POLICIES {
        let dir = tempfile::tempdir().expect("dir");
        let (store, pipeline) = store_under(&dir, ENFORCE, policy, &shapes, "");
        let revision = store.current_revision();
        assert_eq!(
            refused_failures(write(&pipeline, "INSERT DATA { ex:n5 ex:p0 ex:v1 }")),
            [AT_N5],
            "{policy:?}"
        );
        assert_eq!(store.current_revision(), revision, "{policy:?}");
    }
}

/// Control: with an unsupported `sh:entailment` on both sides as well, the same change is
/// refused for the graph-wide failure alone.
#[test]
fn a_graph_wide_failure_on_both_sides_still_refuses() {
    let dir = tempfile::tempdir().expect("dir");
    let (store, pipeline) = store_with(&dir, &format!("{FAILING} {ENTAILMENT}"), "");
    let revision = store.current_revision();
    let answer = write(
        &pipeline,
        &format!("INSERT DATA {{ {} }}", in_shapes("ex:T sh:name \"kept\" .")),
    );
    let Err(MutationError::Rejected(reject)) = &answer else {
        panic!("not refused: {answer:?}");
    };
    let shacl = reject.shacl.as_ref().expect("the SHACL refusal");
    assert_eq!(shacl.failures.len(), 1, "{:?}", shacl.failures);
    assert!(
        shacl.failures[0].contains("sh:entailment"),
        "{:?}",
        shacl.failures
    );
    assert_eq!(store.current_revision(), revision);
}

/// A change that replaces shapes that didn't compile with an active shape the data meets is
/// admitted and checked: no earlier result is taken away, and the later shapes found none.
#[test]
fn a_repair_of_shapes_that_did_not_compile_is_checked() {
    let dir = tempfile::tempdir().expect("dir");
    let (store, pipeline) = store_with(&dir, BROKEN, "ex:n8 ex:p1 ex:v .");
    let revision = store.current_revision();
    let repaired = "ex:S sh:targetNode ex:n8 ; sh:property [ sh:path ex:p0 ; sh:maxCount 0 ] .";
    let answer = write(
        &pipeline,
        &format!(
            "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
            in_shapes(BROKEN),
            in_shapes(repaired)
        ),
    );
    assert!(answer.is_ok(), "{answer:?}");
    assert_eq!(store.current_revision(), revision + 1);
    assert_eq!(store.published_receipt().kind(), ReceiptKind::Checked);
}

/// Parent failure: a repair whose later shapes still find something it may admit is checked
/// all the same: a warning under `enforce` at `Violation`, a violation under `report`.
#[test]
fn a_repair_that_still_finds_something_is_checked() {
    for (case, gate, severity) in [
        (
            "a warning under enforce",
            ENFORCE,
            " ; sh:severity sh:Warning",
        ),
        ("a violation under report", ShaclGate::Report, ""),
    ] {
        let dir = tempfile::tempdir().expect("dir");
        let data = "ex:n8 ex:p1 ex:v .";
        let (store, pipeline) = store_under(&dir, gate, UndecidedPolicy::Mark, BROKEN, data);
        let revision = store.current_revision();
        let repaired = format!(
            "ex:S sh:targetNode ex:n8 ; sh:property [ sh:path ex:p0 ; sh:minCount 1{severity} ] ."
        );
        let answer = write(
            &pipeline,
            &format!(
                "DELETE DATA {{ {} }} ; INSERT DATA {{ {} }}",
                in_shapes(BROKEN),
                in_shapes(&repaired)
            ),
        );
        assert!(answer.is_ok(), "{case}: {answer:?}");
        assert_eq!(store.current_revision(), revision + 1, "{case}");
        assert_eq!(
            store.published_receipt().kind(),
            ReceiptKind::Checked,
            "{case}"
        );
    }
}
