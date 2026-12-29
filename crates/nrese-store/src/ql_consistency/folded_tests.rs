use super::tests::PREFIXES;
use super::*;
use nrese_rdf_io::{RdfFormat, RdfParser};

#[test]
fn the_fresh_assessment_refuses_when_the_folded_read_outgrows_its_budget() {
    use std::fmt::Write as _;

    let mut body = String::from(":p a owl:ObjectProperty .\n");
    for i in 0..1024 {
        writeln!(
            body,
            ":A{i} rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B{i} ] ."
        )
        .unwrap();
    }
    let at = super::tests::dataset([body]);
    let imports = BTreeSet::new();
    let assess = |limit| {
        let budget = Budget::new(limit);
        let kept = BuildCharge::start(&at, Arc::new(Budget::unlimited()))
            .unwrap()
            .unwrap();
        folded::decide_with_witness(
            &at,
            Binding {
                budget: &budget,
                unresolved: &imports,
                custom_rules: false,
            },
            &|| false,
            None,
            kept,
            crate::config::DEFAULT_QL_HUB_DEGREE,
            None,
        )
    };
    // The initial estimate fits, but the completed folded read must fit before
    // admission can proceed. On this fixture those charges are 172 KB and 784 KB.
    let result = assess(768_000);
    let refusal = result.as_ref().err().and_then(StoreError::memory_refusal);
    assert_eq!(
        refusal.map(|refusal| refusal.used),
        Some(42 * 4_097),
        "the completed folded read should refuse the smaller budget while only the initial estimate is held: {refusal:?}"
    );
    assert!(assess(4 << 20).is_ok());
}

#[test]
fn a_high_degree_binding_can_exhaust_the_budget_after_the_mapper_fits() {
    use std::fmt::Write as _;

    let mut body = String::from(":p a owl:ObjectProperty .\n");
    for i in 0..1024 {
        writeln!(body, ":hub :p :target{i} .").unwrap();
    }
    let at = super::tests::dataset([body]);
    let budget = Budget::new(128 << 10);
    let imports = BTreeSet::new();
    let binding = Binding {
        budget: &budget,
        unresolved: &imports,
        custom_rules: false,
    };
    super::tests::BINDING_REFUSALS.set(0);
    let result = decide(&at, binding, &|| false).unwrap();
    assert!(result.stopped_for_memory());
    assert_eq!(super::tests::BINDING_REFUSALS.get(), 1);
}

#[test]
fn a_characteristic_supplies_readable_edges_without_enabling_guarded_edits() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let mut tx = engine.transaction();
    let parse = |body: &str| {
        RdfParser::from_format(RdfFormat::TriG)
            .for_reader(format!("{PREFIXES} {body}").as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    for quad in parse(
        ":p a owl:IrreflexiveProperty .
         :a :p :a, :b, :c, :d, :e, :f .
         :g { :a :p :b . }",
    ) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let at = engine.snapshot();
    let cfg = crate::StoreConfig {
        ql_hub_degree: 4,
        ..crate::StoreConfig::in_memory()
    };
    let budget = Budget::unlimited();
    let imports = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &imports,
        custom_rules: false,
    };
    let actual = decide_with_config(&at, binding(), &cfg, None).unwrap();
    let expected = stored::reference(&at, binding(), &cfg, None).unwrap();
    assert_eq!(actual.verdict(), Verdict::Inconsistent);
    actual.assert_reference(&expected, &at);
    actual.assert_questions(
        &expected,
        &at,
        &parse(":a :p :a, :b .")
            .into_iter()
            .map(nrese_rdf::Triple::from)
            .collect::<Vec<_>>(),
    );
    let mut tx = engine.transaction();
    for quad in parse(":a :p :new .") {
        tx.insert(quad.as_ref());
    }
    for assessment in [actual, expected] {
        assert!(
            assessment
                .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
                .unwrap()
                .is_none()
        );
    }
    drop(tx);

    let mut tx = engine.transaction();
    for quad in parse(":header a owl:Ontology ; :p :header .") {
        tx.insert(quad.as_ref());
    }
    let at = tx.pending_snapshot();
    let actual = decide_with_config(&at, binding(), &cfg, None).unwrap();
    let expected = stored::reference(&at, binding(), &cfg, None).unwrap();
    actual.assert_reference(&expected, &at);
}

