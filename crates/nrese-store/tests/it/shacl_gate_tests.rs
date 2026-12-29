//! The SHACL commit gate (C2): a commit that introduces results is rejected (enforce) or
//! only reported (report); data that was invalid before doesn't block other commits.

use std::io::Write as _;
use std::sync::Arc;

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};
use nrese_sparql::value::PatternLimits;
use nrese_store::{
    BulkLoadRequest, CancellationToken, DEFAULT_SHAPES_GRAPH, GateSeverity, GraphTarget,
    MutationCommand, MutationError, MutationPipeline, MutationReject, MutationTicket,
    QueryEvaluationError, ReadScope, ShaclGate, ShaclValidationRequest, SparqlUpdateRequest,
    StoreConfig, StoreError, StoreService,
};

const PREFIXES: &str = "PREFIX ex: <http://example.com/> PREFIX sh: <http://www.w3.org/ns/shacl#> ";

fn pipeline(gate: ShaclGate) -> MutationPipeline {
    pipeline_with(StoreConfig {
        shacl_gate: gate,
        ..StoreConfig::in_memory()
    })
}

fn pipeline_with(config: StoreConfig) -> MutationPipeline {
    pipeline_with_reasoning(config, ReasonerConfig::for_mode(ReasoningMode::Disabled))
}

fn pipeline_with_reasoning(config: StoreConfig, reasoner: ReasonerConfig) -> MutationPipeline {
    MutationPipeline::new(
        Arc::new(StoreService::new(config).expect("store")),
        Arc::new(ReasonerService::new(reasoner)),
    )
}

fn update(pipeline: &MutationPipeline, body: &str) -> Result<(), MutationError> {
    let command = MutationCommand::Update(SparqlUpdateRequest::new(format!("{PREFIXES}{body}")));
    pipeline
        .apply(
            command,
            &nrese_store::Requester::all(),
            &MutationTicket::new(),
        )
        .map(drop)
}

fn refuse(pipeline: &MutationPipeline, update_text: &str) -> Box<MutationReject> {
    match update(pipeline, update_text) {
        Err(MutationError::Rejected(reject)) => reject,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

const SAME_AS: &str = "<http://www.w3.org/2002/07/owl#sameAs>";

fn equality_pipeline(gate: ShaclGate, compact: bool, reasoner: ReasonerConfig) -> MutationPipeline {
    pipeline_with_reasoning(
        StoreConfig {
            shacl_gate: gate,
            equality_by_representatives: true,
            equality_compact: compact,
            ..StoreConfig::in_memory()
        },
        reasoner,
    )
}

fn refused_with(result: &Result<(), MutationError>, focus: &str, component: &str) -> bool {
    let Err(MutationError::Rejected(reject)) = result else {
        return false;
    };
    let Some(report) = &reject.shacl else {
        return false;
    };
    matches!(report.results.as_slice(), [finding]
        if finding.focus_node.strip_prefix("http://example.com/") == Some(focus)
            && finding.component.strip_prefix("http://www.w3.org/ns/shacl#") == Some(component))
        && report.results_omitted == 0
        && report.failures.is_empty()
        && report.failures_omitted == 0
}

fn install_shape(pipeline: &MutationPipeline, shape: &str) {
    update(
        pipeline,
        &format!("INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {shape} }} }}"),
    )
    .expect("install shapes on conforming data");
}

/// Enforcing with refusal still admits a shapes edit that removes the last shape where it
/// has no target, so it checked nothing, and marks the publication as unchecked.
#[test]
fn shacl_receipt_removing_the_last_shape_is_admitted_under_refuse() {
    use nrese_store::{ReceiptKind, ShaclCause, UndecidedPolicy, WriteEffect};

    let pipeline = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        gates_undecided: UndecidedPolicy::Refuse,
        ..StoreConfig::in_memory()
    });
    let shape = "ex:S a sh:NodeShape";
    install_shape(&pipeline, shape);
    let before = pipeline.store().current_revision();
    let ticket = MutationTicket::new();
    let command = MutationCommand::Update(SparqlUpdateRequest::new(format!(
        "{PREFIXES} DELETE DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ {shape} }} }}"
    )));
    let report = pipeline.apply(command, &nrese_store::Requester::all(), &ticket);
    assert!(
        matches!(report, Ok(nrese_store::MutationCommitReport::Applied { revision }) if revision == before + 1),
        "{report:?}"
    );
    let effect = ticket.write_effect();
    assert!(
        matches!(effect, WriteEffect::Published { revision, receipt }
        if revision == before + 1 && receipt.kind() == ReceiptKind::Marked(ShaclCause::NoShapes)),
        "{effect:?}"
    );
}

