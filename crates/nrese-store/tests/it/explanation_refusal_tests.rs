use std::sync::Arc;

use nrese_rdf::{NamedNodeRef, TermRef};
use nrese_reasoner::rulesets::Ruleset;
use nrese_sparql::GraphAccess;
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
            default_graph: true,
            inferred: true,
            ..GraphAccess::default()
        },
        GraphAccess {
            graphs: vec!["urn:visible".into()],
            inferred_by_support: true,
            ..GraphAccess::default()
        },
        GraphAccess {
            prefixes: vec!["urn:".into()],
            ..GraphAccess::default()
        },
        GraphAccess {
            prefixes: vec!["urn:".into()],
            excluded: vec!["urn:hidden".into()],
            ..GraphAccess::default()
        },
    ] {
        let scope = ReadScope::Graphs(Arc::new(grant));
        let statement: [TermRef<'_>; 3] = [
            "urn:x",
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
            "urn:B",
        ]
        .map(|iri| NamedNodeRef::new_unchecked(iri).into());
        let [s, p, o] = statement;
        let before = store.explanation_work();
        let checks = [
            (
                "plain",
                store
                    .explain_statement(Ruleset::Rdfs, &scope, s, p, o)
                    .map(|_| ()),
            ),
            ("DL", store.explain_dl(&scope, statement).map(|_| ())),
        ];
        for (entry, answer) in checks.into_iter().chain(modes.map(|mode| {
            (
                "justification",
                store
                    .justify_statement(Ruleset::Rdfs, &scope, statement, mode)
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
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: the explanation access rule in docs/limits.md. Across generated stores and grants,
/// present and absent goals both receive the same refusal in every explanation mode.
#[test]
fn explanation_refusal_in_generated_stores() -> Result<(), Box<dyn std::error::Error>> {
    use nrese_owl::fuzz::{FUZZ, Rng};
    use nrese_reasoner::{ReasonerConfig, ReasoningMode};

    let mut wrong = Vec::new();
    for seed in 0..6 {
        let (data, _, _) = crate::dl_oracle_tests::generated(seed);
        let mut rng = Rng::new(seed ^ 0x5EED_0F_6EAD);
        let mut graphs = [String::new(), String::new(), String::new()];
        for line in data.lines() {
            graphs[rng.below(3) as usize].push_str(&format!("{line}\n"));
        }
        let grant = 1 + rng.below(6);
        let data: String = graphs
            .iter()
            .enumerate()
            .map(|(i, graph)| format!("GRAPH <urn:graph:g{i}> {{ {graph} }} "))
            .collect();
        let goals =
            (0..4)
                .flat_map(|i| {
                    let individual = format!("{FUZZ}a{i}");
                    let next = format!("{FUZZ}a{}", (i + 1) % 4);
                    (0..4)
                        .map(move |c| {
                            [
                                individual.clone(),
                                "http://www.w3.org/1999/02/22-rdf-syntax-ns#type".into(),
                                format!("{FUZZ}C{c}"),
                            ]
                        })
                        .chain((0..3).map(move |p| {
                            [format!("{FUZZ}a{i}"), format!("{FUZZ}p{p}"), next.clone()]
                        }))
                })
                .collect::<Vec<_>>();
        for mode in [
            ReasoningMode::Rdfs,
            ReasoningMode::Owl2Rl,
            ReasoningMode::Owl2Dl,
        ] {
            let store = StoreService::new(StoreConfig::in_memory())?;
            store.execute_update(&SparqlUpdateRequest::new(format!(
                "INSERT DATA {{ {data} }}"
            )))?;
            let program = ReasonerConfig::for_mode(mode)
                .materialised_program()
                .unwrap();
            store.rematerialise(&program)?;
            store.use_reasoning_rules(Some(program.clone()));
            for supported in [true, false] {
                let scope = ReadScope::Graphs(Arc::new(GraphAccess {
                    graphs: (0..3)
                        .filter(|i| grant & (1 << i) != 0)
                        .map(|i| format!("urn:graph:g{i}"))
                        .collect(),
                    default_graph: true,
                    inferred: true,
                    inferred_by_support: supported,
                    ..GraphAccess::default()
                }));
                for goal in &goals {
                    let [s, p, o]: [TermRef<'_>; 3] = goal
                        .each_ref()
                        .map(|iri| NamedNodeRef::new_unchecked(iri).into());
                    let plain = store
                        .explain_statement(&program, &scope, s, p, o)
                        .map(|_| ());
                    let modes = [
                        JustificationMode::One,
                        JustificationMode::Top(2),
                        JustificationMode::All,
                        JustificationMode::Core,
                        JustificationMode::Union,
                    ];
                    for (entry, answer) in [(None, plain)].into_iter().chain(modes.map(|mode| {
                        (
                            Some(mode),
                            store
                                .justify_statement(&program, &scope, [s, p, o], mode)
                                .map(|_| ()),
                        )
                    })) {
                        if answer.as_ref().err().map(ToString::to_string).as_deref() != Some(DETAIL)
                        {
                            wrong.push(format!(
                                "{seed}/{mode:?}/{supported}/{goal:?}/{entry:?}: {answer:?}"
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} cases missed the refusal, first: {:?}",
        wrong.len(),
        wrong.first()
    );
    Ok(())
}
