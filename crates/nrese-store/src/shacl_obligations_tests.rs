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
use std::sync::atomic::{AtomicUsize, Ordering};

use nrese_engine::{GraphSelector, TermId, Transaction};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_shacl::{Selection, Shapes, SparqlFreeShapes, StoredRead, compile};
use nrese_sparql::{CancellationToken, QueryEvaluationError, Resources};

use super::{graph_iri, introduced_in};
use crate::{
    DEFAULT_SHAPES_GRAPH, DatasetBackupFormat, GateSeverity, MutationCommand, MutationPipeline,
    MutationTicket, ReadScope, RejectKind, Requester, ShaclCause, ShaclGate, SparqlUpdateRequest,
    StoreConfig, StoreError, StoreService, UndecidedCause, UndecidedPolicy,
};

const PREFIXES: &str = "PREFIX ex: <urn:ex:> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

/// Forbids `ex:s ex:p` any value.
const ARMED: &str = "ex:S a sh:NodeShape ; sh:targetNode ex:s ; \
                     sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
const DEACTIVATED: &str = "ex:S a sh:NodeShape ; sh:targetNode ex:s ; sh:deactivated true ; \
                           sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
const UNTARGETED: &str = "ex:S a sh:NodeShape ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
/// Fails every validation: no entailment regime is supported (SHACL §1.5).
const ENTAILMENT: &str = "ex:graph sh:entailment <http://www.w3.org/ns/entailment/RDFS> .";
const MALFORMED: &str = "ex:S a sh:PropertyShape ; sh:targetNode ex:s ; sh:path \"bad\" .";

/// A store under an enforcing gate with `statements` in its shapes graph, put there ungated.
fn enforcing(policy: UndecidedPolicy, statements: &str) -> (Arc<StoreService>, MutationPipeline) {
    enforcing_in(StoreConfig::in_memory(), policy, statements)
}