/// Spec (docs/design/shacl.md, commit gate): a write introducing a violation through
/// equality of predicates or individuals is refused under either representation.
#[test]
fn enforce_rejects_violations_introduced_by_equality() {
    let mut unexpected = Vec::new();
    for compact in [false, true] {
        for (data, left, right) in [
            ("ex:a ex:q ex:b", "ex:q", "ex:p"),
            ("ex:a2 ex:p ex:v", "ex:a", "ex:a2"),
        ] {
            let pipeline = equality_pipeline(
                ShaclGate::Enforce(GateSeverity::Violation),
                compact,
                ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
            );
            update(&pipeline, &format!("INSERT DATA {{ {data} }}")).expect("store data");
            install_shape(
                &pipeline,
                "ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:p ; sh:maxCount 0 ] .",
            );
            let equality = format!("{left} {SAME_AS} {right}");
            let result = update(&pipeline, &format!("INSERT DATA {{ {equality} }}"));
            if !refused_with(&result, "a", "MaxCountConstraintComponent") {
                unexpected.push(format!("compact={compact}, {equality}: {result:?}"));
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "expected SHACL refusals: {unexpected:#?}"
    );
}

/// Spec (docs/design/shacl.md, commit gate): an ordinary write introducing a violation
/// at an equal identity is refused, in either direction of the equality.
#[test]
fn enforce_rejects_a_violation_a_write_brings_to_an_alias() {
    let mut unexpected = Vec::new();
    for (written, target) in [("ex:a", "b"), ("ex:b", "a")] {
        let pipeline = equality_pipeline(
            ShaclGate::Enforce(GateSeverity::Violation),
            true,
            ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
        );
        update(&pipeline, &format!("INSERT DATA {{ ex:a {SAME_AS} ex:b }}"))
            .expect("store the equality");
        install_shape(
            &pipeline,
            &format!("ex:S sh:targetNode ex:{target} ; sh:not [ sh:class ex:C ] ."),
        );
        let result = update(&pipeline, &format!("INSERT DATA {{ {written} a ex:C }}"));
        if !refused_with(&result, target, "NotConstraintComponent") {
            unexpected.push(format!("{written} a ex:C, target {target}: {result:?}"));
        }
    }
    assert!(
        unexpected.is_empty(),
        "expected SHACL refusals: {unexpected:#?}"
    );
}

/// Spec (docs/design/shacl.md, commit gate; SHACL section 2.3.1.5): under `sh:zeroOrMorePath`
/// a node is its own value node. A write two steps away that ends its conformance to the nested
/// shape introduces a result at it, so the enforcing gate refuses the write.
#[test]
fn enforce_rejects_a_violation_at_the_node_a_path_of_length_zero_starts_from() {
    let pipeline = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    update(&pipeline, "INSERT DATA { ex:n ex:q ex:o . ex:o a ex:C }").expect("store data");
    install_shape(
        &pipeline,
        "ex:S sh:targetNode ex:n ; sh:path [ sh:zeroOrMorePath ex:p ] ; sh:node ex:N .
         ex:N sh:property [ sh:path ex:q ; sh:class ex:C ] .",
    );
    let result = update(&pipeline, "DELETE DATA { ex:o a ex:C }");
    assert!(
        refused_with(&result, "n", "NodeConstraintComponent"),
        "{result:?}"
    );
    assert!(holds(&pipeline, "ex:o a ex:C"));
}

// The write adds or removes the last premise joining m1 and m2.
const EQUALITY_SUPPORTS: [(&str, &str, &str); 2] = [
    (
        "ex:mother a owl:FunctionalProperty . ex:a ex:mother ex:m1 .",
        "ex:a ex:mother ex:m2 .",
        "ex:a ex:mother ex:m1 .",
    ),
    (
        "ex:C owl:hasKey ( ex:id ) . ex:m1 a ex:C ; ex:id ex:key . ex:m2 a ex:C .",
        "ex:m2 ex:id ex:key .",
        "ex:m1 ex:id ex:key .",
    ),
];

/// Spec (docs/design/shacl.md, commit gate): a merge inferred by a functional property
/// or a key can introduce a maxCount result on the identity that gains a value.
#[test]
fn enforce_rejects_a_violation_introduced_by_inferred_equality() {
    assert_equality_supports(false, "sh:maxCount 0", "MaxCountConstraintComponent");
}

/// Spec (docs/design/shacl.md, commit gate): removing the last functional or key
/// support for equality can introduce a minCount result on the identity that loses a value.
#[test]
fn enforce_rejects_a_violation_introduced_by_splitting_inferred_equality() {
    assert_equality_supports(true, "sh:minCount 1", "MinCountConstraintComponent");
}

fn assert_equality_supports(split: bool, constraint: &str, component: &str) {
    const OWL: &str = "PREFIX owl: <http://www.w3.org/2002/07/owl#>";
    let mut unexpected = Vec::new();
    for (data, join, unjoin) in EQUALITY_SUPPORTS {
        let pipeline = equality_pipeline(
            ShaclGate::Enforce(GateSeverity::Violation),
            true,
            ReasonerConfig::for_mode(ReasoningMode::Owl2Rl),
        );
        let extra = if split { join } else { "" };
        update(
            &pipeline,
            &format!("{OWL} INSERT DATA {{ {data} ex:m1 ex:p ex:v . {extra} }}"),
        )
        .expect("store data and equality support");
        install_shape(
            &pipeline,
            &format!("ex:S sh:targetNode ex:m2 ; sh:path ex:p ; {constraint} ."),
        );
        let write = if split {
            format!("DELETE DATA {{ {unjoin} }}")
        } else {
            format!("INSERT DATA {{ {join} }}")
        };
        let result = update(&pipeline, &write);
        if !refused_with(&result, "m2", component) {
            unexpected.push(format!("{write}: {result:?}"));
        }
    }
    assert!(
        unexpected.is_empty(),
        "expected SHACL refusals: {unexpected:#?}"
    );
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): the refusal counts only results at
/// or above the threshold and names the first by decoded terms, regardless of term ids.
#[test]
fn only_refusing_severities_are_counted_and_listed_in_term_order() {
    for (least, expected) in [
        (GateSeverity::Violation, &["a", "z"][..]),
        (GateSeverity::Warning, &["a", "w", "z"][..]),
        (GateSeverity::Info, &["0", "a", "w", "z"][..]),
    ] {
        let pipeline = pipeline(ShaclGate::Enforce(least));
        update(
            &pipeline,
            &format!(
                "INSERT DATA {{
                    ex:z ex:note ex:0, ex:w, ex:a .
                    GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                        ex:I sh:targetClass ex:Soft ; sh:path ex:name ; sh:minCount 1 ; sh:severity sh:Info .
                        ex:W sh:targetClass ex:Warn ; sh:path ex:name ; sh:minCount 1 ; sh:severity sh:Warning .
                        ex:V sh:targetClass ex:Hard ; sh:path ex:name ; sh:minCount 1 .
                    }}
                }}"
            ),
        )
        .expect("shapes and terms");
        let rejected = refuse(
            &pipeline,
            "INSERT DATA { ex:z a ex:Hard . ex:0 a ex:Soft . ex:w a ex:Warn . ex:a a ex:Hard }",
        );
        let first = format!(
            "the commit introduces {} SHACL result(s) the gate rejects; first: focus node <http://example.com/{}>",
            expected.len(),
            expected[0]
        );
        assert!(rejected.detail.starts_with(&first), "{rejected:?}");
        let report = rejected.shacl.as_ref().expect("SHACL refusal report");
        let focuses: Vec<_> = report
            .results
            .iter()
            .map(|result| {
                result
                    .focus_node
                    .strip_prefix("http://example.com/")
                    .unwrap()
            })
            .collect();
        assert_eq!(focuses.as_slice(), expected);
    }
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): result paths and values in refusals
/// use the validation report's spelling, including stored blank node labels.
#[test]
fn shacl_refusal_writes_rdf_terms_and_property_paths_as_text() {
    let pipeline = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        shacl_reject_results: None,
        ..StoreConfig::in_memory()
    });
    update(
        &pipeline,
        &format!(
            "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                ex:inverse sh:targetClass ex:Paths ; sh:path [ sh:inversePath ex:p ] ; sh:minCount 1 .
                ex:sequence sh:targetClass ex:Paths ; sh:path ( ex:p ex:q ) ; sh:minCount 1 .
                ex:alternative sh:targetClass ex:Paths ; sh:path [ sh:alternativePath ( ex:p ex:q ) ] ; sh:minCount 1 .
                ex:star sh:targetClass ex:Paths ; sh:path [ sh:zeroOrMorePath ex:p ] ; sh:maxCount 0 .
                ex:plus sh:targetClass ex:Paths ; sh:path [ sh:oneOrMorePath ex:p ] ; sh:minCount 1 .
                ex:question sh:targetClass ex:Paths ; sh:path [ sh:zeroOrOnePath ex:p ] ; sh:maxCount 0 .
                ex:literals sh:targetClass ex:Values ; sh:path ex:p ; sh:nodeKind sh:IRI .
                ex:resources sh:targetClass ex:Values ; sh:path ex:q ; sh:nodeKind sh:Literal .
                ex:blank sh:targetClass ex:Blanks ; sh:nodeKind sh:IRI .
            }} }}"
        ),
    )
    .expect("shapes");
    let rejected = refuse(
        &pipeline,
        r#"INSERT DATA {
            ex:x a ex:Paths . ex:y a ex:Values ; ex:p 5, "x"@en ; ex:q ex:o, _:b .
            _:b a ex:Blanks .
        }"#,
    );
    let report = rejected.shacl.as_ref().expect("SHACL refusal report");
    let rows = report
        .results
        .iter()
        .map(|r| {
            (
                r.source_shape.as_str(),
                r.path.as_deref(),
                r.value.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    let mut paths = rows
        .iter()
        .filter_map(|(shape, path, value)| {
            let p = shape.strip_prefix("http://example.com/")?;
            (value.is_none()).then_some((p, (*path)?))
        })
        .collect::<Vec<_>>();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            (
                "alternative",
                "(<http://example.com/p>|<http://example.com/q>)"
            ),
            ("inverse", "^<http://example.com/p>"),
            ("plus", "(<http://example.com/p>)+"),
            ("question", "(<http://example.com/p>)?"),
            (
                "sequence",
                "(<http://example.com/p>/<http://example.com/q>)"
            ),
            ("star", "(<http://example.com/p>)*"),
        ]
    );
    let blank = report
        .results
        .iter()
        .find(|r| r.source_shape == "http://example.com/blank")
        .expect("blank focus");
    assert!(blank.focus_node.starts_with("_:"));
    assert_eq!(blank.path, None);
    assert_eq!(blank.value.as_deref(), Some(blank.focus_node.as_str()));
    for (path, value) in [
        ("p", r#""5"^^<http://www.w3.org/2001/XMLSchema#integer>"#),
        ("p", r#""x"@en"#),
        ("q", "http://example.com/o"),
        ("q", blank.focus_node.as_str()),
    ] {
        let path = format!("http://example.com/{path}");
        assert!(
            rows.iter()
                .any(|(_, p, v)| *p == Some(path.as_str()) && *v == Some(value)),
            "{rows:?}"
        );
    }
    assert!(report.results.iter().all(|r| r.messages.is_empty()));
}

/// Spec (docs/ops/http-api.md, docs/design/shacl.md): the default lists the first ten
/// refusing results and counts omitted ones. An unlimited refusal lists them all.
#[test]
fn the_refusal_bounds_its_results_unless_unlimited() {
    let default = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    let unlimited = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        shacl_reject_results: None,
        ..StoreConfig::in_memory()
    });
    let statements: String = (0..12)
        .rev()
        .map(|i| format!("ex:person{i:02} a ex:Person . "))
        .collect();
    let update = format!("INSERT DATA {{ {statements} }}");
    for (pipeline, listed, omitted) in [(default, 10, 2), (unlimited, 12, 0)] {
        add_shapes(&pipeline);
        let rejected = refuse(&pipeline, &update);
        let report = rejected.shacl.as_ref().expect("SHACL refusal report");
        assert_eq!(
            (report.results.len(), report.results_omitted),
            (listed, omitted)
        );
        for (i, result) in report.results.iter().enumerate() {
            assert_eq!(
                result.focus_node,
                format!("http://example.com/person{i:02}")
            );
        }
    }
}

