//! The commit gate introduces exactly the findings absent from full validation before the write.

use std::collections::BTreeSet;
use std::sync::Arc;

use nrese_engine::{EncodedQuad, GraphSelector, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_rdf::NamedNode;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_shacl::{Selection, ValidationReport};
use nrese_sparql::{CancellationToken, Resources};

use nrese_store::{
    DEFAULT_SHAPES_GRAPH, GateSeverity, MutationCommand, MutationError, MutationPipeline,
    MutationTicket, ReadScope, RejectKind, Requester, ShaclGate, ShaclValidationRequest,
    SparqlUpdateRequest, StoreConfig, StoreService,
};

const PREFIXES: &str = "PREFIX ex: <http://example.com/> \
     PREFIX owl: <http://www.w3.org/2002/07/owl#> \
     PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
     PREFIX sh: <http://www.w3.org/ns/shacl#> \
     PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Replicate,
    Representatives,
    Compact,
}

fn pipeline(mode: Mode) -> MutationPipeline {
    let config = StoreConfig {
        equality_by_representatives: mode != Mode::Replicate,
        equality_compact: mode == Mode::Compact,
        ..StoreConfig::in_memory()
    };
    pipeline_with_config(config)
}

fn pipeline_with_config(config: StoreConfig) -> MutationPipeline {
    MutationPipeline::new(
        Arc::new(StoreService::new(config).expect("store")),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Rl,
        ))),
    )
}

fn update(pipeline: &MutationPipeline, text: &str) -> Result<(), String> {
    pipeline
        .apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{text}"))),
            &Requester::all(),
            &MutationTicket::new(),
        )
        .map(|_| ())
        .map_err(|error| format!("{text}: {error}"))
}

fn id(snapshot: &Snapshot, iri: &str) -> Option<TermId> {
    let node = NamedNode::new(iri).expect("iri");
    snapshot.lookup(node.as_ref().into())
}

fn ex(snapshot: &Snapshot, local: &str) -> Option<TermId> {
    id(snapshot, &format!("http://example.com/{local}"))
}

fn stored(snapshot: &Snapshot, model: ReadModel) -> BTreeSet<EncodedQuad> {
    snapshot
        .stored()
        .quads_for_pattern_in(model, &QuadPattern::all())
        .collect()
}

/// The rows the commit changed, asserted (any graph) and inferred, as the gate lists them.
fn changed(before: &Snapshot, after: &Snapshot) -> Vec<EncodedQuad> {
    let mut out = Vec::new();
    for model in [ReadModel::Asserted, ReadModel::Inferred] {
        let (b, a) = (stored(before, model), stored(after, model));
        out.extend(b.symmetric_difference(&a).copied());
    }
    out
}

fn findings(report: &ValidationReport) -> BTreeSet<String> {
    report
        .results
        .iter()
        .map(|result| format!("{result:?}"))
        .collect()
}

struct Trace {
    name: &'static str,
    setup: &'static [&'static str],
    shapes: &'static str,
    write: &'static str,
}

