use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, rulesets::Ruleset};
use nrese_store::{
    MutationCommand, MutationError, MutationPipeline, MutationTicket, RejectKind, Requester,
    SparqlQueryRequest, SparqlUpdateRequest, StoreConfig, StoreService, UndecidedPolicy,
};

const PREFIXES: &str = "PREFIX : <http://example.org/> \
    PREFIX owl: <http://www.w3.org/2002/07/owl#> \
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
    PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

fn pipeline(config: StoreConfig) -> MutationPipeline {
    let store = Arc::new(StoreService::new(config).expect("store"));
    let reasoner = ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Ql));
    MutationPipeline::new(store, Arc::new(reasoner))
}

fn insert(pipeline: &MutationPipeline, data: &str) -> Result<(), MutationError> {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!(
                "{PREFIXES}INSERT DATA {{ {data} }}"
            ))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .map(|_| ())
}

/// Spec: with OWL 2 QL consistency assessment off, a clash that requires the
/// assessment does not refuse a write, and the rules closure remains usable.
#[test]
fn ql_assessment_off_admits_a_clash_outside_the_closure_checks() {
    let pipeline = pipeline(StoreConfig {
        gates_undecided: UndecidedPolicy::Refuse,
        ..crate::support::in_memory_store_config()
    });
    insert(
        &pipeline,
        "[] a owl:AllDisjointClasses ; owl:members ( :A :B :D ) . \
         :x a :A, :B . :A rdfs:subClassOf :C .",
    )
    .expect("the closure rules accept the write");
    let store = pipeline.store();
    assert!(!store.is_quarantined());
    assert_eq!(store.consistency().as_str(), "not-assessed");
    let last = pipeline.last_reasoning_run().expect("delta report");
    assert_eq!(last.consistency.verdict, "not-assessed");
    for (query, label) in [
        ("ASK { :x a :C }", "sound-only"),
        ("ASK { :x a :C FILTER NOT EXISTS { :x a :D } }", "unsound"),
    ] {
        let result = store
            .execute_query(&SparqlQueryRequest::all(format!("{PREFIXES}{query}")))
            .expect("query");
        let answer: serde_json::Value = serde_json::from_slice(&result.payload).expect("result");
        assert_eq!(answer["boolean"], true, "{query}");
        let claim = result.completeness.expect("a reasoning claim");
        assert_eq!(claim.as_str(), label, "{query}");
        assert_eq!(claim.consistency().as_str(), "not-assessed", "{query}");
        assert_eq!(
            claim.consistency_reason(),
            Some("consistency-not-assessed"),
            "{query}"
        );
    }
}

/// Spec: with assessment off, the OWL 2 QL rule gate still checks the
/// datatype of a literal under a range, even under the refuse policy.
#[test]
fn ql_assessment_off_refuses_an_ill_typed_literal_through_the_rules() {
    let pipeline = pipeline(StoreConfig {
        gates_undecided: UndecidedPolicy::Refuse,
        ..crate::support::in_memory_store_config()
    });
    insert(
        &pipeline,
        ":d a owl:DatatypeProperty ; rdfs:range xsd:integer .",
    )
    .expect("range");
    let result = insert(&pipeline, ":x :d \"abc\"^^xsd:integer .");
    let Err(MutationError::Rejected(rejection)) = result else {
        panic!("expected a rules refusal, got {result:?}");
    };
    assert_eq!(rejection.kind, RejectKind::Inconsistent);
    let run = pipeline.last_reasoning_run().expect("refused delta report");
    assert_eq!(run.consistency.verdict, "inconsistent");
    assert_eq!(pipeline.store().consistency().as_str(), "not-assessed");
}

/// Spec: rebuilding an OWL 2 QL closure with assessment off counts
/// the same rules denials as the rules gate and holds the publication.
#[test]
fn ql_assessment_off_rebuild_holds_a_disjoint_class_clash() {
    let pipeline = pipeline(crate::support::in_memory_store_config());
    let store = pipeline.store();
    crate::support::load_past_the_pipeline(
        store,
        &format!("{PREFIXES}:A owl:disjointWith :B . :x a :A, :B ."),
    );
    assert_eq!(store.consistency().as_str(), "unknown");
    let report = store.rematerialise(Ruleset::Owl2Ql).expect("rebuild");
    assert_eq!(report.violations, 1);
    assert_eq!(report.consistency.verdict, "inconsistent");
    assert_eq!(store.consistency().as_str(), "inconsistent");
    assert!(store.is_quarantined());
    assert!(store.reasoning_is_current(Ruleset::Owl2Ql));
}