fn holds(pipeline: &MutationPipeline, pattern: &str) -> bool {
    let result = pipeline
        .store()
        .execute_query_str(&format!("{PREFIXES} ASK {{ {pattern} }}"))
        .expect("ask");
    String::from_utf8(result.payload)
        .expect("utf8")
        .contains("true")
}

/// Persons need a name; their friends must be persons (a nested path and class).
fn add_shapes(pipeline: &MutationPipeline) {
    update(
        pipeline,
        &format!(
            "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                ex:Person a sh:NodeShape ; sh:targetClass ex:Person ;
                  sh:property [ sh:path ex:name ; sh:minCount 1 ] ;
                  sh:property [ sh:path ex:friend ; sh:class ex:Person ] .
            }} }}"
        ),
    )
    .expect("shapes that no data violates are accepted");
}

#[test]
fn enforce_rejects_what_a_commit_introduces_and_changes_nothing() {
    let pipeline = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    add_shapes(&pipeline);
    let rejected = update(&pipeline, "INSERT DATA { ex:a a ex:Person }");
    assert!(
        matches!(rejected, Err(MutationError::Rejected(_))),
        "{rejected:?}"
    );
    assert!(!holds(&pipeline, "ex:a a ex:Person"));
    update(
        &pipeline,
        "INSERT DATA { ex:a a ex:Person ; ex:name \"A\" }",
    )
    .expect("valid");
    assert!(holds(&pipeline, "ex:a ex:name \"A\""));
    // A change elsewhere along a path: ex:b becomes a friend that isn't a person.
    let rejected = update(&pipeline, "INSERT DATA { ex:a ex:friend ex:b }");
    assert!(matches!(rejected, Err(MutationError::Rejected(_))));
    update(
        &pipeline,
        "INSERT DATA { ex:a ex:friend ex:b . ex:b a ex:Person ; ex:name \"B\" }",
    )
    .expect("valid together");
    // Removing what makes it valid is rejected too.
    let rejected = update(&pipeline, "DELETE DATA { ex:b ex:name \"B\" }");
    assert!(matches!(rejected, Err(MutationError::Rejected(_))));
    assert!(holds(&pipeline, "ex:b ex:name \"B\""));
}