fn compare(trace: &Trace, mode: Mode, mismatches: &mut Vec<String>) -> usize {
    let pipeline = pipeline(mode);
    let shapes_insert = format!(
        "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {} }} }}",
        trace.shapes
    );
    let mut steps: Vec<&str> = trace.setup.to_vec();
    steps.push(&shapes_insert);
    for step in steps {
        update(&pipeline, step)
            .unwrap_or_else(|error| panic!("{} {mode:?} setup: {error}", trace.name));
    }
    let before = pipeline.store().read_snapshot(None).expect("base snapshot");
    update(&pipeline, trace.write)
        .unwrap_or_else(|error| panic!("{} {mode:?} write: {error}", trace.name));
    let after = pipeline
        .store()
        .read_snapshot(None)
        .expect("updated snapshot");
    // Independently label each comparison by whether the store changed equality.
    let equality_changed = match (before.equality_classes(), after.equality_classes()) {
        (Some(before), Some(after)) => !Arc::ptr_eq(&before, &after),
        (None, None) => false,
        _ => true,
    };
    let stable_graph_class =
        trace.name == "write-into-graph-of-a-class" && matches!(mode, Mode::Compact);
    if stable_graph_class {
        assert!(!equality_changed);
        let alias = ex(&before, "gAlias").unwrap();
        let representative = ex(&before, "gRep").unwrap();
        let classes = before.equality_classes().unwrap();
        assert_eq!(classes.class_of(alias), classes.class_of(representative));
        assert_eq!(classes.class_of(alias).unwrap().len(), 2);
    }
    let changed = changed(&before, &after);
    let shapes_id = id(&after, DEFAULT_SHAPES_GRAPH).expect("shapes graph");
    let shapes = nrese_shacl::compile(
        &before,
        Selection::asserted(GraphSelector::Exact(shapes_id)),
    )
    .unwrap_or_else(|errors| panic!("{}: {} shape errors", trace.name, errors.len()));
    let resources = Resources::default();
    let product = Selection::of(GraphSelector::Any).excluding(shapes_id);
    let mut selections: Vec<(&str, Selection)> = vec![
        ("product", product),
        (
            "default",
            Selection::of(GraphSelector::Exact(TermId::DEFAULT_GRAPH)),
        ),
    ];
    for (local, excluded, exact) in [
        ("h", "any-but-h", "exact-h"),
        ("g1", "any-but-g1", "exact-g1"),
        ("g2", "any-but-g2", "exact-g2"),
        ("gAlias", "any-but-gAlias", "exact-gAlias"),
        ("gRep", "any-but-gRep", "exact-gRep"),
    ] {
        if let Some(graph) = ex(&after, local) {
            selections.push((excluded, product.excluding(graph)));
            selections.push((exact, Selection::of(GraphSelector::Exact(graph))));
        }
    }
    let mut comparisons = 0;
    for (label, data) in &selections {
        let full = |view| {
            let report =
                nrese_shacl::validate(view, &shapes, *data, &resources).expect("full validation");
            assert!(report.failures.is_empty(), "{:?}", report.failures);
            findings(&report)
        };
        let expected: BTreeSet<_> = full(&after).difference(&full(&before)).cloned().collect();
        if stable_graph_class {
            // Strict reads see the named row only in selections that include its raw graph.
            assert_eq!(
                expected.len(),
                usize::from(matches!(
                    *label,
                    "product" | "any-but-gAlias" | "exact-gRep"
                )),
                "{label}"
            );
        }
        let report =
            nrese_shacl::validate_changes(&before, &after, &shapes, *data, &changed, &resources)
                .expect("change validation");
        let actual = findings(&report);
        if actual != expected || !report.failures.is_empty() {
            mismatches.push(format!(
                "{} mode={mode:?} selection={label} equality_changed={equality_changed}\n  expected={expected:?}\n  actual={actual:?}\n  failures={:?}",
                trace.name, report.failures
            ));
        }
        comparisons += 1;
    }
    comparisons
}

