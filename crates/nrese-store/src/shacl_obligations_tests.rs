//! Spec (SHACL 1.0 §2.1 and §2.1.5; the store's `no-shapes` cause): validation starts only from
//! an active shape with a target, or fails every time for an `sh:entailment`. A shapes change
//! after which neither is left gives the enforcing gate nothing to check: it publishes
//! `Marked(NoShapes)`, whether the last shape was deactivated or lost its last target. A shape
//! that keeps a target but matches nothing now is still armed: `Checked`. Under
//! `gates.undecided = refuse` the same writes are admitted, as before the cause was named.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::{
    DEFAULT_SHAPES_GRAPH, GateSeverity, MutationCommand, MutationPipeline, MutationTicket,
    Requester, ShaclGate, SparqlUpdateRequest, StoreConfig, StoreService, UndecidedPolicy,
};

const PREFIXES: &str = "PREFIX ex: <urn:ex:> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// A store under an enforcing gate whose one shape forbids `ex:s ex:p` any value.
fn armed(policy: UndecidedPolicy) -> (Arc<StoreService>, MutationPipeline) {
    let mut config = StoreConfig::in_memory();
    config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
    config.gates_undecided = policy;
    let store = Arc::new(StoreService::new(config).expect("store"));
    store
        .update_ungated(&SparqlUpdateRequest::new(format!(
            "{PREFIXES} INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ \
             ex:S a sh:NodeShape ; sh:targetNode ex:s ; \
             sh:property [ sh:path ex:p ; sh:maxCount 0 ] }} }}"
        )))
        .expect("the shape");
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Disabled));
    let pipeline = MutationPipeline::new(Arc::clone(&store), Arc::new(reasoner));
    (store, pipeline)
}

fn write(
    pipeline: &MutationPipeline,
    update: &str,
) -> Result<crate::MutationCommitReport, crate::MutationError> {
    pipeline.apply(
        MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES} {update}"))),
        &Requester::all(),
        &MutationTicket::new(),
    )
}

fn shapes(statements: &str) -> String {
    format!("GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {statements} }}")
}

/// One update that changes the shapes and inserts what the old shape forbids.
fn changes() -> [(&'static str, String, &'static str); 3] {
    let forbidden = "ex:s ex:p ex:o";
    [
        (
            "the last shape deactivated",
            format!(
                "INSERT DATA {{ {} {forbidden} }}",
                shapes("ex:S sh:deactivated true")
            ),
            "Marked(NoShapes)",
        ),
        (
            "the last target removed",
            format!(
                "DELETE DATA {{ {} }} ; INSERT DATA {{ {forbidden} }}",
                shapes("ex:S sh:targetNode ex:s")
            ),
            "Marked(NoShapes)",
        ),
        (
            "a target that matches nothing now",
            format!(
                "DELETE DATA {{ {} }} ; INSERT DATA {{ {} {forbidden} }}",
                shapes("ex:S sh:targetNode ex:s"),
                // A class with no instance: `sh:targetNode` would add its node as a focus node.
                shapes("ex:S sh:targetClass ex:Unused")
            ),
            "Checked",
        ),
    ]
}

/// Parent failure: a shapes change that leaves no active shape with a target is `no-shapes`;
/// control: one that keeps an active target is checked.
#[test]
fn a_shapes_change_that_leaves_no_active_target_is_no_shapes() {
    for (case, update, expected) in changes() {
        let (store, pipeline) = armed(UndecidedPolicy::Mark);
        let before = store.current_revision();
        let answer = write(&pipeline, &update);
        assert!(answer.is_ok(), "{case}: {answer:?}");
        assert_eq!(store.current_revision(), before + 1, "{case}");
        let receipt = format!("{:?}", store.published_receipt().kind());
        assert_eq!(receipt, expected, "{case}");
    }
}

/// Under `refuse`, what is admitted stays as it was: the armed shape refuses its forbidden
/// insert; each shapes change above is admitted; a data write after a deactivation is too.
#[test]
fn under_refuse_the_same_writes_are_admitted() {
    for (case, update, expected) in changes() {
        let (store, pipeline) = armed(UndecidedPolicy::Refuse);
        let before = store.current_revision();
        let refused = write(&pipeline, "INSERT DATA { ex:s ex:p ex:armed }");
        assert!(
            matches!(
                &refused,
                Err(crate::MutationError::Rejected(reject))
                    if reject.kind == crate::RejectKind::ShapesViolated
            ),
            "{case}: the armed shape's refusal: {refused:?}"
        );
        assert_eq!(store.current_revision(), before, "{case}");
        let answer = write(&pipeline, &update);
        assert!(answer.is_ok(), "{case}: {answer:?}");
        let receipt = format!("{:?}", store.published_receipt().kind());
        assert_eq!(receipt, expected, "{case}");
        let data = write(&pipeline, "INSERT DATA { ex:s ex:p ex:later }");
        assert!(data.is_ok(), "{case}, a later data write: {data:?}");
        assert_eq!(store.current_revision(), before + 2, "{case}");
    }
}

/// The gate's kept state says whether the stored shapes check anything, the predicate's own
/// table; `vacuous` keeps its meaning (no shape and no `sh:entailment`).
#[test]
fn the_kept_state_says_whether_the_shapes_check_anything() {
    let shape = "ex:S a sh:NodeShape ; sh:property [ sh:path ex:p ; sh:maxCount 0 ]";
    for (case, statements, obligations, vacuous) in [
        ("no shapes graph", None, false, true),
        (
            "an active shape with a target",
            Some(format!("{shape} ; sh:targetNode ex:s .")),
            true,
            false,
        ),
        (
            "a deactivated shape with a target",
            Some(format!(
                "{shape} ; sh:targetNode ex:s ; sh:deactivated true ."
            )),
            false,
            false,
        ),
        (
            "a shape without a target",
            Some(format!("{shape} .")),
            false,
            false,
        ),
        (
            "an sh:entailment alone",
            Some("ex:graph sh:entailment <http://www.w3.org/ns/entailment/RDFS> .".to_owned()),
            true,
            false,
        ),
    ] {
        let store = StoreService::new(StoreConfig::in_memory()).expect("store");
        if let Some(statements) = statements {
            let insert = format!("{PREFIXES} INSERT DATA {{ {} }}", shapes(&statements));
            store
                .update_ungated(&SparqlUpdateRequest::new(insert))
                .expect(case);
        }
        let state = store.shacl_gate_state();
        assert_eq!(state.obligations, Some(obligations), "{case}: {state:?}");
        assert_eq!(state.vacuous, Some(vacuous), "{case}: {state:?}");
    }
}