#[test]
fn data_that_was_invalid_before_does_not_block_other_commits() {
    let pipeline = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    add_shapes(&pipeline);
    // A bulk load doesn't pass the gate: ex:old is a person without a name.
    let mut file = tempfile::Builder::new()
        .suffix(".nt")
        .tempfile()
        .expect("file");
    writeln!(
        file,
        "<http://example.com/old> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.com/Person> ."
    )
    .expect("write");
    pipeline
        .store()
        .bulk_load(&BulkLoadRequest {
            files: vec![file.path().to_path_buf()],
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: Some(nrese_store::InvalidStatements::Strict),
        })
        .expect("load");
    update(
        &pipeline,
        "INSERT DATA { ex:new a ex:Person ; ex:name \"N\" }",
    )
    .expect("an unrelated commit");
    update(
        &pipeline,
        "INSERT DATA { ex:old ex:note \"still unnamed\" }",
    )
    .expect("a commit on the invalid node that doesn't add a result");
}

#[test]
fn report_and_warning_level_gates_let_commits_through() {
    let reporting = pipeline(ShaclGate::Report);
    add_shapes(&reporting);
    update(&reporting, "INSERT DATA { ex:a a ex:Person }").expect("reported, not rejected");
    assert!(holds(&reporting, "ex:a a ex:Person"));

    // A warning (the severity of the shape that reports it) passes a gate that enforces
    // violations only.
    let enforcing = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    update(
        &enforcing,
        &format!(
            "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                ex:Soft a sh:NodeShape ; sh:targetClass ex:Thing ;
                  sh:property [ sh:path ex:label ; sh:minCount 1 ; sh:severity sh:Warning ] .
            }} }}"
        ),
    )
    .expect("shapes");
    update(&enforcing, "INSERT DATA { ex:t a ex:Thing }").expect("a warning only");
    let strict = pipeline(ShaclGate::Enforce(GateSeverity::Warning));
    update(
        &strict,
        &format!(
            "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                ex:Soft a sh:NodeShape ; sh:targetClass ex:Thing ;
                  sh:property [ sh:path ex:label ; sh:minCount 1 ; sh:severity sh:Warning ] .
            }} }}"
        ),
    )
    .expect("shapes");
    assert!(matches!(
        update(&strict, "INSERT DATA { ex:t a ex:Thing }"),
        Err(MutationError::Rejected(_))
    ));
}

#[test]
fn shapes_that_existing_data_violates_are_rejected() {
    let pipeline = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    update(&pipeline, "INSERT DATA { ex:a a ex:Person }").expect("no shapes yet");
    let rejected = update(
        &pipeline,
        &format!(
            "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                ex:Person a sh:NodeShape ; sh:targetClass ex:Person ;
                  sh:property [ sh:path ex:name ; sh:minCount 1 ] .
            }} }}"
        ),
    );
    assert!(matches!(rejected, Err(MutationError::Rejected(_))));
}

/// RSH-07: the gate validates on the write's resources, its SHACL-SPARQL queries included. A
/// query past the write's memory (the server's query memory, 64 KiB here: forty subjects of
/// ex:p make a 64,000-row product) stops the validation, and the write fails with that
/// memory error, under a gate that only reports too: a stopped validation is no verdict to
/// commit past. Nothing is committed.
#[test]
fn a_validation_past_the_writes_memory_fails_the_write_under_any_gate() {
    let pipeline = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Report,
        total_query_memory_bytes: 64 * 1024,
        ..StoreConfig::in_memory()
    });
    let wide = "SELECT $this ?value ?b ?c WHERE { ?value <http://example.com/p> ?x .
        ?b <http://example.com/p> ?y . ?c <http://example.com/p> ?z }";
    update(
        &pipeline,
        &format!(
            "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
                ex:Wide a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql [ sh:select '''{wide}''' ] .
            }} }}"
        ),
    )
    .expect("without data the query is empty");
    let data: String = (0..40).map(|i| format!("ex:s{i} ex:p ex:o . ")).collect();
    let refused = update(&pipeline, &format!("INSERT DATA {{ {data} }}"));
    assert!(
        matches!(&refused, Err(MutationError::Store { source, .. }) if source.is_memory_limit()),
        "{refused:?}"
    );
    assert!(!holds(&pipeline, "ex:s0 ex:p ex:o"));
}

/// A pattern past the size limit of a compiled regular expression, and one within it. The value
/// "a" matches neither.
const PAST_THE_LIMIT: &str = "^([a-z]{1000}){1000}$";
const WITHIN_THE_LIMIT: &str = "^b$";

/// A SELECT constraint that the values of `ex:p` on `ex:a` violate by matching `pattern`, and an
/// ASK validator that they violate by not matching it, each with whether the value "a" conforms.
fn pattern_constraints(pattern: &str) -> [(String, bool); 2] {
    let select = format!(
        "ex:Select a sh:NodeShape ; sh:targetNode ex:a ; sh:sparql ex:Q .
         ex:Q sh:select '''SELECT $this WHERE {{
             $this <http://example.com/p> ?v FILTER REGEX(?v, \"{pattern}\") }}''' ."
    );
    let ask = format!(
        "ex:C a sh:ConstraintComponent ; sh:parameter [ sh:path ex:checked ] ;
           sh:validator [ a sh:SPARQLAskValidator ;
             sh:ask '''ASK {{ FILTER REGEX($value, \"{pattern}\") }}''' ] .
         ex:Ask a sh:PropertyShape ; sh:targetNode ex:a ; sh:path ex:p ; ex:checked true ."
    );
    [(select, true), (ask, false)]
}

