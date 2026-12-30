use super::*;
use nrese_engine::{Engine, EngineConfig};
use nrese_rdf_io::{RdfFormat, RdfParser};
use std::sync::Arc;

#[test]
fn scoped_update_preparation_refuses_search() {
    // Spec: Library callers supplying a scoped USING dataset get the typed
    // refusal from DELETE/INSERT WHERE before it can evaluate local search.
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let mut transaction = engine.transaction();
    let mut dataset = crate::QueryDatasetSpecification::new();
    dataset.set_default_graph(vec![nrese_rdf::NamedNode::new_unchecked("urn:ex:g").into()]);
    dataset.include_scoped_inference();
    let update = nrese_sparql_syntax::SparqlParser::new()
        .parse_update(
            r#"INSERT { <urn:ex:a> <urn:ex:p> ?o }
               WHERE { ?o <http://www.bigdata.com/rdf/search#search> "alpha" }"#,
        )
        .unwrap();
    let options = crate::UpdateOptions {
        using: Some(dataset),
        ..Default::default()
    };
    assert!(matches!(
        crate::apply_update(&mut transaction, &update, &options),
        Err(crate::UpdateError::Evaluation(
            QueryEvaluationError::ScopedInferenceUnavailable("store.search_scope")
        ))
    ));
}

#[test]
fn preparation_uses_the_executors_equality_view_at_the_probe_row_limit() {
    use nrese_engine::{EncodedTriple, QuadPattern};
    use nrese_rdf::NamedNodeRef;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] .
        :ann a :A ; :p :company . :alias owl:sameAs :ann .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let same_as = snapshot
        .lookup(NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#sameAs").into())
        .unwrap();
    let alias = snapshot
        .quads_for_pattern(&QuadPattern {
            predicate: Some(same_as),
            ..QuadPattern::all()
        })
        .next()
        .unwrap();
    let mut tx = engine.transaction();
    tx.remove_encoded(alias);
    tx.insert_inferred(EncodedTriple {
        subject: alias.subject,
        predicate: same_as,
        object: alias.object,
    });
    tx.commit().unwrap();
    engine.transaction().install(Some(same_as), None);
    let snapshot = engine.snapshot();
    let query = Query::parse("SELECT ?x WHERE { ?x <http://e/p> ?y } ORDER BY ?x", None).unwrap();
    for canonical in [false, true] {
        for early in [false, true] {
            let options = || QueryOptions {
                equality_closed: true,
                equality_canonical: canonical,
                equality_early_expansion: early,
                ql: Some(Arc::new(
                    crate::ql::QlRewriting::new(crate::ql::Closure { lists: true }).with_limits(
                        crate::ql::Limits {
                            check_rows: 2,
                            ..Default::default()
                        },
                    ),
                )),
                ..QueryOptions::default()
            };
            let expected = crate::plan_query(&snapshot, &query, &options())
                .unwrap()
                .ql
                .unwrap();
            assert_eq!(
                expected.checks,
                usize::from(canonical),
                "fixture straddles the row limit"
            );
            let options = options();
            for _ in 0..2 {
                let (prepared, report) = prepare_ql_query(&snapshot, &query, &options).unwrap();
                let report = report.unwrap();
                assert_eq!(
                    (report.patterns, report.realised, &report.completeness),
                    (expected.patterns, expected.realised, &expected.completeness)
                );
                let collect = |query: &Query, options: &QueryOptions| {
                    let crate::QueryResults::Solutions(rows) =
                        crate::evaluate_query(&snapshot, query, options).unwrap()
                    else {
                        panic!("solutions")
                    };
                    rows.map(|row| row.unwrap().get("x").unwrap().to_string())
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    collect(
                        &prepared,
                        &QueryOptions {
                            ql: None,
                            ..options.clone()
                        }
                    ),
                    collect(&query, &options)
                );
            }
        }
    }
}

#[test]
fn prepared_algebra_runs_ql_once_even_with_warm_probe_caches() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] .
        :ann a :A .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        ql: Some(Arc::new(crate::ql::QlRewriting::new(crate::ql::Closure {
            lists: true,
        }))),
        ..QueryOptions::default()
    };
    let query = Query::parse("ASK { <http://e/ann> <http://e/p> ?y }", None).unwrap();
    for warm in [false, true] {
        QL_STAGES.set(0);
        let (prepared, report) = prepare_ql_query(&snapshot, &query, &options).unwrap();
        assert!(matches!(prepared, Cow::Owned(_)));
        assert!(report.unwrap().patterns > 0);
        let execution = QueryOptions {
            ql: None,
            ..options.clone()
        };
        assert!(matches!(
            crate::evaluate_query(&snapshot, &prepared, &execution).unwrap(),
            crate::QueryResults::Boolean(true)
        ));
        assert_eq!(
            QL_STAGES.get(),
            1,
            "warm={warm}: count stages, not cached probes"
        );
    }
    let query = Query::parse("ASK { ?s <http://e/unrelated> ?o }", None).unwrap();
    assert!(matches!(
        prepare_ql_query(&snapshot, &query, &options).unwrap().0,
        Cow::Borrowed(_)
    ));
    for options in [
        QueryOptions::default(),
        QueryOptions {
            read_model: ReadModel::Asserted,
            ..options
        },
    ] {
        let (prepared, report) = prepare_ql_query(&snapshot, &query, &options).unwrap();
        assert!(matches!(prepared, Cow::Borrowed(_)));
        assert!(report.is_none());
    }
}