#[test]
fn generated_named_inputs_agree_with_the_unsatisfiability_query() {
    // For this grammar, backward chaining A into B and the inverse edge
    // into the domain accounts for every possible way to force B. The
    // other denial is either an explicit C/D clash or a generated successor.
    let schema = "
        :A a owl:Class ; rdfs:subClassOf :B .
        :B a owl:Class ; owl:disjointWith :E .
        :E a owl:Class .
        :C a owl:Class ; owl:disjointWith :D .
        :D a owl:Class .
        :H a owl:Class ; rdfs:subClassOf [ a owl:Restriction ;
            owl:onProperty :p ; owl:someValuesFrom :C ] .
        :p a owl:ObjectProperty ; owl:inverseOf :q ; rdfs:range :D .
        :q a owl:ObjectProperty ; rdfs:domain :B .
    ";
    let families = [
        ":a a :A .",
        ":a a :B .",
        ":a a :E .",
        ":b :p :a .",
        ":a :q :b .",
        ":b a :H .",
        ":a a :C .",
    ];
    let q_unsat = "
        PREFIX : <http://example.com/>
        ASK {
          { ?x a :E, :A } UNION { ?x a :E, :B }
          UNION { ?x a :E ; :q ?y } UNION { ?x a :E . ?y :p ?x }
          UNION { ?x a :H }
          UNION { ?x a :C ; :q ?y } UNION { ?x a :C . ?y :p ?x }
        }
    ";
    let budget = Budget::unlimited();
    let imports = BTreeSet::new();
    for subset in 0..(1 << families.len()) {
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let mut tx = store.engine().transaction();
        let asserted = families
            .iter()
            .enumerate()
            .filter_map(|(i, &text)| (subset & (1 << i) != 0).then_some(text))
            .collect::<Vec<_>>()
            .join("\n");
        for row in super::tests::raw_quads(&format!("{schema}{asserted}")) {
            tx.insert(row.as_ref());
        }
        tx.commit().unwrap();
        let at = store.engine().snapshot();
        let decision = decide(
            &at,
            Binding {
                budget: &budget,
                unresolved: &imports,
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        let response = store.execute_query_str(q_unsat).unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&response.payload).unwrap();
        let expected = if answer["boolean"].as_bool().unwrap() {
            Verdict::Inconsistent
        } else {
            Verdict::Consistent
        };
        assert_eq!(
            decision.verdict(),
            expected,
            "asserted subset {subset}: {asserted}"
        );
    }
}

#[test]
fn remote_inputs_and_graph_copies_match_the_stored_read() {
    let cases = [
        (":p rdfs:domain owl:Nothing . :a :p \"x\" .", ":b :p :c ."),
        (
            "@prefix sh: <http://www.w3.org/ns/shacl#> . :a sh:path :b .",
            "@prefix sh: <http://www.w3.org/ns/shacl#> . :c :q sh:path .",
        ),
        (
            ":A a owl:Class ; rdfs:subClassOf owl:Nothing . :a a :A .",
            ":b owl:someValuesFrom :A .",
        ),
        (
            ":A a owl:Class ; rdfs:subClassOf owl:Nothing .
             :detail a owl:Ontology ; owl:imports :imported .
             [ a owl:Axiom ; owl:annotatedSource :a ; owl:annotatedProperty rdf:type ;
               owl:annotatedTarget :A ] .
             :g1 { :a a :A . }",
            ":g2 { :a a :A . } :imported a owl:Ontology .",
        ),
        (
            ":C a owl:Class . :a a :C . _:x owl:complementOf :C .",
            ":a a [ owl:complementOf :C ] .",
        ),
        (
            ":d a owl:DatatypeProperty ; owl:propertyDisjointWith :e .
             :e a owl:DatatypeProperty . :g1 { :a :d \"x\"^^:opaque . }",
            ":g2 { :a :e \"x\"^^:opaque . }",
        ),
        (
            ":p a owl:DatatypeProperty ; rdfs:subPropertyOf :d .
             :d a owl:DatatypeProperty ; rdfs:range xsd:integer .
             :a a [ owl:onProperty :d ; owl:maxCardinality 3 ] .
             :a :p 1, 2 . :b :d 3 .",
            ":c :p 4 . :g { :a :p 1 . }",
        ),
        (
            ":A a owl:Class . :a a :A .",
            ":note rdfs:label \"no\"^^xsd:boolean .",
        ),
    ];
    let cfg = crate::StoreConfig::in_memory();
    let budget = Budget::unlimited();
    for (initial, edited) in cases {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let parse = |body: &str| {
            RdfParser::from_format(RdfFormat::TriG)
                .for_reader(format!("{PREFIXES} {body}").as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let initial = parse(initial);
        let edited = parse(edited);
        for (insert, rows) in [(true, &initial), (true, &edited), (false, &edited)] {
            let mut tx = engine.transaction();
            for quad in rows {
                if insert {
                    tx.insert(quad.as_ref());
                } else {
                    tx.remove(quad.as_ref());
                }
            }
            let at = tx.pending_snapshot();
            let unresolved = query::unread_imports(&at, None, &|| false).collect();
            let binding = || Binding {
                budget: &budget,
                unresolved: &unresolved,
                custom_rules: false,
            };
            let actual = decide_with_config(&at, binding(), &cfg, None).unwrap();
            let expected = stored::reference(&at, binding(), &cfg, None).unwrap();
            actual.assert_reference(&expected, &at);
            let questions = parse(":a a :A, :C . :a :d 2 . :a :p :c .")
                .into_iter()
                .map(nrese_rdf::Triple::from)
                .collect::<Vec<_>>();
            actual.assert_questions(&expected, &at, &questions);
            tx.commit().unwrap();
        }
    }
}
