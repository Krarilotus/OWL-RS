//! Spec (SHACL 1.0 §2.1 and §2.1.5; the store's `no-shapes` cause): validation starts only from
//! an active shape with a target, or fails every time for an `sh:entailment`. A shapes change
//! after which neither is left gives the enforcing gate nothing to check: it publishes
//! `Marked(NoShapes)`, whether the last shape was deactivated or lost its last target. A shape
//! that keeps a target but matches nothing now is still armed: `Checked`.
//!
//! Under `gates.undecided = refuse` (docs/ops/http-api.md) an enforcing gate refuses, as
//! `no-shapes`, a shapes change that leaves nothing to check where before there was something,
//! and a data write into shapes that check nothing. A shapes change over shapes that checked
//! nothing disarms nothing: it is admitted.

use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

use crate::{
    DEFAULT_SHAPES_GRAPH, DatasetBackupFormat, GateSeverity, MutationCommand, MutationPipeline,
    MutationTicket, ReadScope, RejectKind, Requester, ShaclCause, ShaclGate, SparqlUpdateRequest,
    StoreConfig, StoreService, UndecidedCause, UndecidedPolicy,
};

const PREFIXES: &str = "PREFIX ex: <urn:ex:> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// Forbids `ex:s ex:p` any value.
const ARMED: &str = "ex:S a sh:NodeShape ; sh:targetNode ex:s ; \
                     sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
const DEACTIVATED: &str = "ex:S a sh:NodeShape ; sh:targetNode ex:s ; sh:deactivated true ; \
                           sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
const UNTARGETED: &str = "ex:S a sh:NodeShape ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";

