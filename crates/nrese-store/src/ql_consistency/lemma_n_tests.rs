use super::*;
use crate::{ConsistencyStatus, MutationPipeline, StoreError};
use nrese_engine::{QuadPattern, ReadModel};
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, rulesets::Ruleset};

const RULES: Ruleset = Ruleset::Owl2Ql;
const SPARQL_PREFIX: &str = "PREFIX : <http://example.com/> \
    PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
    PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>";
const SAME: &str = ":A a owl:Class . :a a owl:NamedIndividual, :A ; owl:sameAs :b . \
    :b a owl:NamedIndividual .";

fn asserted(store: &StoreService, data: &str) {
    let mut tx = store.engine().transaction();
    for quad in raw_quads(data) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
}

fn store(config: StoreConfig, data: &str) -> Arc<StoreService> {
    let store = Arc::new(StoreService::new(config).unwrap());
    asserted(&store, data);
    store.rematerialise(RULES).unwrap();
    store
}

fn pipeline(store: &Arc<StoreService>) -> MutationPipeline {
    MutationPipeline::new(
        Arc::clone(store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Ql,
        ))),
    )
}

fn report(store: &StoreService) -> ConsistencyStatus {
    store.publication_report().claim.consistency()
}

fn attached(at: &Snapshot) -> &singleton::BoundModel {
    let ql = crate::service::ReadBasis::of(at)
        .unwrap()
        .ql
        .as_ref()
        .unwrap();
    let Decision::Singleton(bound) = &ql.decision else {
        panic!("expected a checked singleton");
    };
    assert!(singleton::replay::verifies(at, bound));
    bound
}

