//! Dictionary lifecycle V1's store guards for the DL source
//! helpers.

use std::sync::Arc;

use nrese_exec::Budget;

use crate::dl::bounds::upper_facts;
use crate::{StoreConfig, StoreError, StoreService};

/// Spec: reasoning-semantics.md §§117–131. Folding keeps the names, roles, datatypes and ordered
/// diagnostics the stored reader decides, including a malformed statement's literal. Reified
/// mains are matched against the assertion union after pending inserts and deletes.
#[test]
fn folded_evidence_agrees_with_the_stored_ontology() {
    use nrese_owl::profile::{of_ontology, premise, signature};
    use nrese_owl::{Axiom, Diagnostic};
    use nrese_rdf::{NamedNode, Quad};

    let cases = [
        (
            "reification, reserved names, facets, punning and literal witness",
            r#"
            :a a :C, owl:Nothing ; :p :b, owl:Thing, "bad"^^xsd:integer ;
               :q "2026-01-01"^^xsd:date ; :r :b .
            :p a :C ; :p :b .
            _:typed a owl:Axiom ; owl:annotatedSource :a ;
                    owl:annotatedProperty :p ; owl:annotatedTarget :b .
            :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ;
                 owl:someValuesFrom [ a rdfs:Datatype ;
                     owl:onDatatype xsd:integer ;
                     owl:withRestrictions ( [ xsd:minInclusive 0 ] ) ] ] .
            GRAPH :schema {
              :p a owl:ObjectProperty, owl:FunctionalProperty .
              :q a owl:DatatypeProperty . :a :p :b .
            }"#,
        ),
        (
            "two properties between blank nodes",
            "_:a :p _:b ; :q _:b .",
        ),
        (
            "declaration in a later graph",
            "GRAPH :data { :x :p :y . } GRAPH :schema { :p a owl:ObjectProperty . }",
        ),
        (
            "annotation and data use across graphs",
            r#"GRAPH :schema { :p a owl:AnnotationProperty . :h a owl:Ontology ; :p "note" . }
               GRAPH :data { :p a owl:DatatypeProperty . :x :p 42 . }"#,
        ),
        (
            "one name used as a class and datatype",
            r#":D a owl:Class, rdfs:Datatype . :x a :D ; :p "a"^^:D .
               :p a owl:DatatypeProperty . :p rdfs:range :D ."#,
        ),
        (
            "built-in object and data properties",
            ":x a :C ; owl:topObjectProperty :y ; owl:bottomObjectProperty :y ;
                 owl:topDataProperty 1 ; owl:bottomDataProperty 1 .",
        ),
    ];
    let diagnostic_text = |o: &nrese_owl::ReadView| {
        o.diagnostics
            .iter()
            .map(|d| {
                (
                    d.describe(&|t| t.to_string()),
                    d.is_fatal(),
                    d.reads_otherwise(),
                    d.joins_kinds(),
                )
            })
            .collect::<Vec<_>>()
    };
    let reified = |o: &nrese_owl::ReadView| {
        o.axioms
            .iter()
            .zip(&o.sources)
            .filter(|(axiom, sources)| {
                matches!(axiom, Axiom::ObjectPropertyAssertion(..)) && sources.len() == 2
            })
            .count()
    };
    for (index, (label, data)) in cases.into_iter().enumerate() {
        let store = StoreService::new(StoreConfig::in_memory()).unwrap();
        store
            .update_str_ungated(&format!(
                "PREFIX : <urn:fold:>
                 PREFIX owl: <http://www.w3.org/2002/07/owl#>
                 PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
                 PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
                 INSERT DATA {{ {data} }}"
            ))
            .unwrap();
        super::intern_system_vocabulary(store.engine()).unwrap();
        let snapshot = store.engine().snapshot();
        let treatments = Default::default();
        let stored = super::read_snapshot(&snapshot, &treatments, &|| false).unwrap();
        let folded = super::fold_snapshot(
            &snapshot,
            &treatments,
            Some(|id, decode| {
                super::super::query::is_ill_typed(id, decode, &mut |_, _| Ok(())).expect("no stop")
            }),
            &|| false,
        )
        .unwrap();
        let expected = super::super::query::ill_typed(&snapshot, &|| false, None)
            .unwrap()
            .map(nrese_engine::TermId::raw);
        assert_eq!(folded.ill_typed, expected, "{label}");
        let folded = folded.ontology;
        assert_eq!(
            diagnostic_text(&folded),
            diagnostic_text(&stored),
            "{label}"
        );
        assert_eq!(
            folded.named_individuals(),
            stored.named_individuals(),
            "{label}"
        );
        assert_eq!(folded.data, stored.data, "{label}");
        assert_eq!(of_ontology(&folded), of_ontology(&stored), "{label}");
        assert_eq!(premise(&folded), premise(&stored), "{label}");
        let (folded_signature, stored_signature) = (signature(&folded), signature(&stored));
        assert_eq!(folded_signature.names, stored_signature.names, "{label}");
        assert_eq!(
            folded_signature.classes, stored_signature.classes,
            "{label}"
        );
        assert_eq!(
            folded_signature.objects, stored_signature.objects,
            "{label}"
        );
        assert_eq!(folded_signature.data, stored_signature.data, "{label}");
        assert_eq!(
            folded_signature.annotations, stored_signature.annotations,
            "{label}"
        );
        if index == 0 {
            assert!(
                expected.is_some(),
                "the left-out statement contains an ill-typed value"
            );
            let skipped = super::fold_snapshot(&snapshot, &treatments, None, &|| false).unwrap();
            assert_eq!(skipped.ill_typed, None, "the caller requested no witness");
            assert!(
                folded
                    .diagnostics
                    .iter()
                    .any(|d| matches!(d, Diagnostic::Reserved { .. }))
            );
            assert!(folded.axioms.len() < stored.axioms.len());
            assert_eq!(reified(&stored), 1);
            assert_eq!(reified(&folded), 1);
        }
    }

    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated(
            "PREFIX : <urn:fold:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
             INSERT DATA {
                 :p a owl:ObjectProperty .
                 _:old a owl:Axiom ; owl:annotatedSource :a ;
                     owl:annotatedProperty :p ; owl:annotatedTarget :old .
                 _:new a owl:Axiom ; owl:annotatedSource :a ;
                     owl:annotatedProperty :p ; owl:annotatedTarget :new .
                 GRAPH :data { :a :p :old . }
             }",
        )
        .unwrap();
    super::intern_system_vocabulary(store.engine()).unwrap();
    let mut tx = store.engine().transaction();
    let node = |name| NamedNode::new_unchecked(format!("urn:fold:{name}"));
    let main = |target| Quad::new(node("a"), node("p"), node(target), node("data"));
    assert!(tx.remove(main("old").as_ref()));
    assert!(tx.insert(main("new").as_ref()));

    let treatments = Default::default();
    let stored = super::read_pending(&tx, &treatments, &|| false).unwrap();
    let folded = super::fold_pending(&tx, &treatments, None, &|| false)
        .unwrap()
        .ontology;
    assert_eq!(
        diagnostic_text(&folded),
        diagnostic_text(&stored),
        "pending readers must diagnose the deleted reified main"
    );
    assert!(matches!(
        folded.diagnostics.as_slice(),
        [Diagnostic::Malformed { .. }]
    ));
    assert_eq!(premise(&folded), premise(&stored));
    let term = |name| tx.lookup(node(name).as_ref().into()).unwrap().raw();
    let inserted = Axiom::ObjectPropertyAssertion(term("p"), term("a"), term("new"));
    let mut assertions =
        folded.axioms_where(|axiom| matches!(axiom, Axiom::ObjectPropertyAssertion(..)));
    assert_eq!(assertions.next(), Some(&inserted));
    assert_eq!(assertions.next(), None);
}