/// Spec: a constraint that needs a regular expression past this engine's size limit is a
/// validation failure for a gate. The enforcing gate refuses the write with the failure, which
/// names the limit, and nothing is committed; the reporting gate commits it. Within the limit
/// the verdict decides.
#[test]
fn a_constraint_past_the_pattern_size_limit_is_a_failure_for_the_gate() {
    let insert = "INSERT DATA { ex:a ex:p \"a\" }";
    for gate in [
        ShaclGate::Enforce(GateSeverity::Violation),
        ShaclGate::Report,
    ] {
        for (pattern, fails) in [(PAST_THE_LIMIT, true), (WITHIN_THE_LIMIT, false)] {
            for (shape, conforms) in pattern_constraints(pattern) {
                let pipeline = pipeline(gate);
                install_shape(&pipeline, &shape);
                let written = update(&pipeline, insert);
                let commits = gate == ShaclGate::Report || (conforms && !fails);
                assert_eq!(written.is_ok(), commits, "{gate:?}, {shape}: {written:?}");
                assert_eq!(
                    holds(&pipeline, "ex:a ex:p \"a\""),
                    commits,
                    "{gate:?}, {shape}"
                );
                if let Err(error) = written {
                    let MutationError::Rejected(reject) = error else {
                        panic!("a rejection: {error:?}")
                    };
                    let report = reject.shacl.as_ref().expect("SHACL refusal report");
                    let named = report.failures.iter().any(|text| text.contains("1 MiB"));
                    assert_eq!(named, fails, "{shape}: {report:?}");
                }
            }
        }
    }
}

/// Spec (`nrese_shacl::validate_shapes_change`): a commit can't be refused by what it removes.
/// The stored data has a value that a constraint past the pattern size limit applies to, and
/// violates the same shape's `sh:minCount`. A write that brings the constraint's query within the
/// limit is accepted, and so is one that removes the value.
#[test]
fn a_write_that_removes_the_need_of_a_pattern_past_the_size_limit_is_accepted() {
    // Both the shapes and the data are loaded without passing the gate.
    let shapes = format!(
        r#"<http://example.com/Select> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> .
<http://example.com/Select> <http://www.w3.org/ns/shacl#targetNode> <http://example.com/a> .
<http://example.com/Select> <http://www.w3.org/ns/shacl#sparql> <http://example.com/Q> .
<http://example.com/Q> <http://www.w3.org/ns/shacl#select> "SELECT $this WHERE {{ $this <http://example.com/p> ?v FILTER REGEX(?v, \"{PAST_THE_LIMIT}\") }}" .
<http://example.com/Select> <http://www.w3.org/ns/shacl#property> <http://example.com/Named> .
<http://example.com/Named> <http://www.w3.org/ns/shacl#path> <http://example.com/name> .
<http://example.com/Named> <http://www.w3.org/ns/shacl#minCount> "1"^^<http://www.w3.org/2001/XMLSchema#integer> ."#
    );
    let replace = format!(
        "DELETE {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ ex:Q sh:select ?query }} }}
         INSERT {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ ex:Q sh:select ?within }} }}
         WHERE {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ ex:Q sh:select ?query }}
                  BIND(REPLACE(?query, \"1000\", \"2\") AS ?within) }}"
    );
    let enforce = ShaclGate::Enforce(GateSeverity::Violation);
    let remove = "DELETE DATA { ex:a ex:p \"a\" }";
    for (gate, write) in [
        (enforce, replace.as_str()),
        (enforce, remove),
        (ShaclGate::Report, replace.as_str()),
        (ShaclGate::Report, remove),
    ] {
        let pipeline = pipeline(gate);
        load_shapes(&pipeline, &shapes);
        load_ntriples(
            pipeline.store(),
            GraphTarget::DefaultGraph,
            "<http://example.com/a> <http://example.com/p> \"a\" .",
        );
        let written = update(&pipeline, write);
        assert!(written.is_ok(), "{gate:?}, {write}: {written:?}");
    }
}

/// Spec: a write that takes a pattern away is accepted where the shapes it leaves have room, even
/// if those before it have none beside them.
#[test]
fn a_write_that_leaves_shapes_with_room_is_accepted() {
    let shape = |i: usize| {
        format!(
            r#"<http://example.com/S{i}> <http://www.w3.org/ns/shacl#targetNode> "a" .
<http://example.com/S{i}> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> .
<http://example.com/S{i}> <http://www.w3.org/ns/shacl#pattern> "^(\\w{{1,15}}|{i})$" ."#
        )
    };
    let shapes: Vec<String> = (0..10).map(shape).collect();
    let pipeline = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        total_query_memory_bytes: 32 << 20,
        ..StoreConfig::in_memory()
    });
    load_shapes(&pipeline, &shapes.join("\n"));
    let written = update(
        &pipeline,
        &format!("DELETE WHERE {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ ex:S9 sh:pattern ?p }} }}"),
    );
    assert!(written.is_ok(), "{written:?}");
}

