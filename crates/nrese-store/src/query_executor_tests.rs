#![allow(clippy::disallowed_methods)] // the tests' own texts

use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_sparql::QueryEvaluationError;
use std::sync::Arc;

struct CancellingWriter<'a> {
    token: &'a CancellationToken,
    bytes: Vec<u8>,
}

impl Write for CancellingWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        self.token.cancel();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fixture() -> (Engine, PreparedQuery, StoreSettings) {
    let store = crate::StoreService::new(crate::StoreConfig {
        ql_rewriting: crate::QlRewritingMode::On,
        ..crate::StoreConfig::in_memory()
    })
    .unwrap();
    let engine = store.engine().clone();
    let data = "@prefix : <http://example.org/> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        :Employee rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :worksFor ;
            owl:someValuesFrom :Organisation ] .
        :ann a :Employee ; :worksFor :acme .";
    let mut tx = engine.transaction();
    for q in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(q.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let prepared = PreparedQuery::parse(&SparqlQueryRequest::all(
        "SELECT ?x WHERE { ?x <http://example.org/worksFor> ?y }",
    ))
    .unwrap();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)
        .expect("setup: QL rewriting over the RL closure");
    (engine, prepared, store.query_settings().clone())
}

#[test]
fn preparation_cancellation_is_an_error_and_the_original_report_is_retained() {
    let (engine, prepared, settings) = fixture();
    let snapshot = engine.snapshot();
    let token = CancellationToken::new();
    token.cancel();
    let mut bytes = Vec::new();
    assert!(matches!(
        run_query(
            &snapshot,
            &prepared,
            &settings,
            &token,
            &nrese_exec::Envelope::unlimited(),
            &mut bytes,
            |_| -> (Vec<u8>, fn(_) -> _) { panic!("cancelled before reporting") },
        ),
        Err(StoreError::SparqlEvaluation(
            QueryEvaluationError::Cancelled
        ))
    ));
    assert!(bytes.is_empty());
    let token = CancellationToken::new();
    let successful = run_query(
        &snapshot,
        &prepared,
        &settings,
        &token,
        &nrese_exec::Envelope::unlimited(),
        &mut bytes,
        |report| {
            assert_eq!(report.unwrap().checks, 1);
            (Vec::new(), |_| None)
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        (successful.patterns, successful.realised, successful.checks),
        (0, 1, 1)
    );
    let cached = run_query(
        &snapshot,
        &prepared,
        &settings,
        &token,
        &nrese_exec::Envelope::unlimited(),
        std::io::sink(),
        |_| (Vec::new(), |_| None),
    )
    .unwrap()
    .unwrap();
    assert_eq!((cached.realised, cached.checks), (1, 0));
}

#[test]
fn reporting_keeps_its_snapshot_and_options_and_precedes_cached_bytes() {
    let (engine, mut prepared, mut settings) = fixture();
    settings.result_cache = Some(Arc::new(nrese_sparql::ResultCache::new(1 << 20)));
    let snapshot = engine.snapshot();
    let token = CancellationToken::new();
    let mut first = Vec::new();
    run_query(
        &snapshot,
        &prepared,
        &settings,
        &token,
        &nrese_exec::Envelope::unlimited(),
        &mut first,
        |_| {
            // Mutating the engine during reporting must not change the answers' view.
            let mut tx = engine.transaction();
            tx.insert(
                nrese_rdf::Quad::new(
                    nrese_rdf::NamedNode::new_unchecked("http://example.org/bob"),
                    nrese_rdf::NamedNode::new_unchecked("http://example.org/worksFor"),
                    nrese_rdf::NamedNode::new_unchecked("http://example.org/acme"),
                    nrese_rdf::GraphName::DefaultGraph,
                )
                .as_ref(),
            );
            tx.commit().unwrap();
            (b"same-context".to_vec(), |_| None)
        },
    )
    .unwrap();
    let text = std::str::from_utf8(&first).unwrap();
    assert!(text.contains("ann") && !text.contains("bob"));
    let options = query_options(
        &snapshot,
        &prepared,
        &settings,
        &token,
        &nrese_exec::Envelope::unlimited(),
    );
    assert!(
        matches!(
            nrese_sparql::cached_output(
                &snapshot,
                &prepared.parsed.query,
                &options,
                prepared.media_type(),
                b"same-context"
            ),
            CachedOutput::Hit(..)
        ),
        "original key retained"
    );
    let mut bytes = Vec::new();
    let cancel = &token;
    let error = run_query(
        &snapshot,
        &prepared,
        &settings,
        &token,
        &nrese_exec::Envelope::unlimited(),
        &mut bytes,
        // A hit: the report that cancels is the one handed the kept status header.
        move |_| {
            (b"same-context".to_vec(), move |_| {
                cancel.cancel();
                None
            })
        },
    )
    .unwrap_err();
    assert!(matches!(
        error,
        StoreError::SparqlEvaluation(QueryEvaluationError::Cancelled)
    ));
    assert!(
        bytes.is_empty(),
        "reporting cancellation precedes cached bytes"
    );
    // Memory limits do not change cache identity, and copying a cached answer needs no query
    // operators or planning: only its key, which is charged.
    let pattern = nrese_sparql_syntax::visit::Node::Pattern(prepared.parsed.query.pattern());
    let key = pattern.held_bytes() * 2;
    let run = |prepared: &PreparedQuery, context: &[u8]| {
        let mut out = Vec::new();
        let memory = settings.query_envelope(prepared);
        let token = CancellationToken::new();
        run_query(
            &snapshot,
            prepared,
            &settings,
            &token,
            &memory,
            &mut out,
            |_| (context.to_vec(), |_| None),
        )
        .map(|_| out)
    };
    let refused = |result: StoreResult<Vec<u8>>| {
        matches!(
            result,
            Err(StoreError::SparqlEvaluation(
                QueryEvaluationError::MemoryLimit(_)
            ))
        )
    };
    // Holds the hit's key, and not the key with an evaluation's first allocation (96 bytes).
    prepared.memory_limit = Some(key + 48);
    assert_eq!(run(&prepared, b"same-context").unwrap(), first);
    // The control: a miss at the same limit holds its key and is refused at its evaluation, so
    // this limit can't hold one, and the hit above ran none.
    assert!(refused(run(&prepared, b"other-context")));
    // Without room for its key, a hit is answered as without the cache: here, refused.
    prepared.memory_limit = Some(0);
    assert!(refused(run(&prepared, b"same-context")));
    let token = CancellationToken::new();
    let mut writer = CancellingWriter {
        token: &token,
        bytes: Vec::new(),
    };
    assert!(matches!(
        run_query(
            &snapshot,
            &prepared,
            &settings,
            &token,
            &nrese_exec::Envelope::unlimited(),
            &mut writer,
            |_| (b"same-context".to_vec(), |_| None),
        ),
        Err(StoreError::SparqlEvaluation(
            QueryEvaluationError::Cancelled
        ))
    ));
    assert_eq!(
        writer.bytes, first,
        "cached output was accepted by the writer"
    );
}

#[test]
fn generic_serialization_checks_empty_and_boolean_delivery_cancellation() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let snapshot = engine.snapshot();
    for text in ["ASK {}", "SELECT ?x WHERE { VALUES ?x {} }"] {
        for format in [
            SolutionsResultFormat::Json,
            SolutionsResultFormat::Xml,
            SolutionsResultFormat::Tsv,
            SolutionsResultFormat::Csv,
        ] {
            let mut prepared = PreparedQuery::parse(&SparqlQueryRequest::all(text)).unwrap();
            prepared.solutions_format = format;
            for before_output in [true, false] {
                let answers =
                    evaluate_query(&snapshot, &prepared.parsed.query, &QueryOptions::default())
                        .unwrap();
                let token = CancellationToken::new();
                if before_output {
                    token.cancel();
                }
                let mut writer = CancellingWriter {
                    token: &token,
                    bytes: Vec::new(),
                };
                assert!(matches!(
                    serialize_answers(&prepared, answers, &mut writer, &token),
                    Err(StoreError::SparqlEvaluation(
                        QueryEvaluationError::Cancelled
                    ))
                ));
                assert_eq!(writer.bytes.is_empty(), before_output);
            }
        }
    }
}