/// The U1 a cold read keeps holds valid names until the next commit. Its red is the
/// mutant that gives U1's names a private vocabulary: the
/// window is between the cold read and the next commit, and terms appended there (an aborted
/// writer's stay in the dictionary) take the next ids.
///
/// - Input: a store with an existential axiom written without the gates (no commit interned
///   U1's names); a cold read that keeps U1; a writer that interns two new terms and is dropped
///   (no commit); then the kept U1 and U1 afresh, at the same revision.
/// - Expected: the revision unchanged; the kept U1 equals U1 afresh, and neither names the
///   aborted writer's terms or an undecoded `#id`.
#[test]
fn the_kept_cold_upper_bound_survives_an_aborted_writers_terms() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated(
            "PREFIX : <urn:test:> PREFIX owl: <http://www.w3.org/2002/07/owl#>
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
             INSERT DATA { :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ;
                 owl:someValuesFrom :B ] . :a a :A . }",
        )
        .unwrap();
    let cold = upper_facts(&store, false).expect("the cold read keeps U1");
    let revision = store.current_revision();
    let mut aborted = store.engine().transaction();
    for name in ["urn:test:aborted1", "urn:test:aborted2"] {
        let node = nrese_rdf::NamedNode::new_unchecked(name);
        aborted.insert(
            nrese_rdf::Quad::new(
                node.clone(),
                node.clone(),
                node,
                nrese_rdf::GraphName::DefaultGraph,
            )
            .as_ref(),
        );
    }
    drop(aborted);
    assert_eq!(store.current_revision(), revision, "no commit");
    let kept = upper_facts(&store, false).expect("the kept U1");
    let afresh = upper_facts(&store, true).expect("U1 afresh");
    let wrong: Vec<&String> = cold
        .iter()
        .chain(&kept)
        .chain(&afresh)
        .flatten()
        .filter(|t| t.starts_with('#') || t.contains("aborted"))
        .collect();
    assert!(
        wrong.is_empty(),
        "undecoded or the aborted writer's: {wrong:?}"
    );
    assert_eq!(kept, cold, "the kept U1, read again");
    assert_eq!(kept, afresh, "the kept U1 is U1 afresh");
}