const TRACES: &[Trace] = &[
    Trace {
        name: "functional-merge",
        setup: &[
            "INSERT DATA { ex:y1 ex:r ex:v . }",
            "INSERT DATA { ex:f a owl:FunctionalProperty . ex:x ex:f ex:y1 . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:y2 ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:x ex:f ex:y2 . }",
    },
    Trace {
        name: "functional-split",
        setup: &[
            "INSERT DATA { ex:y1 ex:r ex:v . }",
            "INSERT DATA { ex:f a owl:FunctionalProperty . ex:x ex:f ex:y1 . ex:x ex:f ex:y2 . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:y2 ; sh:property [ sh:path ex:r ; sh:minCount 1 ] .",
        write: "DELETE DATA { ex:x ex:f ex:y2 . }",
    },
    Trace {
        name: "made-functional",
        setup: &["INSERT DATA { ex:y1 ex:r ex:v . ex:x ex:g ex:y1 . ex:x ex:g ex:y2 . }"],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:y2 ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:g a owl:FunctionalProperty . }",
    },
    Trace {
        name: "inverse-functional-merge",
        setup: &[
            "INSERT DATA { ex:y1 ex:r ex:v . }",
            "INSERT DATA { ex:i a owl:InverseFunctionalProperty . ex:y1 ex:i ex:x . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:y2 ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:y2 ex:i ex:x . }",
    },
    Trace {
        name: "key-merge",
        setup: &[
            "INSERT DATA { ex:y1 ex:r ex:v . }",
            "INSERT DATA { ex:K owl:hasKey ( ex:id ) . ex:y1 a ex:K ; ex:id \"7\" . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:y2 ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:y2 a ex:K ; ex:id \"7\" . }",
    },
    Trace {
        name: "max-cardinality-merge",
        setup: &[
            "INSERT DATA { ex:y1 ex:r ex:v . }",
            "INSERT DATA { ex:M rdfs:subClassOf [ a owl:Restriction ; owl:onProperty ex:has ; owl:maxCardinality \"1\"^^xsd:nonNegativeInteger ] . ex:z a ex:M ; ex:has ex:y1 . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:y2 ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:z ex:has ex:y2 . }",
    },
    Trace {
        name: "equivalent-property",
        setup: &["INSERT DATA { ex:x ex:p1 ex:o . }"],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:x ; sh:property [ sh:path ex:p2 ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:p1 owl:equivalentProperty ex:p2 . }",
    },
    Trace {
        name: "property-sameas",
        setup: &["INSERT DATA { ex:x ex:p1 ex:o . }"],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:x ; sh:property [ sh:path ex:p2 ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:p1 owl:sameAs ex:p2 . }",
    },
    Trace {
        name: "sameas-alias-then-use",
        setup: &[
            "INSERT DATA { ex:u ex:r ex:v . }",
            "INSERT DATA { ex:q owl:sameAs owl:sameAs . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:w ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:u ex:q ex:w . }",
    },
    Trace {
        name: "sameas-alias-subproperty",
        setup: &[
            "INSERT DATA { ex:u ex:r ex:v . }",
            "INSERT DATA { ex:q rdfs:subPropertyOf owl:sameAs . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:w ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:u ex:q ex:w . }",
    },
    Trace {
        name: "sameas-in-named-graph",
        setup: &["INSERT DATA { ex:u ex:r ex:v . }"],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:w ; sh:property [ sh:path ex:r ; sh:maxCount 0 ] .",
        write: "INSERT DATA { GRAPH ex:h { ex:u owl:sameAs ex:w . } }",
    },
    Trace {
        name: "delete-representative-row-targeting-alias",
        setup: &[
            "INSERT DATA { ex:a ex:p ex:o . }",
            "INSERT DATA { ex:b owl:sameAs ex:a . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:b ; sh:property [ sh:path ex:p ; sh:minCount 1 ] .",
        write: "DELETE DATA { ex:a ex:p ex:o . }",
    },
    Trace {
        name: "insert-alias-row-targeting-representative",
        setup: &[
            "INSERT DATA { ex:a ex:z ex:z . }",
            "INSERT DATA { ex:b owl:sameAs ex:a . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:b ex:p ex:o . }",
    },
    Trace {
        name: "object-alias-inverse-path",
        setup: &[
            "INSERT DATA { ex:a ex:z ex:z . }",
            "INSERT DATA { ex:b owl:sameAs ex:a . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:b ; sh:property [ sh:path [ sh:inversePath ex:p ] ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:s ex:p ex:a . }",
    },
    Trace {
        name: "values-across-a-class",
        setup: &[
            "INSERT DATA { ex:o1 ex:z ex:z . }",
            "INSERT DATA { ex:o2 owl:sameAs ex:o1 . ex:x ex:q ex:o2 . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:x ; \
                 sh:property [ sh:path ex:p ; sh:maxCount 1 ] ; \
                 sh:property [ sh:path ex:p ; sh:in ( ex:o1 ) ] ; \
                 sh:property [ sh:path ex:p ; sh:disjoint ex:q ] ; \
                 sh:property [ sh:path ex:q ; sh:equals ex:p ] ; \
                 sh:property [ sh:path ex:p ; sh:hasValue ex:o2 ] ; \
                 sh:property [ sh:path ex:p ; sh:qualifiedValueShape [ sh:hasValue ex:o2 ] ; sh:qualifiedMaxCount 0 ] .",
        write: "INSERT DATA { ex:x ex:p ex:o1 . }",
    },
    Trace {
        name: "graph-name-merge",
        setup: &[
            "INSERT DATA { GRAPH ex:g1 { ex:s ex:z ex:z . } }",
            "INSERT DATA { GRAPH ex:g2 { ex:t ex:p ex:o . } }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:t ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .",
        write: "INSERT DATA { ex:g2 owl:sameAs ex:g1 . }",
    },
    Trace {
        name: "write-into-graph-of-a-class",
        setup: &["INSERT DATA { ex:gAlias owl:sameAs ex:gRep . }"],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:t ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .",
        write: "INSERT DATA { GRAPH ex:gRep { ex:t ex:p ex:o . } }",
    },
    Trace {
        name: "named-row-hides-default-copy",
        setup: &[
            "INSERT DATA { ex:a ex:p ex:o . }",
            "INSERT DATA { ex:b owl:sameAs ex:a . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:b ; sh:property [ sh:path ex:p ; sh:minCount 1 ] .",
        write: "INSERT DATA { GRAPH ex:h { ex:b ex:p ex:o . } }",
    },
    Trace {
        name: "named-row-delete-shows-default-copy",
        setup: &[
            "INSERT DATA { ex:a ex:p ex:o . }",
            "INSERT DATA { ex:b owl:sameAs ex:a . GRAPH ex:h { ex:b ex:p ex:o . } }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:b ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .",
        write: "DELETE DATA { GRAPH ex:h { ex:b ex:p ex:o . } }",
    },
];

#[test]
fn equality_writes_introduce_the_full_difference() {
    let mut comparisons = 0;
    let mut mismatches = Vec::new();
    for trace in TRACES {
        for mode in [Mode::Compact, Mode::Representatives, Mode::Replicate] {
            comparisons += compare(trace, mode, &mut mismatches);
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {comparisons} comparisons differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
    assert_eq!(comparisons, 156);
}

/// Store SHACL validation reads strictly under either SPARQL equality answer setting.
/// A write through the representative newly targets the alias, which violates sh:in.
#[test]
fn the_gate_matches_strict_store_validation_with_canonical_answers_configured() {
    for canonical_answers in [false, true] {
        let create = |shacl_gate| {
            let pipeline = pipeline_with_config(StoreConfig {
                equality_by_representatives: true,
                equality_compact: true,
                equality_canonical_answers: canonical_answers,
                shacl_gate,
                ..StoreConfig::in_memory()
            });
            for setup in [
                "INSERT DATA { ex:r ex:anchor ex:o . ex:p ex:anchor ex:o . }",
                "INSERT DATA { ex:a owl:sameAs ex:r . }",
                &format!(
                    "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                        ex:S sh:targetSubjectsOf ex:p ; sh:in ( ex:r ) .
                    }} }}"
                ),
            ] {
                update(&pipeline, setup).unwrap();
            }
            pipeline
        };
        let full = |pipeline: &MutationPipeline| {
            pipeline
                .store()
                .validate_shacl(
                    &ReadScope::All,
                    &ShaclValidationRequest::default(),
                    &CancellationToken::new(),
                )
                .unwrap()
        };
        let write = "INSERT DATA { ex:r ex:p ex:o . }";
        let reference = create(ShaclGate::Off);
        let before = reference.store().read_snapshot(None).unwrap();
        let old = full(&reference);
        assert!(old.results_text().is_empty() && old.report.failures.is_empty());
        update(&reference, write).unwrap();
        let after = reference.store().read_snapshot(None).unwrap();
        assert!(before.shares_equality(&after));
        assert!(!before.reads_canonically() && !after.reads_canonically());
        let full_after = full(&reference);
        let expected = full_after.results_text();
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].focus_node, "http://example.com/a");
        assert!(full_after.report.failures.is_empty());

        let enforced = create(ShaclGate::Enforce(GateSeverity::Violation));
        let outcome = enforced.apply(
            MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{write}"))),
            &Requester::all(),
            &MutationTicket::new(),
        );
        let Err(MutationError::Rejected(refusal)) = outcome else {
            panic!("expected the gate to reject the alias finding");
        };
        assert_eq!(refusal.kind, RejectKind::ShapesViolated);
        let report = refusal.shacl.expect("validation findings");
        assert_eq!(report.results, expected);
        assert!(report.failures.is_empty());
    }
}