#[test]
fn collected_response_keeps_the_first_preparation_report() {
    let store = crate::StoreService::new(crate::StoreConfig {
        ql_rewriting: crate::QlRewritingMode::On,
        ..crate::StoreConfig::in_memory()
    })
    .unwrap();
    store
        .update_str_ungated(
            "PREFIX : <http://example.org/>
        PREFIX owl: <http://www.w3.org/2002/07/owl#>
        PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
        INSERT DATA { :Employee rdfs:subClassOf [ a owl:Restriction ;
            owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
            :ann a :Employee ; :worksFor :acme . }",
        )
        .unwrap();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)
        .unwrap();
    store.use_reasoning_rules(Some(nrese_reasoner::rulesets::Ruleset::Owl2Rl.into()));
    let request =
        SparqlQueryRequest::all("SELECT ?x WHERE { ?x <http://example.org/worksFor> ?y }");
    let first = store.execute_query(&request).unwrap();
    let first_ql = first.ql.unwrap();
    assert_eq!((first_ql.checks, first_ql.realised), (1, 1));
    assert_eq!(first.completeness, Some(first_ql.completeness));
    let second = store.execute_query(&request).unwrap();
    assert_eq!(
        second.ql.unwrap().checks,
        0,
        "only the later operation uses the warm probe"
    );
    assert_eq!(first.payload, second.payload);
}