/// Spec: a query whose patterns were gathered searches for its join orders within one effort,
/// evaluated as it stands and prepared before, where the report hands that on; the rows are those of
/// a search without an end.
#[test]
fn a_gathered_query_searches_within_one_effort_on_both_routes() {
    use super::super::plan::{GATHERED_EFFORT, STATISTICS};
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
        :ann a :A ; :id 1 ; :e :bob . :bob :p :n ; :id 2 ; :e :cid . :cid :p :n ; :id 3 .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        ql: Some(Arc::new(crate::ql::QlRewriting::new(crate::ql::Closure {
            lists: true,
        }))),
        ..QueryOptions::default()
    };
    let text = "PREFIX : <http://e/> SELECT ?x ?k {
        ?x :p _:m ; :id [] , [] , [] , [] , [] . ?x :e* ?k . ?k :p _:m ; :id [] , [] , [] , [] , [] }";
    let query = Query::parse(text, None).unwrap();
    let (prepared, report) = prepare_ql_query(&snapshot, &query, &options).unwrap();
    assert!(report.unwrap().gathered);
    let asked = |query: &Query, options: &QueryOptions| {
        STATISTICS.set((0, 0));
        let crate::QueryResults::Solutions(rows) =
            crate::evaluate_query(&snapshot, query, options).unwrap()
        else {
            panic!("solutions")
        };
        // Each of the three with itself, and bob with cid, who share :n.
        assert_eq!(rows.map(Result::unwrap).count(), 4);
        STATISTICS.get().1
    };
    let execution = |gathered| QueryOptions {
        ql: None,
        gathered,
        ..options.clone()
    };
    let within = asked(&query, &options);
    assert!(within <= GATHERED_EFFORT + 12 * 6, "{within}");
    assert_eq!(asked(&prepared, &execution(true)), within);
    assert!(asked(&prepared, &execution(false)) > 10 * within);
}

/// Spec: with equal names expanded after the joins (`native/late.rs`), the parts of a gathered query that
/// are joined over representatives take from the one effort of the query too, and give its rows.
#[test]
fn parts_joined_over_representatives_take_from_the_query_s_effort() {
    use super::super::plan::{GATHERED_EFFORT, STATISTICS};
    use nrese_rdf::NamedNodeRef;
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
        :ann a :A ; :id 1 ; :e :bob . :bob :p :n ; :id 2 ; :e :cid . :cid :p :n ; :id 3 . :u owl:sameAs :v .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let same_as = NamedNodeRef::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
    let same_as = engine.snapshot().lookup(same_as.into()).unwrap();
    engine.transaction().install(Some(same_as), None);
    let snapshot = engine.snapshot();
    let text = "PREFIX : <http://e/> SELECT ?x ?k {
        ?x :p _:m ; :id [] , [] , [] , [] , [] . ?x :e* ?k . ?k :p _:m ; :id [] , [] , [] , [] , [] }";
    let query = Query::parse(text, None).unwrap();
    for early in [true, false] {
        let options = QueryOptions {
            equality_closed: true,
            equality_early_expansion: early,
            ql: Some(Arc::new(crate::ql::QlRewriting::new(crate::ql::Closure {
                lists: true,
            }))),
            ..QueryOptions::default()
        };
        let plan = crate::explain_query(&snapshot, &query, &options).unwrap();
        let late = plan
            .steps
            .iter()
            .any(|step| step.operator == "late equality expansion");
        assert_eq!(late, !early, "the route this is about");
        STATISTICS.set((0, 0));
        let crate::QueryResults::Solutions(rows) =
            crate::evaluate_query(&snapshot, &query, &options).unwrap()
        else {
            panic!("solutions")
        };
        assert_eq!(rows.map(Result::unwrap).count(), 4, "early={early}");
        let asked = STATISTICS.get().1;
        assert!(asked <= GATHERED_EFFORT + 12 * 6, "early={early}: {asked}");
    }
}

