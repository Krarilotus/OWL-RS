use std::sync::Arc;

use nrese_rdf::{
    BlankNode, NamedNode, Triple,
    vocab::{owl, rdf},
};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, rulesets::Ruleset};
use nrese_store::{
    Entailment, MutationCommand, MutationError, MutationPipeline, MutationTicket, RejectKind,
    Requester, SparqlQueryRequest, SparqlUpdateRequest, StoreConfig, StoreError, StoreService,
    UndecidedPolicy,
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

/// Spec (docs/spec/reasoning-semantics.md, the `owl2-ql` row: the rules read an annotation
/// property's statements as any property's): an annotation declaration changes nothing the
/// rules read, in the first load or on later edits. A first load using an irreflexive
/// annotation property on a self-edge is refused. Declaring `:note` an annotation property,
/// and removing the declaration again, keeps its domain inference and its irreflexive denial.
#[test]
fn ql_annotation_declarations_change_nothing_the_rules_read() {
    let pipe = pipeline(StoreConfig::in_memory());
    assert!(matches!(
        insert(
            &pipe,
            ":first a owl:AnnotationProperty, owl:IrreflexiveProperty ; rdfs:domain :Other . \
             :z :first :z .",
        ),
        Err(MutationError::Rejected(_))
    ));
    insert(
        &pipe,
        ":note a owl:IrreflexiveProperty ; rdfs:domain :Doc . :x :note :y .",
    )
    .expect("the first load");
    let ask = |pattern| {
        let answer = pipe
            .store()
            .execute_query_str(&format!("{PREFIXES}ASK {{ {pattern} }}"))
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&answer.payload).unwrap()["boolean"]
            .as_bool()
            .unwrap()
    };
    let self_edge_refused = || {
        matches!(
            insert(&pipe, ":x :note :x ."),
            Err(MutationError::Rejected(_))
        )
    };
    assert!(ask(":x a :Doc") && self_edge_refused(), "undeclared");
    insert(&pipe, ":note a owl:AnnotationProperty .").unwrap();
    assert!(ask(":x a :Doc") && self_edge_refused(), "declared");
    pipe.execute_update_str(&format!(
        "{PREFIXES}DELETE DATA {{ :note a owl:AnnotationProperty }}"
    ))
    .unwrap();
    assert!(
        ask(":x a :Doc") && self_edge_refused(),
        "declaration removed"
    );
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

/// Spec: with assessment off, OWL 2 QL retains the closure's denials even
/// under the policy that refuses undecided writes. They read an annotation property's
/// premises as any property's (docs/spec/reasoning-semantics.md, the `owl2-ql` row), so a
/// declaration of `:p` refuses the same facts.
#[test]
fn ql_assessment_off_keeps_denials_whatever_a_property_is_declared() {
    let ill_typed_literal = ":x :p \"abc\"^^xsd:integer .";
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
        (":p rdfs:range xsd:integer .", ill_typed_literal, true),
    ];
    let mut failures = Vec::new();
    for (schema, fact, also_declared) in cases {
        let declarations: &[&str] = if also_declared {
            &["", ":p a owl:AnnotationProperty ."]
        } else {
            &[""]
        };
        for &declaration in declarations {
            let pipeline = pipeline(StoreConfig {
                gates_undecided: UndecidedPolicy::Refuse,
                ..crate::support::in_memory_store_config()
            });
            insert(&pipeline, &format!("{schema} {declaration}")).expect("setup");
            let result = insert(&pipeline, fact);
            let expected = matches!(
                &result,
                Err(MutationError::Rejected(rejection))
                    if rejection.kind == RejectKind::Inconsistent
                        && rejection.consistency.is_none()
            );
            if !expected {
                failures.push(format!("{schema} {declaration} + {fact}: {result:?}"));
            } else if declaration.is_empty() && fact == ill_typed_literal {
                let run = pipeline.last_reasoning_run().expect("refused delta report");
                assert_eq!(run.consistency.verdict, "inconsistent", "{fact}");
                assert_eq!(
                    pipeline.store().consistency().as_str(),
                    "not-assessed",
                    "{fact}"
                );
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

fn membership(class: &str) -> Triple {
    Triple::new(
        NamedNode::new_unchecked("http://example.org/x"),
        rdf::TYPE,
        NamedNode::new_unchecked(format!("http://example.org/{class}")),
    )
}

/// Spec: the closure's positive proof suffices when OWL 2 QL assessment is off.
#[test]
fn ql_assessment_off_entailment_keeps_a_closure_proof() {
    let pipeline = pipeline(crate::support::in_memory_store_config());
    insert(&pipeline, ":x a :A . :A rdfs:subClassOf :B .").expect("write");
    let answer = pipeline
        .store()
        .entails(Ruleset::Owl2Ql, &[membership("B")]);
    assert_eq!(
        answer.expect("a proof in the closure"),
        Entailment::Entailed
    );
}

/// Spec: a failed lookup on a clean Off premise leaves entailment undecided.
#[test]
fn ql_assessment_off_entailment_leaves_a_missing_proof_undecided() {
    let pipeline = pipeline(crate::support::in_memory_store_config());
    insert(&pipeline, ":x a :A .").expect("write");
    let answer = pipeline
        .store()
        .entails(Ruleset::Owl2Ql, &[membership("B")]);
    assert!(
        matches!(&answer, Err(StoreError::Undecided(_)))
            && answer
                .unwrap_err()
                .to_string()
                .contains("consistency not assessed")
    );
}

/// Spec: Off keeps proofs by refutation and reports why an unrefuted conclusion is undecided.
#[test]
fn ql_assessment_off_entailment_refutes_an_opposite() {
    let pipe = pipeline(StoreConfig::in_memory());
    insert(&pipe, ":A owl:disjointWith :B . :x a :B . :y a :A .").unwrap();
    let complement_of_a = |subject| {
        let complement = BlankNode::new_unchecked("complement");
        [
            Triple::new(
                NamedNode::new_unchecked(subject),
                rdf::TYPE,
                complement.clone(),
            ),
            Triple::new(
                complement,
                owl::COMPLEMENT_OF,
                NamedNode::new_unchecked("http://example.org/A"),
            ),
        ]
    };
    let store = pipe.store();
    assert_eq!(
        store
            .entails(Ruleset::Owl2Ql, &complement_of_a("http://example.org/x"))
            .unwrap(),
        Entailment::Entailed
    );
    let answer = store.entails(Ruleset::Owl2Ql, &complement_of_a("http://example.org/y"));
    assert!(
        matches!(&answer, Err(StoreError::Undecided(why)) if why.contains("consistency not assessed")),
        "{answer:?}"
    );
}

/// Spec: a matching Off replica can look up a proof without attempting a refutation.
#[test]
fn ql_assessment_off_replica_entailment_uses_only_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = StoreConfig::on_disk(dir.path());
    {
        let primary = pipeline(config.clone());
        insert(&primary, ":x a :A . :A rdfs:subClassOf :B .").expect("write");
    }
    config.replica = true;
    let replica = StoreService::new(config).expect("open replica over the exact marker");
    assert_eq!(
        replica
            .entails(Ruleset::Owl2Ql, &[membership("B")])
            .unwrap(),
        Entailment::Entailed
    );
    assert!(matches!(
        replica.entails(Ruleset::Owl2Ql, &[membership("C")]),
        Err(StoreError::Undecided(_))
    ));
    let different = Triple::new(
        NamedNode::new_unchecked("http://example.org/x"),
        owl::DIFFERENT_FROM,
        NamedNode::new_unchecked("http://example.org/y"),
    );
    let refusal = replica.entails(Ruleset::Owl2Ql, &[different]);
    assert!(
        matches!(&refusal, Err(StoreError::Configuration(why)) if why.contains("available on the primary")),
        "{refusal:?}"
    );
}

/// Spec: entailment rejects a stale closure and reports an established rules clash.
#[test]
fn ql_assessment_off_entailment_requires_a_current_closure_and_reports_clashes() {
    let pipeline = pipeline(crate::support::in_memory_store_config());
    let store = pipeline.store();
    insert(&pipeline, ":x a :A .").expect("write");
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

/// Spec: both assessment settings compile the same `owl2-ql` program (the closure's checks
/// stay on beside the assessment), so the closure keeps its identity when the setting
/// changes: a store reopened with the other setting is current and serves without a rebuild.
/// A missing or name-only marker calls for settlement before serving, which gives the same
/// identity.
#[test]
fn ql_assessment_setting_reopen_keeps_the_closures_identity() {
    use nrese_store::QlConsistency::{Off, On};

    for marker in ["current", "missing", "name only"] {
        let dir = tempfile::tempdir().expect("directory");
        let config = |setting| StoreConfig::on_disk(dir.path()).with_ql_consistency(setting);
        let (original, initial_revision) = {
            let first = pipeline(config(On));
            insert(&first, ":x a :A . :A rdfs:subClassOf :B .").expect("seed");
            let store = first.store();
            assert_eq!(store.consistency().as_str(), "consistent");
            (
                store
                    .reasoning_state()
                    .expect("reasoning marker")
                    .fingerprint,
                store.current_revision(),
            )
        };
        let path = dir.path().join("reasoning.state");
        match marker {
            "missing" => std::fs::remove_file(path).expect("remove fixture marker"),
            "name only" => std::fs::write(path, "ruleset owl2-ql\n").expect("name-only marker"),
            _ => {}
        }
        for (step, (setting, verdict, label, next)) in [
            (Off, "not-assessed", "sound-only", ":y"),
            (On, "consistent", "complete", ":z"),
        ]
        .into_iter()
        .enumerate()
        {
            let pipe = pipeline(config(setting));
            let store = pipe.store();
            assert!(store.current_revision() >= initial_revision, "{marker}");
            // Only the first open after a missing or name-only marker has anything to settle.
            let current = marker == "current" || step > 0;
            assert_eq!(
                store.reasoning_is_current(Ruleset::Owl2Ql),
                current,
                "{marker}, {setting:?}"
            );
            if !current {
                store.rematerialise(Ruleset::Owl2Ql).expect("settlement");
            }
            assert_eq!(
                store.reasoning_state().unwrap().fingerprint,
                original,
                "{marker}, {setting:?}"
            );
            assert_eq!(store.consistency().as_str(), verdict, "{marker}");
            assert!(!store.is_quarantined(), "{marker}");
            for _ in 0..2 {
                let result = store
                    .execute_query(&SparqlQueryRequest::all(format!(
                        "{PREFIXES}ASK {{ :x a :B }}"
                    )))
                    .expect("settled read");
                let json: serde_json::Value = serde_json::from_slice(&result.payload).unwrap();
                assert_eq!(json["boolean"], true, "{marker}");
                assert_eq!(result.completeness.unwrap().as_str(), label, "{marker}");
            }
            insert(&pipe, &format!("{next} a :A .")).expect("next write");
            assert_eq!(store.consistency().as_str(), verdict, "{marker}");
        }
    }
}

/// Spec: an unchanged rules program restores a repair hold at open. Both settings compile
/// the same program, so a store the ranged datatype check holds, reopened with the
/// assessment on, needs no rebuild. With the assessment on, its verdict decides whether a
/// published store is held (docs/spec/reasoning-semantics.md, consistency): it reads the
/// ill-typed literal as `undecided`, so the store isn't held, at the open or after a rebuild,
/// though the rebuild's datatype check still finds the literal.
#[test]
fn ql_assessment_open_restores_or_settles_repair_holds() {
    use nrese_store::QlConsistency::{Off, On};

    for setting in [Off, On] {
        let dir = tempfile::tempdir().unwrap();
        let config = || StoreConfig::on_disk(dir.path()).with_ql_consistency(setting);
        let clash = match setting {
            Off => ":A owl:disjointWith :B . :x a :A, :B .",
            On => "[] a owl:AllDisjointClasses ; owl:members ( :A :B :C ) . :x a :A, :B .",
        };
        {
            let pipe = pipeline(config());
            crate::support::load_past_the_pipeline(pipe.store(), &format!("{PREFIXES}{clash}"));
            if setting == Off {
                assert_eq!(pipe.store().consistency().as_str(), "unknown");
            }
            let report = pipe.store().rematerialise(Ruleset::Owl2Ql).unwrap();
            if setting == On {
                assert_eq!(
                    report.violations, 0,
                    "the assessment alone found this clash"
                );
            } else {
                assert_eq!(report.violations, 1);
                assert_eq!(report.consistency.verdict, "inconsistent");
                assert_eq!(pipe.store().consistency().as_str(), "inconsistent");
                assert!(pipe.store().reasoning_is_current(Ruleset::Owl2Ql));
            }
            assert!(pipe.store().is_quarantined());
        }
        let reopened = StoreService::new(config()).unwrap();
        assert!(reopened.is_quarantined(), "{setting:?}");
        assert_eq!(
            reopened.consistency().as_str(),
            "inconsistent",
            "{setting:?}"
        );
        drop(reopened);
        if setting == On {
            let off = StoreService::new(StoreConfig::on_disk(dir.path())).unwrap();
            let result = off
                .execute_query(&SparqlQueryRequest::all(format!(
                    "{PREFIXES}ASK {{ :x a :A }}"
                )))
                .unwrap();
            assert_ne!(result.completeness.unwrap().as_str(), "complete");
        }
    }

    let dir = tempfile::tempdir().unwrap();
    {
        let pipe = pipeline(StoreConfig::on_disk(dir.path()));
        crate::support::load_past_the_pipeline(
            pipe.store(),
            &format!(
                "{PREFIXES}:d a owl:DatatypeProperty ; rdfs:range xsd:integer . :x :d \"abc\"^^xsd:integer ."
            ),
        );
        pipe.store().rematerialise(Ruleset::Owl2Ql).unwrap();
        assert!(pipe.store().is_quarantined());
    }
    let reopened = pipeline(StoreConfig::on_disk(dir.path()).with_ql_consistency(On));
    let store = reopened.store();
    assert!(store.reasoning_is_current(Ruleset::Owl2Ql));
    assert!(!store.is_quarantined(), "at open");
    let report = store.rematerialise(Ruleset::Owl2Ql).unwrap();
    assert_eq!(report.violations, 1, "the ranged datatype check");
    assert_eq!(report.consistency.verdict, "undecided");
    assert_eq!(store.consistency().as_str(), "undecided");
    assert!(!store.is_quarantined(), "after a rebuild");
}

/// Spec: startup, first and later writes, an explicit rebuild, recertification and
/// replica replay need no assessment work with the default policy.
#[test]
#[cfg(feature = "fault-points")]
fn ql_assessment_off_skips_work_and_retained_charge() {
    if std::env::var_os("NRESE_TEST_REQUIRE_SKIPPED_QL").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ql_consistency_setting_tests::ql_assessment_off_skips_work_and_retained_charge",
            ])
            .env("NRESE_TEST_REQUIRE_SKIPPED_QL", "1")
            .output()
            .expect("run with the assessment work witness");
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        return;
    }
    let dir = tempfile::tempdir().expect("directory");
    let image = tempfile::tempdir().expect("image directory");
    let follower = tempfile::tempdir().expect("directory");
    {
        let pipe = pipeline(StoreConfig::on_disk(dir.path()));
        insert(&pipe, ":x a :A . :A rdfs:subClassOf :B .").expect("first write");
        insert(&pipe, ":y a :A .").expect("ordinary write");
        let store = pipe.store();
        store.rematerialise(Ruleset::Owl2Ql).expect("rebuild");
        store.set_ql_rewriting(nrese_store::QlRewritingMode::Off);
        store.use_dl(true, false);
        store.use_dl(false, false);
        assert_eq!(store.consistency().as_str(), "not-assessed");
        store
            .replication_image(image.path())
            .expect("replica image");
    }
    nrese_store::image_backup::restore_image(image.path(), follower.path()).expect("restore image");
    let primary = pipeline(StoreConfig::on_disk(dir.path()));
    assert_eq!(primary.store().consistency().as_str(), "not-assessed");
    let replica = StoreService::new(StoreConfig {
        replica: true,
        ..StoreConfig::on_disk(follower.path()).with_ql_consistency(nrese_store::QlConsistency::On)
    })
    .expect("on replica open");
    assert_eq!(replica.consistency().as_str(), "unknown");
    insert(&primary, ":z a :A .").expect("upstream write");
    let after = replica.current_revision();
    let log = primary
        .store()
        .replication_log(after, 1 << 20)
        .expect("replica feed");
    replica
        .apply_replication_log(
            &log.frames,
            &nrese_store::LogExpectation {
                after,
                records: log.records as u64,
                last: log.last,
                terms: None,
            },
            &nrese_exec::stop::StopSource::new(None, None),
        )
        .expect("replay");
    let result = replica
        .execute_query(&SparqlQueryRequest::all(format!(
            "{PREFIXES}ASK {{ :z a :B }}"
        )))
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&result.payload).unwrap();
    assert_eq!(json["boolean"], true);
    assert_eq!(result.completeness.unwrap().as_str(), "not-certified");
}

