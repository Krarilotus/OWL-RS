//! Spec (SHACL 1.0 §2.1.3: a shape's focus nodes are a set; the store's commit gate): a
//! shapes change reports each introduced result once, however many targets reach it, whether
//! or not the shapes before it compiled; a refusal's count limit then shows distinct
//! results. A focus-node failure the earlier shapes also gave is not the change's and
//! refuses nothing; a graph-wide failure (an unsupported `sh:entailment`) still refuses. A
//! change that repairs shapes that didn't compile is checked against the later shapes alone.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::{
    BulkLoadRequest, DEFAULT_SHAPES_GRAPH, GateSeverity, GraphTarget, MutationCommand,
    MutationError, MutationPipeline, MutationTicket, ReceiptKind, RejectKind, Requester, ShaclGate,
    SparqlUpdateRequest, StoreConfig, StoreService, UndecidedPolicy,
};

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
    let mut config = StoreConfig::in_memory();
    config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
    config.gates_undecided = UndecidedPolicy::Mark;
    config.shacl_reject_results = Some(2);
    let store = Arc::new(StoreService::new(config).expect("store"));
    let file = dir.path().join("seed.trig");
    std::fs::write(
        &file,
        format!(
            "@prefix ex: <urn:ex:> . @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
             <{DEFAULT_SHAPES_GRAPH}> {{ {shapes} }}\n{data}"
        ),
    )
    .expect("seed file");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(crate::InvalidStatements::Strict),
        })
        .expect("seed load");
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

/// Parent failure: a shapes change that leaves ex:T's failure at ex:n5 as it was, the shapes
/// before having been evaluated, is admitted, marked as a shapes change over what the
/// later validation found.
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
    assert_eq!(
        store.published_receipt().kind(),
        ReceiptKind::Marked(crate::ShaclCause::ShapesChange)
    );
}

/// Control: with an unsupported `sh:entailment` on both sides as well, the same change is
/// refused for the graph-wide failure.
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
    assert!(
        shacl
            .failures
            .iter()
            .any(|failure| failure.contains("sh:entailment")),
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