/// Spec: only a query whose triples were brought together searches within the effort. A label that a
/// pattern shares with a path alone brings none together, nor does one within a pattern beside a search.
#[test]
fn a_query_is_gathered_where_triples_came_together() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
        :ann a :A ; :id 1 ; :e :bob . :bob :p :n .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        ql: Some(Arc::new(crate::ql::QlRewriting::new(crate::ql::Closure {
            lists: true,
        }))),
        ..QueryOptions::default()
    };
    for (group, gathered) in [
        ("?x :p _:m . ?x :e* ?k . ?k :p _:m", true),
        ("{ ?x :p _:m . ?x :e+ _:m } UNION { ?x :p [] }", false),
        ("{ ?x :p _:m . _:m :e* _:m } UNION { ?x :p [] }", false),
        (
            "{ ?x luc:idx \"a\" ; :q _:m ; :id ?i . ?i :e+ _:m } UNION { ?x :p [] }",
            false,
        ),
    ] {
        let text = format!(
            "PREFIX : <http://e/> PREFIX luc: <http://www.ontotext.com/owlim/lucene#> SELECT ?x {{ {group} }}"
        );
        let query = Query::parse(&text, None).unwrap();
        let (_, report) = prepare_ql_query(&snapshot, &query, &options).unwrap();
        let report = report.unwrap();
        assert!(report.patterns > 0, "rewritten: {group}");
        assert_eq!(report.gathered, gathered, "{group}");
    }
}

/// Spec: an estimate, which EXPLAIN shows and a grouping before a join is decided by, takes nothing from
/// the effort: what runs is ordered as without it.
#[test]
fn an_estimate_takes_nothing_from_the_effort() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let node = |name: &str| nrese_rdf::NamedNode::new_unchecked(format!("http://e/{name}"));
    let mut tx = engine.transaction();
    for i in 0..9 {
        let quad = nrese_rdf::Quad::new(
            node("s"),
            node(&format!("p{i}")),
            node("o"),
            nrese_rdf::GraphName::DefaultGraph,
        );
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        gathered: true,
        ..QueryOptions::default()
    };
    let ctx = Context::new(&snapshot, &options, None, None);
    let star: Vec<String> = (0..9)
        .map(|i| format!("?s <http://e/p{i}> ?o{i}"))
        .collect();
    let query = Query::parse(&format!("SELECT * {{ {} }}", star.join(" . ")), None).unwrap();
    let pattern = pattern_and_form(&query).0;
    let bgp = pattern.find_local(|n| match n {
        Node::Pattern(bgp @ GraphPattern::Bgp { .. }) => Some(bgp.clone()),
        _ => None,
    });
    let bgp = bgp.unwrap();
    let whole = ctx.effort.get();
    assert!(ctx.estimate_rows(&bgp).is_some());
    assert_eq!(ctx.effort.get(), whole, "an estimate of rows");
    let side = crate::plan::Plan::of(&bgp);
    ctx.pre_aggregation_pays(&side, &[nrese_rdf::Variable::new_unchecked("s")]);
    assert_eq!(ctx.effort.get(), whole, "whether a grouping pays");
    let _ = ctx.eval(&bgp);
    assert!(ctx.effort.get() < whole, "what runs takes from it");
}

