//! The commit gate introduces exactly the findings absent from full validation before the write.

use std::collections::BTreeSet;
use std::sync::Arc;

use nrese_engine::{EncodedQuad, GraphSelector, QuadPattern, ReadModel, Snapshot, TermId};
use nrese_rdf::NamedNode;
use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_shacl::{Selection, ValidationReport};
use nrese_sparql::Resources;

use nrese_store::{
    DEFAULT_SHAPES_GRAPH, MutationCommand, MutationPipeline, MutationTicket, Requester,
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
    for local in ["h", "g1", "g2"] {
        if let Some(graph) = ex(&after, local) {
            selections.push((
                match local {
                    "h" => "any-but-h",
                    "g1" => "any-but-g1",
                    _ => "any-but-g2",
                },
                product.excluding(graph),
            ));
            selections.push((
                match local {
                    "h" => "exact-h",
                    "g1" => "exact-g1",
                    _ => "exact-g2",
                },
                Selection::of(GraphSelector::Exact(graph)),
            ));
        }
    }
    let mut comparisons = 0;
    for canonical in [false, true] {
        let (b, a) = match canonical {
            true => (
                before.with_canonical_equality(),
                after.with_canonical_equality(),
            ),
            false => (before.clone(), after.clone()),
        };
        for (label, data) in &selections {
            let full = |view| {
                let report = nrese_shacl::validate(view, &shapes, *data, &resources)
                    .expect("full validation");
                assert!(report.failures.is_empty(), "{:?}", report.failures);
                findings(&report)
            };
            let expected: BTreeSet<_> = full(&a).difference(&full(&b)).cloned().collect();
            let report =
                nrese_shacl::validate_changes(&b, &a, &shapes, *data, &changed, &resources)
                    .expect("change validation");
            let actual = findings(&report);
            if actual != expected || !report.failures.is_empty() {
                mismatches.push(format!(
                    "{} mode={mode:?} canonical={canonical} selection={label} equality_changed={equality_changed}\n  expected={expected:?}\n  actual={actual:?}\n  failures={:?}",
                    trace.name, report.failures
                ));
            }
            comparisons += 1;
        }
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
        setup: &[
            "INSERT DATA { GRAPH ex:g1 { ex:s ex:z ex:z . } }",
            "INSERT DATA { ex:g2 owl:sameAs ex:g1 . }",
        ],
        shapes: "ex:S a sh:NodeShape ; sh:targetNode ex:t ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .",
        write: "INSERT DATA { GRAPH ex:g2 { ex:t ex:p ex:o . } }",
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
    assert_eq!(comparisons, 312);
    assert!(
        mismatches.is_empty(),
        "{} of {comparisons} comparisons differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}