/// Spec: catalogue startup keeps the primary's copied inferences for a
/// replica's secondary repository, even when its configuration disables reasoning.
#[test]
fn ql_catalogue_replica_keeps_its_secondarys_copied_inferences() {
    let primary_dir = tempfile::tempdir().unwrap();
    let primary = pipeline(
        StoreConfig::on_disk(primary_dir.path())
            .with_ql_consistency(nrese_store::QlConsistency::On),
    );
    insert(&primary, ":x a :A . :A rdfs:subClassOf :B .").unwrap();
    assert_eq!(primary.store().consistency().as_str(), "consistent");
    for mode in ["disabled", "rdfs"] {
        let image = tempfile::tempdir().unwrap();
        primary.store().replication_image(image.path()).unwrap();
        let replica_dir = tempfile::tempdir().unwrap();
        let secondary_dir = replica_dir.path().join("repositories/secondary");
        nrese_store::image_backup::restore_image(image.path(), &secondary_dir).unwrap();
        std::fs::write(
            secondary_dir.join("repository.json"),
            format!(r#"{{"reasoning":"{mode}"}}"#),
        )
        .unwrap();
        let default = StoreService::new(StoreConfig {
            replica: true,
            ..StoreConfig::on_disk(replica_dir.path())
        })
        .unwrap();
        let catalog = nrese_store::catalog::Catalog::open(
            default,
            ReasonerService::new(ReasonerConfig::for_mode(ReasoningMode::Owl2Ql)),
        )
        .unwrap();
        let repository = catalog.get("secondary").expect("secondary opens");
        assert!(!secondary_dir.join("reasoning.state").exists(), "{mode}");
        let pipe = repository.pipeline.read();
        let replica = pipe.store();
        let query = |store: &StoreService| {
            store
                .execute_query(&SparqlQueryRequest::all(format!(
                    "{PREFIXES}SELECT ?x {{ ?x a :B }} ORDER BY ?x"
                )))
                .unwrap()
                .payload
        };
        assert_eq!(replica.consistency().as_str(), "unknown", "{mode}");
        assert_eq!(
            replica.current_revision(),
            primary.store().current_revision(),
            "{mode}"
        );
        assert_eq!(query(replica), query(primary.store()), "{mode}");
        insert(&primary, &format!(":{mode} a :A .")).unwrap();
        let after = replica.current_revision();
        let log = primary.store().replication_log(after, 1 << 20).unwrap();
        replica
            .apply_replication_log(
                &log.frames,
                &nrese_store::LogExpectation {
                    after,
                    records: log.records as u64,
                    last: log.last,
                    terms: None,
                },
                &nrese_exec::stop::StopSource::new(None, None),
            )
            .unwrap();
        assert_eq!(replica.consistency().as_str(), "unknown", "{mode}");
        assert_eq!(
            replica.current_revision(),
            primary.store().current_revision(),
            "{mode}"
        );
        assert_eq!(query(replica), query(primary.store()), "{mode}");
    }
}