/// Spec: an atom that the axioms imply in one other way is written beside the pattern's others, as
/// the plan would put it: a join is left only where they imply it in several. The two `:few` are the
/// answers, one by its `:p` and one by its class.
#[test]
fn an_atom_implied_one_way_is_rewritten_into_the_pattern() {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let data = "@prefix : <http://e/> .
        @prefix owl: <http://www.w3.org/2002/07/owl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        :A rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
        :ann a :A ; :few 1 . :bob :p :n ; :few 1 . :cid a :A . :dan :few 1 .";
    let mut tx = engine.transaction();
    for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
        tx.insert(quad.unwrap().as_ref());
    }
    tx.commit().unwrap();
    let snapshot = engine.snapshot();
    let options = QueryOptions {
        ql: Some(Arc::new(crate::ql::QlRewriting::new(crate::ql::Closure {
            lists: true,
        }))),
        ..QueryOptions::default()
    };
    let text = "SELECT ?x WHERE { ?x <http://e/p> _:m ; <http://e/few> 1 }";
    let query = Query::parse(text, None).unwrap();
    let (prepared, report) = prepare_ql_query(&snapshot, &query, &options).unwrap();
    assert!(report.unwrap().branches > 1, "rewritten: {prepared}");
    let join = |node: Node<'_>| matches!(node, Node::Pattern(GraphPattern::Join { .. }));
    assert!(!prepared.pattern().find(&mut |n| join(n)), "{prepared}");
    let crate::QueryResults::Solutions(rows) =
        crate::evaluate_query(&snapshot, &query, &options).unwrap()
    else {
        panic!("solutions")
    };
    let mut found: Vec<_> = rows
        .map(|row| row.unwrap().get("x").unwrap().to_string())
        .collect();
    found.sort();
    assert_eq!(found, ["<http://e/ann>", "<http://e/bob>"]);
}

/// Spec: a value is drawn wherever the query draws one, in what an endpoint is sent too (a call
/// repeated for more rows would draw anew). The query must make a call its own pattern asks for
/// without `SILENT`, to an endpoint named or a variable's; a call inside a `SERVICE`'s body is
/// that endpoint's to make, and a vector search calls none. A LIMIT leaves BINDs and UNIONs whole
/// for any call to an endpoint, and for a vector search that isn't an OPTIONAL's whole right side.
#[test]
fn a_service_body_draws_but_its_calls_are_the_endpoints() {
    let found = |body: &str| {
        let text = format!("PREFIX e: <urn:e:> SELECT * {{ {body} }}");
        let query = nrese_sparql_syntax::SparqlParser::new().parse_query(&text);
        crate::native::sideways::calls(pattern_and_form(&query.unwrap()).0)
    };
    let search = "SERVICE <urn:nrese:vector:search> { ?v <urn:nrese:vector:near> \"[1]\" }";
    let grouped = format!("?s e:p ?o OPTIONAL {{ ?s e:r ?v {search} }}");
    let draw = "?s e:p ?o BIND(RAND() AS ?r)";
    let silent = format!("SERVICE SILENT e:a {{ {draw} }}");
    let required = format!("SERVICE e:a {{ {draw} }}");
    for (body, draws, calls_required, reads_whole) in [
        ("?s e:p ?o", false, false, false),
        (draw, true, false, false),
        (silent.as_str(), true, false, true),
        (required.as_str(), true, true, true),
        (
            "SERVICE e:a { ?s e:p ?o } BIND(RAND() AS ?r)",
            true,
            true,
            true,
        ),
        (
            "SERVICE SILENT e:a { SERVICE e:b { ?s e:p ?o } }",
            false,
            false,
            true,
        ),
        ("SERVICE ?a { ?s e:p ?o }", false, true, true),
        (
            "?s e:p ?o FILTER EXISTS { SERVICE e:a { ?s e:q ?o } }",
            false,
            true,
            true,
        ),
        (
            "?s e:p ?o OPTIONAL { SERVICE e:a { ?s e:q ?t } }",
            false,
            true,
            true,
        ),
        (search, false, false, false),
        (grouped.as_str(), false, false, true),
    ] {
        assert_eq!(found(body), (calls_required, reads_whole, draws), "{body}");
    }
}
