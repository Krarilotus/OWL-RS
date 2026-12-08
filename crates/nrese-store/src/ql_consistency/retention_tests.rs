use super::*;
use nrese_rdf::{GraphName, Literal, NamedNode, Quad, vocab::xsd};

/// A guarded insertion with exact, distinct values keeps the same verdict
/// and completes within one second, including the data evidence refresh.
#[test]
#[ignore = "data hub timing needs an optimized fleet run"]
fn guarded_data_hub_write_finishes_within_one_second() {
    for count in [1_000, 100_000] {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        for quad in super::tests::raw_quads(
            ":d a owl:DatatypeProperty ; owl:propertyDisjointWith :e . :e a owl:DatatypeProperty .",
        ) {
            tx.insert(quad.as_ref());
        }
        let fact = |index: usize| {
            let property = if index.is_multiple_of(2) { "d" } else { "e" };
            Quad::new(
                NamedNode::new_unchecked("http://example.com/a"),
                NamedNode::new_unchecked(format!("http://example.com/{property}")),
                Literal::new_typed_literal(index.to_string(), xsd::INTEGER.into_owned()),
                GraphName::DefaultGraph,
            )
        };
        for index in 0..count {
            tx.insert(fact(index).as_ref());
        }
        tx.commit().unwrap();
        let base = decide(
            &engine.snapshot(),
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(base.verdict(), Verdict::Consistent);

        let mut tx = engine.transaction();
        let start = std::time::Instant::now();
        assert!(tx.insert(fact(count).as_ref()));
        let next = base
            .maintain(&tx, tx.asserted_identity_after(), &|| false)
            .unwrap();
        tx.commit().unwrap();
        let elapsed = start.elapsed();
        let next = next.expect("the exact literal keeps the fixed-schema write path");
        assert_eq!(next.verdict(), Verdict::Consistent);
        assert!(next.keys.is_empty());
        assert!(next.omissions.values.is_empty());
        println!("{count} values: {elapsed:?}");
        assert!(
            elapsed.as_secs_f64() < 1.0,
            "the guarded write exceeded one second"
        );
    }
}

/// With all sources below the hub threshold and no denials, decider-owned
/// memory grows only with the admission guard.
#[test]
fn sparse_violation_free_sources_hold_only_admission_state() {
    fn bytes(sources: usize) -> usize {
        use std::fmt::Write as _;
        let mut data = ":A a owl:Class . ".to_owned();
        for index in 0..sources {
            write!(data, ":a{index} a :A . ").unwrap();
        }
        let snapshot = super::tests::dataset([data]);
        let kept = Arc::new(Budget::unlimited());
        let assessment = decide_kept(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
            None,
            Arc::clone(&kept),
            crate::config::DEFAULT_QL_HUB_DEGREE,
            None,
        )
        .unwrap();
        assert_eq!(assessment.verdict(), Verdict::Consistent);
        kept.used()
    }

    let growth = bytes(8192) - bytes(1024);
    assert!(
        growth <= 96 * (8192 - 1024),
        "retained {growth} additional bytes"
    );
}

/// Graph provenance stays in certificates when an assertion is also present
/// in an ordinary named graph.
#[test]
fn certificates_include_noneditable_graph_copies() {
    use nrese_rdf_io::{RdfFormat, RdfParser};
    for graph in ["_:graph", "owl:Thing"] {
        for copies in ["", ":copy { :a a :A . }"] {
            let input = format!(
                "{} :A a owl:Class ; rdfs:subClassOf owl:Nothing . {graph} {{ :a a :A . }} {copies}",
                super::tests::PREFIXES
            );
            let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
            let mut tx = engine.transaction();
            for quad in RdfParser::from_format(RdfFormat::TriG).for_reader(input.as_bytes()) {
                tx.insert(quad.unwrap().as_ref());
            }
            tx.commit().unwrap();
            let at = engine.snapshot();
            let assessment = decide(
                &at,
                Binding {
                    budget: &Budget::unlimited(),
                    unresolved: &BTreeSet::new(),
                    custom_rules: false,
                },
                &|| false,
            )
            .unwrap();
            assert_eq!(assessment.verdict(), Verdict::Inconsistent);
            let actual: BTreeSet<_> = assessment
                .clash()
                .unwrap()
                .statements()
                .into_iter()
                .filter(|statement| statement.graph != TermId::DEFAULT_GRAPH.raw())
                .map(|statement| statement.graph)
                .collect();
            let expected: BTreeSet<_> = at
                .scan_sorted_in(
                    nrese_engine::ReadModel::Asserted,
                    &nrese_engine::QuadPattern::all(),
                    nrese_engine::quad::Permutation::Spog,
                )
                .unwrap()
                .filter(|quad| !quad.graph.is_default_graph())
                .map(|quad| quad.graph.raw())
                .collect();
            assert_eq!(actual, expected);
        }
    }
}

/// A blank witness can activate a named denial with no matching named index group.
#[test]
fn blank_witness_activates_the_empty_class_denial() {
    let snapshot =
        super::tests::dataset([":A a owl:Class ; rdfs:subClassOf owl:Nothing . _:a a :A ."]);
    let assessment = decide(
        &snapshot,
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &BTreeSet::new(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap();
    assert_eq!(assessment.verdict(), Verdict::Inconsistent);
    assert!(
        assessment
            .keys
            .iter()
            .any(|key| key.denial.contains("empty class") && key.individuals.len() == 1)
    );
}

#[test]
fn streamed_denials_preserve_fixed_and_editable_inputs() {
    use kernel::Support;
    use nrese_rdf_io::{RdfFormat, RdfParser};

    for (input, expected) in [
        (":a owl:differentFrom :a .", "bottom class"),
        (
            "[] a owl:AllDifferent ; owl:members (:a :a) .",
            "bottom class",
        ),
        (
            ":p a owl:ObjectProperty, owl:IrreflexiveProperty . :a :p :a .",
            "irreflexive",
        ),
        (
            ":p a owl:ObjectProperty, owl:AsymmetricProperty . owl:Thing { :a :p :b . :b :p :a . }",
            "asymmetric",
        ),
        (
            ":A a owl:Class ; owl:disjointWith :B . :B a owl:Class . :a a :A, :B .",
            "disjoint classes",
        ),
        (
            ":p a owl:ObjectProperty ; rdfs:domain owl:Nothing . owl:Thing { :a :p :b . } :a :p :c .",
            "empty class",
        ),
        (
            r#":d a owl:DatatypeProperty ; owl:propertyDisjointWith :e . :e a owl:DatatypeProperty . :a :d 0, 1 ; :e "+01"^^xsd:integer ."#,
            "disjoint data",
        ),
        (
            ":p a owl:ObjectProperty . owl:topObjectProperty rdfs:subPropertyOf owl:bottomObjectProperty . :a :p :b, :c . :b :p :c .",
            "bottom object",
        ),
    ] {
        let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
        let mut tx = engine.transaction();
        let input = format!("{} {input}", super::tests::PREFIXES);
        for quad in RdfParser::from_format(RdfFormat::TriG).for_reader(input.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
        let at = engine.snapshot();
        let budget = Budget::unlimited();
        let unresolved = BTreeSet::new();
        let binding = || Binding {
            budget: &budget,
            unresolved: &unresolved,
            custom_rules: false,
        };
        let fresh = decide(&at, binding(), &|| false).unwrap();
        assert_eq!(fresh.verdict(), Verdict::Inconsistent, "{input}");
        assert!(
            fresh.keys.iter().any(|key| key.denial.contains(expected)),
            "{expected}: {:?}",
            fresh.keys
        );
        if expected == "disjoint data" {
            assert!(
                fresh
                    .supports
                    .values()
                    .flatten()
                    .any(|support| matches!(support, Support::EqualValue(..)))
            );
        }
        super::sequence_tests::assert_oracle(&fresh, &at, binding());
    }
}

#[test]
fn memory_charge_tracks_distinct_violations() {
    use std::fmt::Write as _;
    let bytes = |sources: usize, violates: bool| {
        let mut input = ":A a owl:Class . ".to_owned();
        if violates {
            input.push_str(":A rdfs:subClassOf owl:Nothing . ");
        }
        for i in 0..sources {
            write!(input, ":a{i} a :A . ").unwrap();
        }
        let kept = Arc::new(Budget::unlimited());
        let at = super::tests::dataset([input]);
        let assessment = decide_kept(
            &at,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
            None,
            Arc::clone(&kept),
            crate::config::DEFAULT_QL_HUB_DEGREE,
            None,
        )
        .unwrap();
        assert_eq!(assessment.keys.len(), if violates { sources } else { 0 });
        kept.used()
    };
    let overhead = |sources| bytes(sources, true) - bytes(sources, false);
    let small = overhead(128);
    let large = overhead(512);
    assert!(
        (small * 2..=small * 5).contains(&large),
        "violation charges {small} and {large}"
    );
}