fn matches_fresh(at: &Snapshot) {
    let ql = crate::service::ReadBasis::of(at)
        .unwrap()
        .ql
        .as_ref()
        .unwrap();
    let fresh = decide(
        at,
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &ql.unresolved,
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap();
    ql.assert_fresh(&fresh);
    attached(at);
}

/// An empty nominal denotes bottom, including as the filler that an assertion requires.
/// An explicitly nonempty nominal permits the singleton interpretation.
#[test]
fn lemma_n_empty_enumerations_follow_mapping() {
    for data in [
        ":C a owl:Class ; owl:oneOf rdf:nil . :x a owl:NamedIndividual, :C .",
        ":p a owl:ObjectProperty . :x a owl:NamedIndividual, \
          [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom \
            [ a owl:Class ; owl:oneOf rdf:nil ] ] .",
        ":d a owl:DatatypeProperty . :x a owl:NamedIndividual, \
          [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom \
            [ a rdfs:Datatype ; owl:oneOf rdf:nil ] ] .",
    ] {
        assert_ne!(assess(data).verdict(), Verdict::Consistent, "{data}");
    }
    let nonempty = ":C a owl:Class ; owl:oneOf (:y) . \
        :x a owl:NamedIndividual, :C . :y a owl:NamedIndividual .";
    assert_eq!(assess(nonempty).verdict(), Verdict::Consistent);

    use nrese_owl::{Axiom, ClassExpr, DataRange, ExprId, ObjProp, Ontology, RangeId};
    let at = dataset([":x a owl:NamedIndividual ."]);
    let x = at
        .lookup(NamedNodeRef::new_unchecked("http://example.com/x").into())
        .unwrap()
        .raw();
    for empty in [ClassExpr::OneOf(vec![]), ClassExpr::Or(vec![])] {
        let mut typed = Ontology::default();
        let empty = ExprId(typed.classes.intern(empty));
        let outer = ExprId(
            typed
                .classes
                .intern(ClassExpr::Some(ObjProp::Named(x), empty)),
        );
        typed.axioms.push(Axiom::ClassAssertion(outer, x));
        assert!(
            singleton::check(
                &typed,
                &at,
                &Omissions::default(),
                &OwlValues,
                &Arc::new(Budget::unlimited()),
                &|| false,
            )
            .unwrap()
            .is_none()
        );
    }
    let mut typed = Ontology::default();
    let empty = RangeId(typed.ranges.intern(DataRange::OneOf(vec![])));
    let outer = ExprId(typed.classes.intern(ClassExpr::DataSome(x, empty)));
    typed.axioms.push(Axiom::ClassAssertion(outer, x));
    assert!(
        singleton::check(
            &typed,
            &at,
            &Omissions::default(),
            &OwlValues,
            &Arc::new(Budget::unlimited()),
            &|| false,
        )
        .unwrap()
        .is_none()
    );
}

/// Adding an inert annotation preserves the model and changes its asserted publication.
#[test]
fn lemma_n_annotation_write_rebinds_recipe() {
    let store = store(StoreConfig::in_memory(), SAME);
    let before = store.engine().snapshot();
    pipeline(&store)
        .execute_update_str(&format!(
            r#"{SPARQL_PREFIX} INSERT DATA {{ :a rdfs:label "a" }}"#
        ))
        .unwrap();
    let after = store.engine().snapshot();
    assert_eq!(report(&store), ConsistencyStatus::Consistent);
    assert_ne!(before.asserted_identity(), after.asserted_identity());
    assert_eq!(
        after.len_in(ReadModel::Asserted),
        before.len_in(ReadModel::Asserted) + 1
    );
    let (old, new) = (attached(&before), attached(&after));
    assert!(singleton::replay::shares_recipe(old, new));
    assert!(!singleton::replay::verifies(&after, old));
    matches_fresh(&after);
}

/// Rebuilding exact RDF content in another term order and reopening it preserves its model.
#[test]
fn lemma_n_binding_replays_across_publication_paths() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = StoreConfig::on_disk(dir.path());
    config.process_memory_bytes = crate::ProcessMemory::Bytes(0);
    let assertions = format!(
        "{SAME} :B a owl:Class . :q a owl:DatatypeProperty ; rdfs:subPropertyOf :d .
         :d a owl:DatatypeProperty ; rdfs:range xsd:integer .
         _:requiredA a owl:Restriction ; owl:onProperty :q ; owl:someValuesFrom xsd:integer .
         _:requiredB a owl:Restriction ; owl:onProperty :q ; owl:someValuesFrom xsd:integer .
         :A rdfs:subClassOf _:requiredA . :B rdfs:subClassOf _:requiredB ."
    );
    let mut reversed = raw_quads(&assertions);
    let first = Arc::new(StoreService::new(StoreConfig::in_memory()).unwrap());
    let mut tx = first.engine().transaction();
    for quad in &reversed {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    first.rematerialise(RULES).unwrap();
    let second = StoreService::new(config.clone()).unwrap();
    reversed.reverse();
    let mut tx = second.engine().transaction();
    for quad in reversed {
        tx.insert(quad.as_ref());
    }
    let reserved = tx.asserted_identity_after();
    let read = tx.pending_snapshot();
    assert_eq!(
        read.len_in(ReadModel::Asserted),
        tx.pending_snapshot()
            .quads_for_pattern_in(ReadModel::Asserted, &QuadPattern::all())
            .count() as u64
    );
    let pending_model = |at: &Snapshot| {
        let mut ql = decide(
            at,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        ql.bind(reserved);
        ql
    };
    let before_interning = pending_model(&read);
    tx.intern(NamedNodeRef::new_unchecked("http://example.com/unrelated").into());
    let after_interning = pending_model(&tx.pending_snapshot());
    before_interning.assert_fresh(&after_interning);
    tx.commit().unwrap();
    assert_eq!(second.engine().snapshot().asserted_identity(), reserved);
    second.rematerialise(RULES).unwrap();
    second.settle().unwrap();
    drop(second);
    let reopened = StoreService::new(config).unwrap();
    let original = first.engine().snapshot();
    assert_eq!(
        report(&first),
        ConsistencyStatus::Consistent,
        "{:?}",
        crate::service::ReadBasis::ql_at(&original)
            .unwrap()
            .omissions,
    );
    assert_eq!(report(&reopened), ConsistencyStatus::Consistent);
    let restored = reopened.engine().snapshot();
    assert_eq!(
        singleton::replay::manifest(&original),
        singleton::replay::manifest(&restored)
    );
    assert!(singleton::replay::same_recipe(
        attached(&original),
        attached(&restored)
    ));
    assert!(!singleton::replay::verifies(&restored, attached(&original)));

    let bulk = StoreService::new(StoreConfig::in_memory()).unwrap();
    let input = dir.path().join("assertions.nt");
    let rows = singleton::replay::manifest(&original)
        .into_iter()
        .collect::<Vec<_>>();
    std::fs::write(&input, rows.join("\n")).unwrap();
    bulk.bulk_load(&crate::BulkLoadRequest {
        files: vec![input],
        replace: false,
        graph: crate::GraphTarget::DefaultGraph,
        invalid: Some(crate::InvalidStatements::Strict),
    })
    .unwrap();
    bulk.rematerialise(RULES).unwrap();
    let bulk_at = bulk.engine().snapshot();
    attached(&bulk_at);
    assert_eq!(
        bulk_at.len_in(ReadModel::Asserted),
        original.len_in(ReadModel::Asserted)
    );

    let old = first.engine().snapshot();
    pipeline(&first)
        .execute_update_str(&format!("{SPARQL_PREFIX} DELETE DATA {{ :a a :A }}"))
        .unwrap();
    let deleted = first.engine().snapshot();
    assert_ne!(old.asserted_identity(), deleted.asserted_identity());
    assert!(singleton::replay::shares_recipe(
        attached(&old),
        attached(&deleted)
    ));
    matches_fresh(&deleted);

    let imported = store(
        StoreConfig::in_memory(),
        &format!("{SAME} :root a owl:Ontology ; owl:imports :dep . :dep a owl:Ontology ."),
    );
    let old = imported.engine().snapshot();
    let writer = pipeline(&imported);
    writer
        .execute_update_str(&format!(
            "{SPARQL_PREFIX} DELETE DATA {{ :dep a <http://www.w3.org/2002/07/owl#Ontology> }}; \
             INSERT DATA {{ :replacement a <http://www.w3.org/2002/07/owl#Ontology> ; \
                <http://www.w3.org/2002/07/owl#versionIRI> :dep }}"
        ))
        .unwrap();
    let replaced = imported.engine().snapshot();
    assert!(!singleton::replay::same_recipe(
        attached(&old),
        attached(&replaced)
    ));
    matches_fresh(&replaced);
}

/// The chosen singleton certifies consistency. A named-class miss or an unrefuted
/// opposite requires an exact basis to give a negative answer.
#[test]
fn lemma_n_entailment_requires_exact_basis() {
    let same = store(StoreConfig::in_memory(), SAME);
    let class = raw_quads(":b a :A .").remove(0).into();
    let answer = same.entails(RULES, &[class]);
    assert_eq!(report(&same), ConsistencyStatus::Consistent);
    assert!(
        matches!(answer, Err(StoreError::Undecided(_))),
        "{answer:?}"
    );

    let axiom = ":A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; \
        owl:allValuesFrom xsd:integer ] .";
    let base = ":A a owl:Class . :d a owl:DatatypeProperty . :a a owl:NamedIndividual, :A .";
    let conclusion = raw_quads(
        r#"[] a owl:NegativePropertyAssertion ; owl:sourceIndividual :a ;
           owl:assertionProperty :d ; owl:targetValue "x" ."#,
    )
    .into_iter()
    .map(nrese_rdf::Triple::from)
    .collect::<Vec<_>>();
    let universal = store(StoreConfig::in_memory(), &format!("{base} {axiom}"));
    assert_eq!(report(&universal), ConsistencyStatus::Consistent);
    let answer = universal.entails(RULES, &conclusion);
    assert!(
        matches!(answer, Err(StoreError::Undecided(_))),
        "{answer:?}"
    );
    let exact = store(StoreConfig::in_memory(), base);
    assert_eq!(
        exact.entails(RULES, &conclusion).unwrap(),
        crate::Entailment::NotEntailed
    );
}

/// Both graph copies and value aliases support the same single functional row.
#[test]
fn lemma_n_alias_supports_match_fresh() {
    let store = store(
        StoreConfig::in_memory(),
        r#":q a owl:DatatypeProperty ; owl:equivalentProperty :d .
           :d a owl:DatatypeProperty, owl:FunctionalProperty ; rdfs:range xsd:integer .
           :b a owl:NamedIndividual ; :d "1.0"^^xsd:decimal ."#,
    );
    let writer = pipeline(&store);
    writer
        .execute_update_str(&format!(
            r#"{SPARQL_PREFIX}
        INSERT DATA {{ GRAPH :g1 {{ :a :q "01"^^xsd:integer }}
                      GRAPH :g2 {{ :a :q "01"^^xsd:integer }} }}"#
        ))
        .unwrap();
    matches_fresh(&store.engine().snapshot());
    for change in [
        r#"DELETE DATA { GRAPH :g1 { :a :q "01"^^xsd:integer } }"#,
        r#"DELETE DATA { GRAPH :g2 { :a :q "01"^^xsd:integer } }"#,
        r#"DELETE DATA { :b :d "1.0"^^xsd:decimal }; INSERT DATA { :c :d "2"^^xsd:integer }"#,
    ] {
        writer
            .execute_update_str(&format!("{SPARQL_PREFIX} {change}"))
            .unwrap();
        assert_eq!(report(&store), ConsistencyStatus::Consistent, "{change}");
        matches_fresh(&store.engine().snapshot());
    }
    let revision = store.current_revision();
    assert!(
        writer
            .execute_update_str(&format!(r#"{SPARQL_PREFIX} INSERT DATA {{ :a :q "x" }}"#))
            .is_err()
    );
    assert_eq!(store.current_revision(), revision);
    matches_fresh(&store.engine().snapshot());

    let bad = raw_quads(r#":c :q "x" ."#).pop().unwrap();
    let at = store.engine().snapshot();
    let bound = crate::service::ReadBasis::ql_at(&at).unwrap();
    let mut tx = store.engine().transaction();
    assert!(tx.insert(bad.as_ref()));
    let budget = Budget::unlimited();
    let imports = BTreeSet::new();
    let reading = || Binding {
        budget: &budget,
        unresolved: &imports,
        custom_rules: false,
    };
    let check = |base: &QlAssessment, tx: &nrese_engine::Transaction<'_>| {
        let publication = tx.asserted_identity_after();
        let result = base.maintain(tx, publication, &|| false).unwrap();
        let mut fresh = decide(&tx.pending_snapshot(), reading(), &|| false).unwrap();
        fresh.bind(publication);
        if let Some(maintained) = result {
            maintained.assert_fresh(&fresh);
        }
        fresh
    };
    let failed = check(bound, &tx);
    assert_eq!(failed.verdict(), Verdict::Inconsistent);
    tx.commit().unwrap();
    let mut tx = store.engine().transaction();
    assert!(tx.remove(bad.as_ref()));
    let repaired = check(&failed, &tx);
    assert_eq!(repaired.verdict(), Verdict::Consistent);
    tx.commit().unwrap();

    let alias = r#":q a owl:DatatypeProperty ; rdfs:subPropertyOf :d .
        :d a owl:DatatypeProperty, owl:FunctionalProperty .
        :a :q "01"^^xsd:integer ; :d "1"^^xsd:integer ."#;
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    asserted(&store, alias);
    let mut tx = store.engine().transaction();
    let read = tx.pending_snapshot();
    let term = read
        .lookup(raw_quads(r#":a :q "01"^^xsd:integer ."#)[0].object.as_ref())
        .unwrap()
        .raw();
    let evidence = ValueWithMissingRead {
        term,
        missing_membership: None,
        missing_identity: true,
    };
    let before = decide_with_evidence(&read, reading(), &|| false, &evidence).unwrap();
    assert_eq!(before.verdict(), Verdict::Undecided);
    assert!(before.omissions.values.contains_key(&term));
    assert!(tx.remove(raw_quads(r#":a :q "01"^^xsd:integer ."#)[0].as_ref()));
    let final_at = tx.pending_snapshot();
    let after = decide_with_evidence(&final_at, reading(), &|| false, &evidence).unwrap();
    assert_eq!(after.verdict(), Verdict::Consistent);
    after.assert_fresh(&decide(&final_at, reading(), &|| false).unwrap());
}

/// The singleton clears the consistency reason; policy still applies if a
/// later assertion makes the full-reading check unable to establish a model.
#[test]
fn lemma_n_write_disposition() {
    use crate::mutation::{MutationError, RejectKind, UndecidedPolicy};
    let axioms = ":A a owl:Class ; rdfs:subClassOf [ a owl:Restriction ;
        owl:onProperty :d ; owl:allValuesFrom xsd:integer ] .
        :d a owl:DatatypeProperty . :a a owl:NamedIndividual, :A .";
    for policy in [UndecidedPolicy::Mark, UndecidedPolicy::Refuse] {
        let mut config = StoreConfig::in_memory();
        config.gates_undecided = policy;
        let store = store(config, axioms);
        let writer = pipeline(&store);
        writer
            .execute_update_str(&format!(
                r#"{SPARQL_PREFIX} INSERT DATA {{ :a rdfs:label "a" }}"#
            ))
            .unwrap();
        let before = store.engine().snapshot();
        let result =
            writer.execute_update_str(&format!(r#"{SPARQL_PREFIX} INSERT DATA {{ :a :d "x" }}"#));
        match policy {
            UndecidedPolicy::Mark => {
                result.unwrap();
                assert!(matches!(
                    report(&store),
                    ConsistencyStatus::Undecided { .. }
                ));
            }
            UndecidedPolicy::Refuse => {
                let Err(MutationError::Rejected(rejection)) = result else {
                    panic!("expected an undecided refusal, got {result:?}");
                };
                assert!(matches!(rejection.kind, RejectKind::Undecided(_)));
                let still = store.engine().snapshot();
                assert_eq!(before.asserted_identity(), still.asserted_identity());
                assert!(singleton::replay::shares_recipe(
                    attached(&before),
                    attached(&still)
                ));
            }
        }
    }
}

include!("lemma_n_matrix_tests.rs");
