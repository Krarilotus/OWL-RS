use std::sync::Arc;

use nrese_rdf::{NamedNodeRef, TermRef};
use nrese_reasoner::rulesets::Ruleset;
use nrese_sparql::{GraphAccess, GraphPatterns};
use nrese_store::reasoning::JustificationMode;
use nrese_store::{ReadScope, SparqlUpdateRequest, StoreConfig, StoreService};

use crate::support::Writes;

pub(super) const DETAIL: &str =
    "an explanation reads every graph, and the requester may read only some";

/// Spec: the explanation access rule in docs/limits.md. Every direct explanation entry
/// refuses any scoped grant before repository reads, reservations and proof search.
#[test]
fn explanation_refusal_precedes_store_work() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    store
        .execute_update(&SparqlUpdateRequest::new(
            "INSERT DATA { <urn:x> a <urn:A> . <urn:A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:B> . }",
        ))
        .unwrap();
    store.rematerialise(Ruleset::Rdfs).unwrap();
    store.use_reasoning_rules(Some(Ruleset::Rdfs.into()));
    let dl = crate::dl::pipeline_with(nrese_store::DlConfig::default());
    crate::dl::insert(
        &dl,
        ":B rdfs:subClassOf :D . :C rdfs:subClassOf :D . :w a [ owl:unionOf ( :B :C ) ] .",
    )
    .unwrap();
    let dl_store = dl.store();
    let term = |iri| NamedNodeRef::new_unchecked(iri).into();
    let rdf_type = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
    let [s, p, o] = ["urn:x", rdf_type, "urn:B"].map(term);
    let dl_goal: [TermRef<'_>; 3] =
        ["http://example.com/w", rdf_type, "http://example.com/D"].map(term);
    let modes = [
        JustificationMode::One,
        JustificationMode::Top(2),
        JustificationMode::All,
        JustificationMode::Core,
        JustificationMode::Union,
    ];
    let mut wrong = Vec::new();
    for grant in [
        GraphAccess::default(),
        GraphAccess {
            patterns: GraphPatterns {
                default_graph: true,
                ..GraphPatterns::default()
            },
            inferred: true,
            ..GraphAccess::default()
        },
        GraphAccess {
            patterns: GraphPatterns {
                graphs: vec!["urn:visible".into()],
                ..GraphPatterns::default()
            },
            inferred_by_support: true,
            ..GraphAccess::default()
        },
        GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec!["urn:".into()],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        },
        GraphAccess {
            patterns: GraphPatterns {
                prefixes: vec!["urn:".into()],
                excluded: vec!["urn:hidden".into()],
                ..GraphPatterns::default()
            },
            ..GraphAccess::default()
        },
    ] {
        let scope = ReadScope::Graphs(Arc::new(grant));
        let before_dl = dl_store.explanation_work();
        let before = store.explanation_work();
        let checks = [
            (
                "plain",
                store
                    .explain_statement(Ruleset::Rdfs, &scope, s, p, o)
                    .map(|_| ()),
            ),
            ("DL", dl_store.explain_dl(&scope, dl_goal).map(|_| ())),
        ];
        for (entry, answer) in checks.into_iter().chain(modes.map(|mode| {
            (
                "justification",
                store
                    .justify_statement(Ruleset::Rdfs, &scope, [s, p, o], mode)
                    .map(|_| ()),
            )
        })) {
            let detail = answer.as_ref().err().map(ToString::to_string);
            if detail.as_deref() != Some(DETAIL) {
                wrong.push(format!("{entry}: expected {DETAIL:?}, got {answer:?}"));
            }
        }
        let after = store.explanation_work();
        if before != after {
            wrong.push(format!("explanation did work: {before:?} -> {after:?}"));
        }
        let after_dl = dl_store.explanation_work();
        if before_dl != after_dl {
            wrong.push(format!(
                "DL explanation did work: {before_dl:?} -> {after_dl:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    let scope = ReadScope::All;
    let before = store.explanation_work();
    assert!(
        store
            .explain_statement(Ruleset::Rdfs, &scope, s, p, o)
            .unwrap()
            .is_some()
    );
    assert_work(&store, before, [1, 1, 1, 1, 1, 0]);

    let before = store.explanation_work();
    assert!(
        store
            .justify_statement(Ruleset::Rdfs, &scope, [s, p, o], JustificationMode::One)
            .unwrap()
            .is_some()
    );
    assert_work(&store, before, [1, 1, 1, 1, 1, 0]);

    let before = dl_store.explanation_work();
    let explanation = dl_store.explain_dl(&scope, dl_goal).unwrap().unwrap();
    assert!(explanation.minimal);
    assert_work(dl_store, before, [1, 1, 0, 0, 1, 1]);
}

fn assert_work(store: &StoreService, before: [usize; 6], expected: [usize; 6]) {
    let after = store.explanation_work();
    let observed: [usize; 6] = std::array::from_fn(|i| after[i] - before[i]);
    assert_eq!(
        observed, expected,
        "snapshot, envelope, view admission, program binding, proof, ontology lookup",
    );
}