/// [`enforcing`], with the other settings of `config`.
fn enforcing_in(
    mut config: StoreConfig,
    policy: UndecidedPolicy,
    statements: &str,
) -> (Arc<StoreService>, MutationPipeline) {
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

/// Updates that change the armed shape. All but the pure deletion insert what it forbids.
fn changes() -> [(&'static str, String, &'static str); 4] {
    let forbidden = "ex:s ex:p ex:o";
    [
        (
            "every shapes statement deleted",
            no_shapes_left(),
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

/// Parent failure: under `refuse`, a change that leaves no active shape with a target and no
/// `sh:entailment`, where there was one of them, is refused. Nothing is published, and what was
/// armed still refuses a write.
#[test]
fn under_refuse_a_shapes_change_that_disarms_the_gate_is_refused() {
    let mut unexpected = Vec::new();
    let disarming = changes()
        .into_iter()
        .filter(|(_, _, receipt)| *receipt == "Marked(NoShapes)")
        .map(|(case, update, _)| (case, ARMED, update));
    let entailment = (
        "the only sh:entailment removed",
        ENTAILMENT,
        no_shapes_left(),
    );
    for (case, stored, update) in disarming.chain([entailment]) {
        let (store, pipeline) = enforcing(UndecidedPolicy::Refuse, stored);
        if stored == ARMED {
            write(&pipeline, "INSERT DATA { ex:s ex:q ex:o }").expect("a write the shape allows");
            assert_eq!(published(&store).1, "Checked", "{case}");
        }
        let before = published(&store);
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

/// Spec (docs/ops/http-api.md, `gates.undecided`; the memory as in the gate tests' old violations
/// where memory is short): however little there is for the shapes before, a change that leaves
/// nothing to check is never taken for one that disarmed nothing. It is refused under `refuse`:
/// the shapes before are compiled without those after beside them, and where they don't fit even
/// alone, they may have checked something. Under `mark` it is accepted. Control: shapes that
/// checked nothing and fit alone are told from these, and the change is admitted.
#[test]
fn a_shapes_change_that_disarms_the_gate_is_refused_where_memory_is_short() {
    let patterns: String = (0..20)
        .map(|i| format!(r#"ex:S{i} sh:targetNode "a" ; sh:pattern "^(\\w{{1,15}}|{i})$" . "#))
        .collect();
    let other_patterns_deactivated = format!(
        r#"DELETE {{ {} }} INSERT {{ {} }} WHERE {{ {}
           BIND(CONCAT(STRBEFORE(?p, "15"), "14", STRAFTER(?p, "15")) AS ?q) }}"#,
        shapes("?s sh:pattern ?p"),
        shapes("?s sh:pattern ?q ; sh:deactivated true"),
        shapes("?s sh:pattern ?p"),
    );
    let deactivated = patterns.replace("$\" .", "$\" ; sh:deactivated true .");
    let mut unexpected = Vec::new();
    // For twenty of the patterns while one more is built, not for forty; and for none.
    let (twenty, none) = (36 << 20, 8 << 20);
    for (case, stored, update, memory, disarms) in [
        (
            "not for both",
            &patterns,
            &other_patterns_deactivated,
            twenty,
            true,
        ),
        (
            "not for those before",
            &patterns,
            &no_shapes_left(),
            none,
            true,
        ),
        (
            "not for both, deactivated before",
            &deactivated,
            &other_patterns_deactivated,
            twenty,
            false,
        ),
    ] {
        for policy in [UndecidedPolicy::Refuse, UndecidedPolicy::Mark] {
            let config = StoreConfig {
                total_query_memory_bytes: memory,
                ..StoreConfig::in_memory()
            };
            let (store, pipeline) = enforcing_in(config, policy, stored);
            let before = published(&store);
            let answer = write(&pipeline, update);
            let after = published(&store);
            let as_specified = if disarms && policy == UndecidedPolicy::Refuse {
                refused_no_shapes(&answer) && after == before
            } else {
                answer.is_ok() && after.0 == before.0 + 1 && after.1 == "Marked(NoShapes)"
            };
            if !as_specified {
                unexpected.push(format!("{case}, {policy:?}: {answer:?}, {}", after.1));
            }
        }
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
    for (case, stored, update) in [
        ("a first shape, untargeted", "", insert(UNTARGETED)),
        ("a first shape, deactivated", "", insert(DEACTIVATED)),
        ("a deactivated shape deleted", DEACTIVATED, no_shapes_left()),
        ("malformed shapes cleared", MALFORMED, no_shapes_left()),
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
    let active_and_deactivated = format!("{ARMED} ex:T sh:targetNode ex:s ; sh:deactivated true .");
    let mut unexpected = Vec::new();
    for (case, stored, vacuous) in [
        ("no shapes graph", "", true),
        ("an active shape with a target", ARMED, false),
        (
            "an active and a deactivated shape",
            active_and_deactivated.as_str(),
            false,
        ),
        ("a deactivated shape with a target", DEACTIVATED, true),
        ("a shape without a target", UNTARGETED, true),
        ("an sh:entailment alone", ENTAILMENT, false),
    ] {
        let (store, _) = enforcing(UndecidedPolicy::Mark, stored);
        let state = store.shacl_gate_state();
        if state.vacuous != Some(vacuous) {
            unexpected.push(format!("{case}: {state:?}"));
        }
    }
    assert!(unexpected.is_empty(), "{unexpected:#?}");
}

/// Runs `check` on an open transaction that applies `update` over a store with `stored` in its
/// shapes graph and a subclass in its data.
fn in_transaction(stored: &str, update: &str, check: impl FnOnce(&Transaction<'_>, TermId)) {
    let (store, _) = enforcing(UndecidedPolicy::Refuse, stored);
    store
        .update_str_ungated(
            "INSERT DATA { <urn:ex:D> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:ex:C> }",
        )
        .expect("the data");
    let mut tx = store.engine().transaction();
    let cancellation = CancellationToken::new();
    let command = MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES} {update}")));
    command
        .apply(
            &mut tx,
            &Requester::all(),
            &store.update_context(store.envelope(None), &cancellation),
            &mut |_, _, _| Ok(()),
        )
        .expect("the update");
    let iri = graph_iri(DEFAULT_SHAPES_GRAPH).expect("an IRI");
    let shapes_id = tx.lookup(iri.as_ref().into()).expect("the shapes graph");
    check(&tx, shapes_id);
}

/// Parent failure: a shapes change that leaves nothing to check reads no data: with no shape
/// to start from and no `sh:entailment`, a validation can find nothing. Control: one that arms
/// the gate reads the data, so the count counts.
#[test]
fn a_shapes_change_that_leaves_nothing_to_check_reads_no_data() {
    let class = "ex:S a sh:NodeShape ; sh:targetClass ex:C ; \
                 sh:property [ sh:path ex:p ; sh:maxCount 0 ] .";
    let deactivated = format!("{class} ex:S sh:deactivated true .");
    let replace = |statements: &str| {
        format!(
            "{} ; INSERT DATA {{ {} }}",
            no_shapes_left(),
            shapes(statements)
        )
    };
    for (case, stored, update, armed) in [
        ("nothing before", "", replace(&deactivated), false),
        ("malformed before", MALFORMED, replace(&deactivated), false),
        ("armed by the change", "", replace(class), true),
    ] {
        in_transaction(stored, &update, |tx, shapes_id| {
            let read = AtomicUsize::new(0);
            let allows = |graph: TermId| {
                read.fetch_add(usize::from(graph != shapes_id), Ordering::Relaxed);
                true
            };
            let never = || false;
            let outcome = introduced_in(
                tx,
                &StoredRead::new(tx.base(), &allows, &never),
                &StoredRead::new(&tx.pending_snapshot(), &allows, &never),
                (shapes_id, None, None),
                Vec::new,
                SparqlFreeShapes::new,
                &Resources::default(),
            )
            .expect(case);
            let (report, cause) = outcome.expect("nothing was disarmed");
            assert!(
                report.results.is_empty() && report.failures.is_empty(),
                "{case}"
            );
            assert_eq!(cause, (!armed).then_some(ShaclCause::NoShapes), "{case}");
            let read = read.into_inner();
            assert_eq!(read > 0, armed, "{case}: {read} data statements read");
        });
    }
}

/// A stop that arrives once both shapes are compiled is the outcome of a change that leaves
/// nothing to check, whether or not something was armed before: never a verdict.
#[test]
fn a_stop_is_the_outcome_of_a_shapes_change_that_leaves_nothing_to_check() {
    for (case, stored) in [("it disarms", ARMED), ("nothing armed before", DEACTIVATED)] {
        in_transaction(stored, &no_shapes_left(), |tx, shapes_id| {
            let after = tx.pending_snapshot();
            let candidate = compile(&after, Selection::asserted(GraphSelector::Exact(shapes_id)))
                .expect("no shapes");
            let cancellation = CancellationToken::new();
            let resources = Resources {
                cancellation: Some(cancellation.clone()),
                ..Resources::default()
            };
            // The state before is compiled last: the stop comes right after it.
            let stop_after_compiling = |shapes: Shapes| {
                cancellation.cancel();
                Some(shapes)
            };
            let outcome = introduced_in(
                tx,
                tx.base(),
                &after,
                (shapes_id, None, Some(candidate)),
                Vec::new,
                stop_after_compiling,
                &resources,
            );
            assert!(
                matches!(
                    &outcome,
                    Err(StoreError::SparqlEvaluation(
                        QueryEvaluationError::Cancelled
                    ))
                ),
                "{case}: {outcome:?}"
            );
        });
    }
}