/// Spec: with assessment off, OWL 2 QL retains the closure's denials.
/// A guarded premise contributes to a clash only for a logical property.
#[test]
fn ql_assessment_off_keeps_denials_and_annotation_reading() {
    let cases = [
        (":A owl:disjointWith :B . :x a :A .", ":x a :B .", false),
        (
            ":p a owl:AsymmetricProperty . :x :p :y .",
            ":y :p :x .",
            false,
        ),
        (":p a owl:IrreflexiveProperty .", ":x :p :x .", true),
        (
            ":p owl:propertyDisjointWith :q . :x :q :y .",
            ":x :p :y .",
            false,
        ),
        ("", ":x a owl:Nothing .", false),
        (
            ":p rdfs:domain :A . :A owl:disjointWith :B . :x a :B .",
            ":x :p :y .",
            true,
        ),
        (
            ":p rdfs:range xsd:integer .",
            ":x :p \"abc\"^^xsd:integer .",
            true,
        ),
    ];
    let mut failures = Vec::new();
    for (schema, fact, annotation_control) in cases {
        let declarations: &[&str] = if annotation_control {
            &["", ":p a owl:AnnotationProperty ."]
        } else {
            &[""]
        };
        for &declaration in declarations {
            let pipeline = pipeline(crate::support::in_memory_store_config());
            insert(&pipeline, &format!("{schema} {declaration}")).expect("setup");
            let result = insert(&pipeline, fact);
            let expected = if declaration.is_empty() {
                matches!(
                    &result,
                    Err(MutationError::Rejected(rejection))
                        if rejection.kind == RejectKind::Inconsistent
                            && rejection.consistency.is_none()
                )
            } else {
                result.is_ok()
            };
            if !expected {
                failures.push(format!("{schema} {declaration} + {fact}: {result:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Spec: an unchecked OWL 2 QL marker can supply rows on an off open, and
/// the first read is capped even before the store registers its program.
#[test]
fn ql_assessment_off_caps_the_first_read_after_a_bare_open() {
    let dir = tempfile::tempdir().expect("directory");
    let config = || StoreConfig::on_disk(dir.path());
    {
        let pipeline = pipeline(config());
        insert(&pipeline, ":x a :A . :A rdfs:subClassOf :B .").expect("write");
    }
    let store = StoreService::new(config()).expect("open without rules");
    let answer = store
        .execute_query(&SparqlQueryRequest::all(format!(
            "{PREFIXES}ASK {{ :x a :B }}"
        )))
        .expect("read before registration");
    let json: serde_json::Value = serde_json::from_slice(&answer.payload).expect("result");
    assert_eq!(json["boolean"], true);
    let claim = answer.completeness.expect("a reasoning claim");
    assert_eq!(claim.as_str(), "sound-only");
    assert_eq!(claim.consistency_reason(), Some("consistency-not-assessed"));
    assert_eq!(store.consistency().as_str(), "unknown");
    assert!(!store.is_quarantined());
    store.use_reasoning_rules(Some(Ruleset::Owl2Ql.into()));
    assert!(store.reasoning_is_current(Ruleset::Owl2Ql));
    assert_eq!(store.consistency().as_str(), "not-assessed");
}

/// Spec: OWL 2 QL entailment on a matching built closure distinguishes a
/// proved rules clash from a premise whose consistency was skipped.
#[test]
fn ql_assessment_off_entailment_distinguishes_rules_clash_and_skipped_assessment() {
    use nrese_store::Entailment;

    let pipeline = pipeline(crate::support::in_memory_store_config());
    let store = pipeline.store();
    insert(&pipeline, ":x a :A .").expect("write");
    let result = store.entails(Ruleset::Owl2Ql, &[]);
    let error = result.expect_err("the clean premise is unassessed");
    assert!(
        error.to_string().contains("consistency not assessed"),
        "{error}"
    );

    crate::support::load_past_the_pipeline(
        store,
        &format!("{PREFIXES}:A owl:disjointWith :B . :x a :A, :B ."),
    );
    let error = store
        .entails(Ruleset::Owl2Ql, &[])
        .expect_err("the previous closure is stale");
    assert!(error.to_string().contains("rematerialise first"), "{error}");
    store.rematerialise(Ruleset::Owl2Ql).expect("rebuild");
    assert!(matches!(
        store.entails(Ruleset::Owl2Ql, &[]),
        Ok(Entailment::InconsistentPremise)
    ));
}