/// The bounded-prefix precondition, checked where a DL request opens its private
/// transaction.
///
/// - Input: a published snapshot of another store's engine.
/// - Expected: in a debug build, opening the request's private transaction against it panics
///   with the precondition's message (the ids would be compared across dictionaries).
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "is a prefix of its vocabulary")]
fn a_private_transaction_refuses_another_engines_published_input() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let other = StoreService::new(StoreConfig::in_memory()).unwrap();
    let foreign = other.engine().snapshot();
    let _ = super::private_over(store.engine(), &foreign, Arc::new(Budget::unlimited()));
}

/// The same precondition, its own engine: an earlier snapshot of the same engine is accepted.
#[test]
fn a_private_transaction_takes_its_engines_earlier_snapshot() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let earlier = store.engine().snapshot();
    let tx = super::private_over(store.engine(), &earlier, Arc::new(Budget::unlimited()));
    assert!(tx.extends(&earlier));
}

/// At the error's owner: an engine memory refusal converts to the memory limit's
/// class, any other engine error to an engine error.
#[test]
fn an_engine_memory_refusal_is_the_store_memory_limit() {
    let exceeded = nrese_exec::BudgetExceeded {
        limit: 0,
        requested: 1,
        used: 0,
        shared: false,
        unread: false,
        for_held: false,
        rows: None,
    };
    let refused = StoreError::from(nrese_engine::EngineError::MemoryLimit(exceeded));
    assert!(refused.is_memory_limit(), "{refused:?}");
    let other = StoreError::from(nrese_engine::EngineError::Corruption("x".to_owned()));
    assert!(
        matches!(other, StoreError::Engine(_)) && !other.is_memory_limit(),
        "{other:?}"
    );
}

/// A private transaction's refusal is the request's memory limit.
///
/// - Input: a DL request's private transaction with no room; the fresh names resolved in it.
/// - Expected: `resolve` gives `Err`, classified as the memory limit (not an engine error, not
///   "missing on a replica"); a replica's missing term stays `Ok(None)`.
#[test]
fn a_refused_dl_name_is_the_memory_limit_not_a_missing_one() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let snapshot = store.engine().snapshot();
    let tx = super::private_over(store.engine(), &snapshot, Arc::new(Budget::new(0)));
    let iri = super::fresh_iri(0);
    let term: nrese_rdf::TermRef<'_> = nrese_rdf::NamedNodeRef::new_unchecked(&iri).into();
    let refused: StoreError = super::resolve(false, &tx, term).unwrap_err();
    assert!(refused.is_memory_limit(), "{refused:?}");
    assert!(matches!(super::resolve(true, &tx, term), Ok(None)));
}