#[test]
fn scoped_query_refuses_a_closure_without_support_sets() {
    // Spec: A materialised closure with no program registered for support sets
    // refuses a scoped query and identifies reasoner.mode.
    let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store
        .update_str_ungated("INSERT DATA { GRAPH <urn:g> { <urn:a> <urn:p> <urn:b> } }")
        .unwrap();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Rl)
        .unwrap();
    let mut request =
        SparqlQueryRequest::all("SELECT ?p FROM <urn:g> WHERE { <urn:a> ?p <urn:b> }");
    request.inference_scope_dataset = true;
    let answer = store.execute_query(&request);
    assert!(
        matches!(
            &answer,
            Err(StoreError::SparqlEvaluation(
                QueryEvaluationError::ScopedInferenceUnavailable("reasoner.mode")
            ))
        ),
        "{answer:?}"
    );
}

#[test]
fn prepared_serializers_agree_with_standalone_execution_for_every_form_and_format() {
    // Written as a server writes, through the pipeline, so the version read carries the
    // certificate its QL rewriting comes with.
    let store = Arc::new(
        crate::StoreService::new(crate::StoreConfig {
            ql_rewriting: crate::QlRewritingMode::On,
            ..crate::StoreConfig::in_memory()
        })
        .unwrap(),
    );
    crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(nrese_reasoner::ReasonerService::new(
            nrese_reasoner::ReasonerConfig::for_mode(nrese_reasoner::ReasoningMode::Owl2Rl),
        )),
    )
    .apply(
        crate::MutationCommand::Update(crate::SparqlUpdateRequest::new(
            "PREFIX : <http://example.org/>
            PREFIX owl: <http://www.w3.org/2002/07/owl#>
            PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
            INSERT DATA { :Employee rdfs:subClassOf [ a owl:Restriction ;
                owl:onProperty :worksFor ; owl:someValuesFrom :Organisation ] .
                :ann a :Employee ; :worksFor :acme . :bob a :Employee . }",
        )),
        &crate::Requester::all(),
        &crate::MutationTicket::new(),
    )
    .unwrap();
    let settings = store.query_settings().clone();
    let snapshot = store.engine().snapshot();
    for text in [
        "SELECT ?x WHERE { ?x <http://example.org/worksFor> ?y } ORDER BY ?x",
        "ASK { <http://example.org/bob> <http://example.org/worksFor> ?y }",
        "CONSTRUCT { ?x <http://example.org/employed> true } WHERE { ?x <http://example.org/worksFor> ?y }",
        "DESCRIBE ?x WHERE { ?x <http://example.org/worksFor> ?y }",
    ] {
        for format in [
            SolutionsResultFormat::Json,
            SolutionsResultFormat::Xml,
            SolutionsResultFormat::Csv,
            SolutionsResultFormat::Tsv,
        ] {
            let mut prepared = PreparedQuery::parse(&SparqlQueryRequest::all(text)).unwrap();
            prepared.solutions_format = format;
            let token = CancellationToken::new();
            let mut expected = Vec::new();
            serialize(
                &snapshot,
                &prepared,
                &prepared.parsed.query,
                &query_options(
                    &snapshot,
                    &prepared,
                    &settings,
                    &token,
                    &nrese_exec::Envelope::unlimited(),
                ),
                &token,
                &mut expected,
            )
            .unwrap();
            let mut actual = Vec::new();
            let report = run_query(
                &snapshot,
                &prepared,
                &settings,
                &token,
                &nrese_exec::Envelope::unlimited(),
                &mut actual,
                |_| (Vec::new(), |_| None),
            )
            .unwrap()
            .unwrap();
            assert!(report.patterns > 0, "{text}");
            assert_eq!(actual, expected, "{text} {format:?}");
        }
    }
}