/// Spec: a write that changes shapes answers only for the violations it introduces, however little
/// memory there is: one that takes a pattern away is accepted beside an old violation. Where the
/// patterns before and after don't fit together, an old violation can't be told from a new one:
/// the write fails for its memory, never with a verdict; without a violation there is nothing to
/// tell apart, and it is accepted.
#[test]
fn old_violations_are_not_the_shapes_writes_where_memory_is_short() {
    let sh = "http://www.w3.org/ns/shacl#";
    let patterns: String = (0..20)
        .map(|i| {
            format!(
                "<http://example.com/S{i}> <{sh}targetNode> \"a\" .\n\
                 <http://example.com/S{i}> <{sh}pattern> \"^(\\\\w{{1,15}}|{i})$\" .\n"
            )
        })
        .collect();
    let violated = format!(
        "<http://example.com/V> <{sh}targetNode> <http://example.com/x> .\n\
         <http://example.com/V> <{sh}nodeKind> <{sh}Literal> .\n"
    );
    let graph = DEFAULT_SHAPES_GRAPH;
    let take_one = format!("DELETE WHERE {{ GRAPH <{graph}> {{ ex:S9 sh:pattern ?p }} }}");
    let change_all = format!(
        "DELETE {{ GRAPH <{graph}> {{ ?s sh:pattern ?p }} }}
         INSERT {{ GRAPH <{graph}> {{ ?s sh:pattern ?q }} }}
         WHERE {{ GRAPH <{graph}> {{ ?s sh:pattern ?p }}
                  BIND(CONCAT(STRBEFORE(?p, \"15\"), \"14\", STRAFTER(?p, \"15\")) AS ?q) }}"
    );
    for (write, old, accepted) in [
        (&take_one, violated.as_str(), true),
        (&change_all, violated.as_str(), false),
        (&change_all, "", true),
    ] {
        let pipeline = pipeline_with(StoreConfig {
            shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
            // For twenty of the patterns while one more is built, not for forty.
            total_query_memory_bytes: 36 << 20,
            ..StoreConfig::in_memory()
        });
        load_shapes(&pipeline, &format!("{patterns}{old}"));
        let written = update(&pipeline, write);
        let for_memory = matches!(&written, Err(MutationError::Store { source, .. }) if source.is_memory_limit());
        assert_eq!(
            (written.is_ok(), for_memory),
            (accepted, !accepted),
            "{write}, {old}: {written:?}"
        );
    }
}

/// Spec (`budgets.pattern_text`): a pattern longer than the store's limit is refused by the
/// setting's name in an update and in a shape; one at the limit is accepted, and without a limit any.
#[test]
fn a_pattern_past_the_stores_limit_is_refused_in_updates_and_shapes() {
    let pattern = "a".repeat(40);
    let filtered =
        format!("INSERT {{ ex:s ex:p 1 }} WHERE {{ FILTER REGEX(\"b\", \"{pattern}|b\") }}");
    let shaped = format!(
        "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
            ex:S sh:targetNode ex:a ; sh:pattern \"{pattern}|b\" }} }}"
    );
    for (limit, accepted) in [(41, false), (42, true), (0, true)] {
        let pipeline = pipeline_with(StoreConfig {
            pattern_limits: PatternLimits {
                text: limit,
                ..PatternLimits::DEFAULT
            },
            ..StoreConfig::in_memory()
        });
        for write in [&filtered, &shaped] {
            let written = update(&pipeline, write);
            assert_eq!(written.is_ok(), accepted, "{limit}, {write}: {written:?}");
            let mut told = String::new();
            let mut error = written.as_ref().err().map(|e| e as &dyn std::error::Error);
            while let Some(e) = error {
                told.push_str(&e.to_string());
                error = e.source();
            }
            let named = told.contains("budgets.pattern_text");
            assert_eq!(named, !accepted, "{write}: {told}");
        }
    }
}

/// Spec: a store that holds a shape with a pattern past its limit refuses every write, and the refusal and what
/// the store says of its shapes tell how to get out: which shape it is, also where it has no IRI, and which
/// setting can be raised.
#[test]
fn a_stored_pattern_past_the_limit_is_told_with_its_shape_and_the_setting() {
    let dir = tempfile::tempdir().expect("a directory");
    let config = |text: usize| StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        pattern_limits: PatternLimits {
            text,
            ..PatternLimits::DEFAULT
        },
        ..StoreConfig::on_disk(dir.path())
    };
    let before = pipeline_with(config(2));
    let shapes = format!(
        "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
            ex:S sh:targetNode ex:a ; sh:property [ sh:path ex:code ; sh:pattern \"ab\" ] }} }}"
    );
    update(&before, &shapes).expect("within the limit");
    drop(before);
    let after = pipeline_with(config(1));
    let refused =
        update(&after, "INSERT DATA { ex:x ex:y ex:z }").expect_err("the shapes don't compile");
    let gate = after.store().shacl_gate_state();
    let told = [
        format!("{refused:?}"),
        gate.not_counted.expect("the shapes don't compile"),
    ];
    for told in told {
        for part in [
            "(budgets.pattern_text, which the server's operator can raise)",
            "(sh:path <http://example.com/code>, in shape <http://example.com/S>)",
        ] {
            assert!(told.contains(part), "{part}: {told}");
        }
    }
    drop(after);
    let raised = pipeline_with(config(2));
    update(&raised, "INSERT DATA { ex:x ex:y ex:z }").expect("within the limit");
}

/// Spec (`budgets.pattern_work`): a shape whose pattern has very many large classes is refused by the
/// setting's name, and stored where the setting is no limit.
#[test]
fn a_shape_with_many_large_classes_follows_the_stores_limit() {
    let classes = r"\\W|".repeat(1_600);
    let shape = format!(
        "INSERT DATA {{ GRAPH <{DEFAULT_SHAPES_GRAPH}> {{
            ex:S sh:targetNode ex:a ; sh:pattern \"{classes}[ab]\" }} }}"
    );
    for (work, accepted) in [
        (0, true),
        (PatternLimits::DEFAULT.work, true),
        (1 << 26, false),
    ] {
        let pipeline = pipeline_with(StoreConfig {
            pattern_limits: PatternLimits {
                work,
                ..PatternLimits::DEFAULT
            },
            ..StoreConfig::in_memory()
        });
        let written = update(&pipeline, &shape);
        assert_eq!(written.is_ok(), accepted, "{work}: {written:?}");
        let stored = format!("GRAPH <{DEFAULT_SHAPES_GRAPH}> {{ ex:S sh:targetNode ex:a }}");
        assert_eq!(holds(&pipeline, &stored), accepted, "{work}");
        let told = format!("{written:?}");
        assert_eq!(told.contains("budgets.pattern_work"), !accepted, "{told}");
    }
}

/// Spec (`budgets.pattern_text`): 0 is no limit, not the default. Under the flag `x` the spaces are no
/// part of the pattern.
#[test]
fn a_store_without_a_limit_takes_a_pattern_past_the_default() {
    let long = format!("a{}", " ".repeat(1 << 18));
    let write =
        format!("INSERT {{ ex:s ex:p 1 }} WHERE {{ FILTER REGEX(\"a\", \"{long}\", \"x\") }}");
    let default = PatternLimits::DEFAULT.text;
    for (limit, accepted) in [(default, false), (0, true)] {
        let pipeline = pipeline_with(StoreConfig {
            pattern_limits: PatternLimits {
                text: limit,
                ..PatternLimits::DEFAULT
            },
            ..StoreConfig::in_memory()
        });
        let written = update(&pipeline, &write);
        assert_eq!(written.is_ok(), accepted, "{limit}");
        assert_eq!(holds(&pipeline, "ex:s ex:p 1"), accepted, "{limit}");
    }
}

/// Spec: a report that fits the write's envelope can still have
/// results omitted if their refusal text cannot fit alongside it.
#[test]
fn the_refusal_omits_results_that_would_exceed_the_writes_memory() {
    let rejected = refuse_with_message(&"x".repeat(96 * 1024));
    let refusal = rejected.shacl.as_ref().expect("SHACL refusal report");
    assert_eq!((refusal.results.len(), refusal.results_omitted), (0, 1));
    assert!(rejected.explanation.is_none());
}

/// Spec: results whose refusal text fits the write's memory
/// alongside the report are listed whole.
#[test]
fn the_refusal_lists_results_that_fit_the_writes_memory() {
    let message = "x".repeat(24 * 1024);
    let rejected = refuse_with_message(&message);
    let refusal = rejected.shacl.as_ref().expect("SHACL refusal report");
    assert_eq!((refusal.results.len(), refusal.results_omitted), (1, 0));
    assert_eq!(refusal.results[0].messages, [message]);
}

fn refuse_with_message(message: &str) -> Box<MutationReject> {
    let pipeline = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        shacl_reject_results: None,
        total_query_memory_bytes: 256 * 1024,
        ..StoreConfig::in_memory()
    });
    load_shapes(
        &pipeline,
        &format!(
            "<http://example.com/RequiresName> <http://www.w3.org/ns/shacl#targetClass> <http://example.com/Person> .
             <http://example.com/RequiresName> <http://www.w3.org/ns/shacl#path> <http://example.com/name> .
             <http://example.com/RequiresName> <http://www.w3.org/ns/shacl#minCount> \"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .
             <http://example.com/RequiresName> <http://www.w3.org/ns/shacl#message> \"{message}\" ."
        ),
    );
    refuse(&pipeline, "INSERT DATA { ex:ada a ex:Person }")
}

/// Loads `ntriples` into the shapes graph without passing the gate (a bulk load doesn't).
fn load_shapes(pipeline: &MutationPipeline, ntriples: &str) {
    load_ntriples(
        pipeline.store(),
        GraphTarget::NamedGraph(DEFAULT_SHAPES_GRAPH.to_owned()),
        ntriples,
    );
}

fn load_ntriples(store: &StoreService, graph: GraphTarget, ntriples: &str) {
    let mut file = tempfile::Builder::new()
        .suffix(".nt")
        .tempfile()
        .expect("file");
    writeln!(file, "{ntriples}").expect("write");
    store
        .bulk_load(&BulkLoadRequest {
            files: vec![file.path().to_path_buf()],
            replace: false,
            graph,
            invalid: Some(nrese_store::InvalidStatements::Strict),
        })
        .expect("load");
}

/// SHACL §1.5: a shapes graph with `sh:entailment E` the processor doesn't support makes
/// every validation fail, a shapes graph with nothing else included: the
/// enforcing gate rejects a write, though no shape constrains anything. The refusal lists
/// the failure texts in order, up to the limit (docs/ops/http-api.md, docs/design/shacl.md).
#[test]
fn a_shapes_graph_asking_for_an_unsupported_entailment_fails_the_gate() {
    let pipeline = pipeline_with(StoreConfig {
        shacl_gate: ShaclGate::Enforce(GateSeverity::Violation),
        shacl_reject_results: Some(1),
        ..StoreConfig::in_memory()
    });
    load_shapes(
        &pipeline,
        "<http://example.com/S> <http://www.w3.org/ns/shacl#entailment> <urn:z> .
         <http://example.com/S> <http://www.w3.org/ns/shacl#entailment> <urn:a> .",
    );
    let rejected = refuse(&pipeline, "INSERT DATA { ex:a ex:name \"A\" }");
    let report = rejected.shacl.as_ref().expect("SHACL refusal report");
    assert_eq!(
        report.failures,
        [
            "the shapes graph asks for the entailment regime <urn:a> (sh:entailment), \
          which this processor doesn't support"
        ]
    );
    assert_eq!(report.failures_omitted, 1);
    assert!(report.results.is_empty());
    assert_eq!(report.results_omitted, 0);
    assert!(rejected.explanation.is_none());
    assert!(!holds(&pipeline, "ex:a ex:name \"A\""));
}

/// On the gate's side: a shapes graph that asks for an unsupported
/// entailment, and holds nothing else, can be removed under the enforcing gate: the commit
/// that clears it leaves no failure, and the state before's failures aren't the commit's.
#[test]
fn a_shapes_graph_asking_for_an_unsupported_entailment_can_be_removed() {
    let pipeline = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    load_shapes(
        &pipeline,
        "<http://example.com/S> <http://www.w3.org/ns/shacl#entailment> <http://www.w3.org/ns/entailment/RDFS> .",
    );
    update(&pipeline, &format!("CLEAR GRAPH <{DEFAULT_SHAPES_GRAPH}>"))
        .expect("clearing the shapes graph is accepted");
    update(&pipeline, "INSERT DATA { ex:a ex:name \"A\" }").expect("then writes are accepted");
}

/// Through the gate: a constraint whose query computes its result's path
/// (`urn:computed-path`, which no statement uses) has that result before and after a write
/// that stores the very IRI as an unrelated statement's predicate. The write introduces no
/// result, so the enforcing gate accepts it.
#[test]
fn a_write_that_stores_a_term_a_constraint_computed_is_accepted() {
    let pipeline = pipeline(ShaclGate::Enforce(GateSeverity::Violation));
    load_shapes(
        &pipeline,
        r#"<http://example.com/S> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> .
<http://example.com/S> <http://www.w3.org/ns/shacl#targetNode> <http://example.com/a> .
<http://example.com/S> <http://www.w3.org/ns/shacl#sparql> _:q .
_:q <http://www.w3.org/ns/shacl#select> "SELECT $this (IRI(CONCAT(\"urn:computed-\", \"path\")) AS ?path) WHERE { }" ."#,
    );
    update(&pipeline, "INSERT DATA { ex:z <urn:computed-path> ex:w }")
        .expect("a write that introduces no result is accepted");
    assert!(holds(&pipeline, "ex:z <urn:computed-path> ex:w"));
}

/// SS-22: a validation request runs on its caller's cancellation (the server cancels it at
/// its deadline and when the client is gone): cancelled, it stops with that, not a report.
#[test]
fn a_cancelled_validation_request_stops() {
    let pipeline = pipeline(ShaclGate::Off);
    add_shapes(&pipeline);
    update(&pipeline, "INSERT DATA { ex:a a ex:Person }").expect("no gate");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let outcome = pipeline.store().validate_shacl(
        &ReadScope::All,
        &ShaclValidationRequest::default(),
        &cancellation,
    );
    assert!(
        matches!(
            outcome,
            Err(StoreError::SparqlEvaluation(
                QueryEvaluationError::Cancelled
            ))
        ),
        "{outcome:?}"
    );
}

mod first_same_as {
    use super::*;
    use crate::equality_rule_names_tests::EQUALITY_N3;
    use nrese_rdf::NamedNodeRef;
    use nrese_reasoner::UserRules;
    use nrese_store::RejectKind;

    const SAME_AS: NamedNodeRef<'static> =
        NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");

    fn first_equality_refusal(mode: ReasoningMode, data: &str, target: &str, link: &str) {
        let mut reasoner = ReasonerConfig::for_mode(mode);
        if mode == ReasoningMode::Custom {
            let rules =
                Arc::new(UserRules::n3("equality.n3", EQUALITY_N3).expect("equality rules"));
            reasoner = reasoner.with_rules(Some(rules)).expect("custom rules");
        }
        let create = |shacl_gate| {
            let store = Arc::new(
                StoreService::new(StoreConfig {
                    equality_by_representatives: true,
                    equality_compact: true,
                    shacl_gate,
                    ..StoreConfig::in_memory()
                })
                .expect("store"),
            );
            load_ntriples(&store, GraphTarget::DefaultGraph, data);
            load_ntriples(
                &store,
                GraphTarget::NamedGraph(DEFAULT_SHAPES_GRAPH.to_owned()),
                &format!(
                    "<http://example.com/S> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#NodeShape> .\n\
                     <http://example.com/S> <http://www.w3.org/ns/shacl#targetNode> <http://example.com/{target}> .\n\
                     <http://example.com/S> <http://www.w3.org/ns/shacl#property> _:noP .\n\
                     _:noP <http://www.w3.org/ns/shacl#path> <http://example.com/p> .\n\
                     _:noP <http://www.w3.org/ns/shacl#maxCount> \"0\"^^<http://www.w3.org/2001/XMLSchema#integer> ."
                ),
            );
            // Leave materialisation to the first reasoned write after the bulk load.
            let pipeline =
                MutationPipeline::new(store, Arc::new(ReasonerService::new(reasoner.clone())));
            let before = pipeline.store().read_snapshot(None).expect("base snapshot");
            assert_eq!(before.lookup(SAME_AS.into()), None, "base dictionary");
            assert_eq!(before.identity().equality, None, "base equality reading");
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
                .expect("full validation")
        };
        let write =
            format!("PREFIX owl: <http://www.w3.org/2002/07/owl#> INSERT DATA {{ {link} }}");
        let reference = create(ShaclGate::Off);
        let before = full(&reference);
        assert!(before.applicable && before.report.conforms(), "{before:?}");
        update(&reference, &write).expect("gate-off write publishes");
        let after = reference
            .store()
            .read_snapshot(None)
            .expect("published snapshot");
        let same_as = after.lookup(SAME_AS.into()).expect("published owl:sameAs");
        // Compact equality is stored only under a built-in ruleset: custom-only rules keep the
        // replicated reading, so the published reading stays unset there.
        let reading = (mode != ReasoningMode::Custom).then_some(same_as);
        assert_eq!(after.identity().equality, reading);
        let expected = full(&reference);
        assert!(
            expected.applicable && expected.report.failures.is_empty(),
            "{expected:?}"
        );
        assert!(!expected.report.conforms(), "{expected:?}");

        let enforced = create(ShaclGate::Enforce(GateSeverity::Violation));
        eprintln!(
            "{mode:?}: {data}; {write}; equality reading None -> {reading:?} on the gate-off twin; full validation rejects"
        );
        let outcome = update(&enforced, &write);
        assert!(
            matches!(&outcome, Err(MutationError::Rejected(reject)) if reject.kind == RejectKind::ShapesViolated),
            "the gate should refuse the new violation found by full validation: {outcome:?}"
        );
    }

    // Run the cases independently so a panic in one mode leaves the other verdicts visible.
    macro_rules! compact_mode {
        ($module:ident, $mode:ident) => {
            mod $module {
                use super::*;

                /// Spec (docs/design/shacl.md, commit gate): the first equality between
                /// properties is refused if the target gains a forbidden value.
                #[test]
                fn refuses_first_equality_between_properties_with_a_forbidden_value() {
                    first_equality_refusal(
                        ReasoningMode::$mode,
                        "<http://example.com/a> <http://example.com/q> <http://example.com/b> .",
                        "a",
                        "ex:q owl:sameAs ex:p .",
                    );
                }

                /// Spec (docs/design/shacl.md, commit gate): the first equality between
                /// individuals is refused if the target gains a forbidden value.
                #[test]
                fn refuses_first_equality_between_individuals_with_a_forbidden_value() {
                    first_equality_refusal(
                        ReasoningMode::$mode,
                        "<http://example.com/y> <http://example.com/p> <http://example.com/z> .",
                        "x",
                        "ex:x owl:sameAs ex:y .",
                    );
                }
            }
        };
    }

    compact_mode!(owl2_rl, Owl2Rl);
    compact_mode!(rdfs_plus, RdfsPlus);
    compact_mode!(owl_horst, OwlHorst);
    compact_mode!(owl2_dl, Owl2Dl);
    compact_mode!(custom_equality_rules, Custom);
}