/// A store under an enforcing gate with `statements` in its shapes graph, put there ungated.
fn enforcing(policy: UndecidedPolicy, statements: &str) -> (Arc<StoreService>, MutationPipeline) {
    let mut config = StoreConfig::in_memory();
    config.shacl_gate = ShaclGate::Enforce(GateSeverity::Violation);
    config.gates_undecided = policy;
    let store = Arc::new(StoreService::new(config).expect("store"));
    if !statements.is_empty() {
        let insert = format!("{PREFIXES} INSERT DATA {{ {} }}", shapes(statements));
        store
            .update_ungated(&SparqlUpdateRequest::new(insert))
            .expect("the shapes");
    }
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

/// Deletes every statement of the shapes graph.
fn no_shapes_left() -> String {
    format!("DELETE WHERE {{ {} }}", shapes("?s ?p ?o"))
}

/// What a write must leave alone when it is refused: the revision, the receipt, the contents.
fn published(store: &StoreService) -> (u64, String, String) {
    let export = store
        .export_dataset(&ReadScope::All, DatasetBackupFormat::NQuads)
        .expect("an export");
    (
        store.current_revision(),
        format!("{:?}", store.published_receipt().kind()),
        String::from_utf8(export.payload).expect("N-Quads"),
    )
}

/// Whether the write was refused as undecided (`undecided-reject`) with the cause `no-shapes`.
fn refused_no_shapes(answer: &Result<crate::MutationCommitReport, crate::MutationError>) -> bool {
    matches!(
        answer,
        Err(crate::MutationError::Rejected(reject))
            if reject.kind == RejectKind::Undecided(UndecidedCause::Shacl(ShaclCause::NoShapes))
    )
}

/// One update that changes the armed shape and inserts what it forbids.
fn changes() -> [(&'static str, String, &'static str); 4] {
    let forbidden = "ex:s ex:p ex:o";
    [
        (
            "every shapes statement deleted",
            format!("{} ; INSERT DATA {{ {forbidden} }}", no_shapes_left()),
            "Marked(NoShapes)",
        ),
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
        let (store, pipeline) = enforcing(UndecidedPolicy::Mark, ARMED);
        let before = store.current_revision();
        let answer = write(&pipeline, &update);
        assert!(answer.is_ok(), "{case}: {answer:?}");
        assert_eq!(store.current_revision(), before + 1, "{case}");
        let receipt = format!("{:?}", store.published_receipt().kind());
        assert_eq!(receipt, expected, "{case}");
    }
}

/// Parent failure: under `refuse`, a change that leaves no active shape with a target, where
/// there was one, is refused. Nothing is published, and the shape still refuses what it forbids.
#[test]
fn under_refuse_a_shapes_change_that_disarms_the_gate_is_refused() {
    let mut unexpected = Vec::new();
    for (case, update, _) in changes()
        .into_iter()
        .filter(|(_, _, receipt)| *receipt == "Marked(NoShapes)")
    {
        let (store, pipeline) = enforcing(UndecidedPolicy::Refuse, ARMED);
        write(&pipeline, "INSERT DATA { ex:s ex:q ex:o }").expect("a write the shape allows");
        let before = published(&store);
        assert_eq!(before.1, "Checked", "{case}");
        let answer = write(&pipeline, &update);
        if !refused_no_shapes(&answer) || published(&store) != before {
            unexpected.push(format!("{case}: {answer:?}"));
            continue;
        }
        let forbidden = write(&pipeline, "INSERT DATA { ex:s ex:p ex:o }");
        assert!(
            matches!(
                &forbidden,
                Err(crate::MutationError::Rejected(reject))
                    if reject.kind == RejectKind::ShapesViolated
            ),
            "{case}: {forbidden:?}"
        );
    }
    assert!(unexpected.is_empty(), "{unexpected:#?}");
}

/// Control: under `refuse`, a shapes change is refused for disarming the gate only where
/// something was armed before it. Each of these leaves nothing to check and had nothing that
/// did: no shapes, shapes that check nothing, or shapes that don't compile, whose way out is
/// to clear them.
#[test]
fn under_refuse_a_shapes_change_with_nothing_armed_before_is_admitted() {
    let insert = |statements| format!("INSERT DATA {{ {} }}", shapes(statements));
    let malformed = "ex:S a sh:PropertyShape ; sh:targetNode ex:s ; sh:path \"bad\" .";
    for (case, stored, update) in [
        ("a first shape, untargeted", "", insert(UNTARGETED)),
        ("a first shape, deactivated", "", insert(DEACTIVATED)),
        ("a deactivated shape deleted", DEACTIVATED, no_shapes_left()),
        ("malformed shapes cleared", malformed, no_shapes_left()),
    ] {
        let (store, pipeline) = enforcing(UndecidedPolicy::Refuse, stored);
        let before = store.current_revision();
        let answer = write(&pipeline, &update);
        assert!(answer.is_ok(), "{case}: {answer:?}");
        assert_eq!(store.current_revision(), before + 1, "{case}");
        assert_eq!(published(&store).1, "Marked(NoShapes)", "{case}");
    }
}

/// Parent failure: a data write into shapes that check nothing has the outcome of one into a
/// store without shapes: refused under `refuse`, marked under `mark`.
#[test]
fn a_data_write_into_shapes_that_check_nothing_is_no_shapes() {
    let mut unexpected = Vec::new();
    for (case, stored) in [
        ("no shapes", ""),
        ("a deactivated shape", DEACTIVATED),
        ("a shape without a target", UNTARGETED),
    ] {
        for policy in [UndecidedPolicy::Refuse, UndecidedPolicy::Mark] {
            let (store, pipeline) = enforcing(policy, stored);
            let before = published(&store);
            let answer = write(&pipeline, "INSERT DATA { ex:s ex:p ex:o }");
            let after = published(&store);
            let as_specified = match policy {
                UndecidedPolicy::Refuse => refused_no_shapes(&answer) && after == before,
                UndecidedPolicy::Mark => {
                    answer.is_ok() && after.0 == before.0 + 1 && after.1 == "Marked(NoShapes)"
                }
            };
            if !as_specified {
                unexpected.push(format!("{case}, {policy:?}: {answer:?}, {}", after.1));
            }
        }
    }
    assert!(unexpected.is_empty(), "{unexpected:#?}");
}

/// Under `refuse`, a shapes change that keeps the gate armed is admitted, and so is a data
/// write after it; the armed shape refuses its forbidden insert.
#[test]
fn under_refuse_a_shapes_change_that_stays_armed_is_admitted() {
    for (case, update, expected) in changes()
        .into_iter()
        .filter(|(_, _, receipt)| *receipt == "Checked")
    {
        let (store, pipeline) = enforcing(UndecidedPolicy::Refuse, ARMED);
        let before = store.current_revision();
        let refused = write(&pipeline, "INSERT DATA { ex:s ex:p ex:armed }");
        assert!(
            matches!(
                &refused,
                Err(crate::MutationError::Rejected(reject))
                    if reject.kind == RejectKind::ShapesViolated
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

/// Parent failure: the gate's kept state is `vacuous` where the shapes check nothing, also where
/// they are counted: all deactivated, or without a target. An `sh:entailment` fails every
/// validation, so it isn't.
#[test]
fn the_kept_state_is_vacuous_where_the_shapes_check_nothing() {
    let entailment = "ex:graph sh:entailment <http://www.w3.org/ns/entailment/RDFS> .";
    let mut unexpected = Vec::new();
    for (case, stored, vacuous) in [
        ("no shapes graph", "", true),
        ("an active shape with a target", ARMED, false),
        ("a deactivated shape with a target", DEACTIVATED, true),
        ("a shape without a target", UNTARGETED, true),
        ("an sh:entailment alone", entailment, false),
    ] {
        let (store, _) = enforcing(UndecidedPolicy::Mark, stored);
        let state = store.shacl_gate_state();
        if state.vacuous != Some(vacuous) {
            unexpected.push(format!("{case}: {state:?}"));
        }
    }
    assert!(unexpected.is_empty(), "{unexpected:#?}");
}
