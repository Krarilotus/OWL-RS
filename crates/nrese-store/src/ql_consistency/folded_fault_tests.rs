use super::*;
use crate::ql_consistency::tests::PREFIXES;
use nrese_rdf_io::{RdfFormat, RdfParser};
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Readings,
    Vocabulary,
    GraphSources,
    Admission,
    ReplayGuard,
    Singleton,
    UnresolvedImport,
    InvalidLiteral,
    CustomRules,
}

thread_local! {
    static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
}

/// Allow the reference comparison to see deliberately damaged classifier inputs.
#[cfg(debug_assertions)]
pub(super) fn changed_classifier_inputs() -> bool {
    matches!(FAULT.get(), Some(Fault::Readings | Fault::Vocabulary))
}

pub(super) fn ontology(mut ontology: Ontology) -> Ontology {
    if FAULT.get() == Some(Fault::GraphSources) {
        let at = ontology
            .axioms
            .iter()
            .zip(&ontology.sources)
            .position(|(axiom, sources)| {
                matches!(axiom, Axiom::ClassAssertion(..)) && sources.len() == 2
            })
            .expect("a reified membership with two graph suppliers");
        ontology.sources[at].pop();
    }
    ontology
}

pub(super) fn before_collect(inputs: &mut StoreWide) {
    match FAULT.get() {
        Some(Fault::Readings) => {
            let empty = crate::ql_consistency::tests::dataset([""]);
            inputs.context =
                source::fold_snapshot_with_context(&empty, &Treatments::default(), &|| false)
                    .unwrap()
                    .context
                    .unwrap();
        }
        Some(Fault::Vocabulary) => inputs.vocabulary.rdf_type = None,
        Some(Fault::UnresolvedImport) => inputs.unresolved.clear(),
        Some(Fault::InvalidLiteral) => inputs.invalid = None,
        Some(Fault::CustomRules) => inputs.custom_rules = false,
        _ => {}
    }
}

pub(super) fn after_collect(inputs: &mut StoreWide) {
    match FAULT.get() {
        Some(Fault::Admission) => inputs.admission.reading.premises.clear(),
        Some(Fault::ReplayGuard) => inputs.guard = Guard::default(),
        Some(Fault::Singleton) => inputs.singleton = Err(Decline::Values),
        _ => {}
    }
}

#[test]
fn the_stored_reference_detects_lost_inputs() {
    let denial = ":A a owl:Class ; rdfs:subClassOf owl:Nothing . :a a :A .";
    let two_graphs = ":A a owl:Class ; rdfs:subClassOf owl:Nothing . :a a :A .
         [ a owl:Axiom ; owl:annotatedSource :b ; owl:annotatedProperty rdf:type ;
           owl:annotatedTarget :A ] .
         :g1 { :b a :A . } :g2 { :b a :A . }";
    let singleton = ":p a owl:DatatypeProperty, owl:FunctionalProperty . :a :p 1 .";
    let config = crate::StoreConfig::in_memory();
    let budget = Budget::unlimited();
    for (fault, body) in [
        (Fault::Readings, denial),
        (Fault::Vocabulary, denial),
        (Fault::GraphSources, two_graphs),
        (Fault::Admission, denial),
        (Fault::ReplayGuard, denial),
        (Fault::Singleton, singleton),
        (
            Fault::UnresolvedImport,
            ":o a owl:Ontology ; owl:imports :missing .",
        ),
        (
            Fault::InvalidLiteral,
            ":note rdfs:label \"no\"^^xsd:boolean .",
        ),
        (Fault::CustomRules, ":A a owl:Class . :a a :A ."),
    ] {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in RdfParser::from_format(RdfFormat::TriG)
            .for_reader(format!("{PREFIXES} {body}").as_bytes())
        {
            tx.insert(quad.unwrap().as_ref());
        }
        let at = tx.pending_snapshot();
        let imports = query::unread_imports(&at, None, &|| false).collect();
        let binding = || Binding {
            budget: &budget,
            unresolved: &imports,
            custom_rules: fault == Fault::CustomRules,
        };
        let expected = stored::reference(&at, binding(), &config, None).unwrap();
        let unmodified = decide_with_config(&at, binding(), &config, None).unwrap();
        unmodified.assert_reference(&expected, &at);

        FAULT.set(Some(fault));
        let faulty = decide_with_config(&at, binding(), &config, None);
        FAULT.set(None);
        let faulty = faulty.unwrap();
        let difference = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            faulty.assert_reference(&expected, &at)
        }));
        assert!(difference.is_err(), "the comparison missed {fault:?}");
    }
}