/// A prepared query's parse holds at the server only what its copies hold: what it held
/// ahead of them (its grant's spare, its envelope's credit) went back when the parse ended.
#[test]
fn a_parsed_query_holds_at_the_server_only_what_its_parse_holds() {
    let shared = nrese_exec::SharedBudget::new(1 << 30);
    let memory = nrese_exec::Envelope::new(Some(64 << 20), Some(Arc::clone(&shared)));
    // Prefixed names: the parse charges each IRI it builds from one (the text's own bytes
    // it doesn't copy, so absolute IRIs alone would charge nothing).
    let values: String = (0..5_000).map(|i| format!(" e:u{i}")).collect();
    let text =
        format!("PREFIX e: <http://e/> SELECT * WHERE {{ VALUES ?u {{{values} }} ?u ?p ?o }}");
    let request = SparqlQueryRequest::all(text);
    let prepared = PreparedQuery::parse_in(&request, None, Some(&memory)).expect("parsed");
    let held = (prepared.parsed._charge.as_ref()).map_or(0, nrese_exec::Reservation::bytes);
    assert!(held > 0, "the parse is charged");
    assert_eq!(shared.used(), held);
}

/// A copy the request's memory can't hold is refused with its own size, whatever spare the
/// parse held ahead of it.
#[test]
fn a_refused_copy_reports_its_own_size() {
    use nrese_rdf::charge::Charge;
    let shared = nrese_exec::SharedBudget::new(1 << 30);
    let memory = nrese_exec::Envelope::new(Some(256 << 10), Some(shared));
    let charge = ParseCharge::on(&memory);
    charge.take(1_000).expect("a small copy");
    let refused = charge
        .take(300 << 10)
        .expect_err("a copy past the request's limit");
    let exceeded =
        (refused.0.downcast_ref::<nrese_exec::BudgetExceeded>()).expect("a memory refusal");
    assert_eq!(exceeded.requested, 300 << 10);
}

/// Spec: a query whose SELECT aliases, written out where its HAVING reads them, nest deeper
/// than a parse allows is refused for that, with the message saying so, also where its text
/// uses a prefix only the repository's namespaces declare: read with them, it is refused for
/// its aliases, not for the prefix.
#[test]
fn a_having_on_aliases_past_the_limit_is_refused_for_them_beside_a_repository_prefix() {
    let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
    store
        .namespaces()
        .set("ex", "http://example.com/")
        .expect("setup: a repository namespace");
    let aliases: String = (1..200)
        .map(|i| format!(" (?a{} + 1 AS ?a{i})", i - 1))
        .collect();
    let text = format!(
        "SELECT ?g (?g + 0 AS ?a0){aliases} WHERE {{ ?x ex:in ?g }} GROUP BY ?g HAVING (?a199 > 0)"
    );
    let declared = format!("PREFIX ex: <http://example.com/> {text}");
    for (name, text) in [("the repository's prefix", &text), ("its own", &declared)] {
        let refused = store
            .prepare_query(&SparqlQueryRequest::all(text.as_str()))
            .err()
            .unwrap_or_else(|| panic!("{name}: read"));
        let crate::StoreError::SparqlSyntax(refused) = refused else {
            panic!("{name}: {refused}");
        };
        assert!(
            refused
                .message()
                .contains("SELECT aliases this HAVING names"),
            "{name}: {refused}"
        );
    }
}
