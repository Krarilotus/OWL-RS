use super::witness::{DataAssertion, OwlValues};
use super::*;
use crate::{StoreConfig, StoreService};
use nrese_rdf::{Literal, NamedNode, NamedNodeRef};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_xsd::owl::Datatype;

#[path = "singleton_publication_tests.rs"]
mod singleton_publication_tests;

pub(super) const PREFIXES: &str = "
    @prefix : <http://example.com/> .
    @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix owl: <http://www.w3.org/2002/07/owl#> .
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .";

thread_local! {
    pub(super) static IDENTITY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DATA_IDENTITY_PAIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DATA_DISJOINTNESS_PAIRS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static BINDING_REFUSALS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn distinct_data_values_bound_disjointness_work() {
    use std::fmt::Write as _;

    const VALUES: usize = 10_000;
    let mut assertions = format!("{DATA_PROPERTIES} {DATA_DISJOINT}\n");
    for value in 0..VALUES {
        let property = if value % 2 == 0 { "p" } else { "q" };
        writeln!(assertions, ":a :{property} {value} .").unwrap();
    }
    for (extra, expected) in [
        ("", Verdict::Consistent),
        (":a :q 0 .", Verdict::Inconsistent),
    ] {
        IDENTITY_READS.with(|count| count.set(0));
        DATA_DISJOINTNESS_PAIRS.with(|count| count.set(0));
        let result = assess(&format!("{assertions}{extra}"));
        assert_eq!(result.verdict(), expected);
        assert_eq!(result.clash().is_some(), expected == Verdict::Inconsistent);
        let reads = IDENTITY_READS.with(std::cell::Cell::get);
        let pairs = DATA_DISJOINTNESS_PAIRS.with(std::cell::Cell::get);
        assert!(
            reads <= VALUES && pairs <= VALUES,
            "pair work exceeds the linear bound: {reads} identity reads and {pairs} kernel pairs"
        );
    }

    let mut unrelated = format!("{DATA_PROPERTIES} {DATA_DISJOINT} :r a owl:DatatypeProperty .\n");
    for value in 0..VALUES {
        writeln!(unrelated, r#":a :r "{value}"^^:custom ."#).unwrap();
    }
    let snapshot = dataset([unrelated]);
    let ontology = source::read_snapshot(&snapshot, &Treatments::default(), &|| false).unwrap();
    DATA_IDENTITY_PAIRS.with(|count| count.set(0));
    let (_, selected) = admission::read(
        &ontology,
        &|term| match snapshot.decode(TermId::from_raw(term)).unwrap() {
            RdfTerm::NamedNode(iri) => iri.into_string(),
            term => term.to_string(),
        },
        &|| false,
        &OwlValues,
        admission::Admit {
            scratch: &Budget::unlimited(),
            room: None,
        },
    )
    .unwrap();
    assert_eq!(selected.data.len(), VALUES);
    assert!(selected.data.iter().all(|fact| fact.value.is_none()));
    assert_eq!(
        DATA_IDENTITY_PAIRS.with(std::cell::Cell::get),
        0,
        "unrelated opaque values must generate no identity comparisons"
    );
}

#[test]
fn disjoint_data_properties_follow_owl_value_identity() {
    let cases = [
        (
            "signed float zeros",
            r#""+0"^^xsd:float"#,
            r#""-0"^^xsd:float"#,
            Verdict::Consistent,
        ),
        (
            "float NaNs",
            r#""NaN"^^xsd:float"#,
            r#""NaN"^^xsd:float"#,
            Verdict::Inconsistent,
        ),
        (
            "integer and decimal",
            r#""1"^^xsd:integer"#,
            r#""1.0"^^xsd:decimal"#,
            Verdict::Inconsistent,
        ),
        (
            "float and integer",
            r#""1"^^xsd:float"#,
            r#""1"^^xsd:integer"#,
            Verdict::Consistent,
        ),
        (
            "language-tag case",
            r#""a"@en"#,
            r#""a"@EN"#,
            Verdict::Inconsistent,
        ),
        (
            "plain and tagged strings",
            r#""a""#,
            r#""a"@en"#,
            Verdict::Consistent,
        ),
    ];
    for (case, left, right, expected) in cases {
        let assessment = assess(&format!(
            "{DATA_PROPERTIES} {DATA_DISJOINT} :a :p {left} ; :q {right} ."
        ));
        assert_eq!(assessment.verdict(), expected, "{case}");
        assert_eq!(
            assessment.clash().is_some(),
            expected == Verdict::Inconsistent,
            "{case}"
        );
    }
}

pub(super) fn dataset(batches: impl IntoIterator<Item = impl AsRef<str>>) -> Snapshot {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    for batch in batches {
        let mut tx = store.engine().transaction();
        for quad in RdfParser::from_format(RdfFormat::Turtle)
            .for_reader(format!("{PREFIXES} {}", batch.as_ref()).as_bytes())
        {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
    }
    store.engine().snapshot()
}

fn assess(assertions: &str) -> QlAssessment {
    decide(
        &dataset([assertions]),
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &BTreeSet::new(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap()
}

/// Design §4 binds a fixed-schema fact delta to the verdict and every support
/// of a fresh read. Deleting one graph's copy leaves the other copy in force.
#[test]
fn maintenance_keeps_the_last_asserted_support() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let before = format!(
        "{PREFIXES}
        :A owl:disjointWith :B .
        :a a :A .
        :g1 {{ :a a :B . }}
        :g2 {{ :a a :B . }}"
    );
    let graph_facts = RdfParser::from_format(RdfFormat::TriG)
        .for_reader(before.as_bytes())
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    {
        let mut tx = store.engine().transaction();
        for quad in &graph_facts {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
    }
    let budget = Budget::unlimited();
    let imports = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &imports,
        custom_rules: false,
    };
    let mut assessment = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
    assert_eq!(assessment.verdict(), Verdict::Inconsistent);
    let copies = graph_facts
        .iter()
        .filter(|quad| !quad.graph_name.is_default_graph());
    for (quad, expected) in copies.zip([Verdict::Inconsistent, Verdict::Consistent]) {
        let mut tx = store.engine().transaction();
        assert!(tx.remove(quad.as_ref()));
        let next = assessment
            .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
            .unwrap()
            .expect("a fixed-schema edit");
        assert_eq!(next.verdict(), expected);
        next.assert_fresh(&decide(&tx.pending_snapshot(), binding(), &|| false).unwrap());
        tx.commit().unwrap();
        assessment = next;
    }
}

/// OWL 2 Structural Specification §11.2: unnamed individuals form a forest, and none is equated. The
/// one write that breaks this is reported as by a read of the whole store: a cycle, which has a model,
/// so no clash finds it, and an equality. An equality of two named individuals isn't.
#[test]
fn a_single_write_outside_the_rule_on_anonymous_individuals_is_reported() {
    let cases = [
        ("_:x :r _:y . _:y :r _:z . _:z :r _:x .", true),
        ("_:x :r :b . _:x owl:sameAs :a .", true),
        ("_:x :r :b . :a owl:sameAs :b .", false),
    ];
    for (facts, reported) in cases {
        // The last statement is the write; one document, so its labels are the base's.
        let mut quads = raw_quads(&format!(
            ":r a owl:ObjectProperty . :a a owl:NamedIndividual . :b a owl:NamedIndividual . {facts}"
        ));
        let write = quads.pop().expect("a statement");
        let store = StoreService::new(StoreConfig::in_memory()).unwrap();
        let mut tx = store.engine().transaction();
        for quad in &quads {
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let (budget, unresolved) = (Budget::unlimited(), BTreeSet::new());
        let binding = || Binding {
            budget: &budget,
            unresolved: &unresolved,
            custom_rules: false,
        };
        let outside = |a: &QlAssessment| a.omissions.causes.contains(&Cause::GlobalRestriction);
        let before = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
        assert!(!outside(&before), "premise: {facts}");
        let mut tx = store.engine().transaction();
        assert!(tx.insert(write.as_ref()));
        let fresh = decide(&tx.pending_snapshot(), binding(), &|| false).unwrap();
        assert_eq!(outside(&fresh), reported, "read whole: {facts}");
        // As a commit asks: unchanged, maintained, or else the whole read.
        assert!(!before.unchanged(&tx, &|| false, None).unwrap(), "{facts}");
        if let Some(after) = before
            .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
            .unwrap()
        {
            assert_eq!(outside(&after), reported, "after the write: {facts}");
            after.assert_fresh(&fresh);
        }
    }
}

/// AB-1 retains the abstraction's assertion and bridge when a named class
/// assertion is added in a later, fixed-schema write.
#[test]
fn maintenance_keeps_the_abstraction_at_the_touched_source() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let data = format!("{PREFIXES} :A a owl:Class . :x a [ owl:complementOf :A ] .");
    {
        let mut tx = store.engine().transaction();
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(data.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        tx.commit().unwrap();
    }
    let budget = Budget::unlimited();
    let imports = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &imports,
        custom_rules: false,
    };
    let before = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
    assert_eq!(before.verdict(), Verdict::Undecided);
    let mut tx = store.engine().transaction();
    let fact = format!("{PREFIXES} :x a :A .");
    let quad = RdfParser::from_format(RdfFormat::Turtle)
        .for_reader(fact.as_bytes())
        .next()
        .unwrap()
        .unwrap();
    tx.insert(quad.as_ref());
    let after = before
        .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
        .unwrap()
        .expect("a fixed-schema edit");
    assert_eq!(after.verdict(), Verdict::Inconsistent);
    after.assert_fresh(&decide(&tx.pending_snapshot(), binding(), &|| false).unwrap());
}

/// The value reader works over the admitted schema. Its translated properties
/// cannot add value reads at another source. At the same source, a new
/// identity request can change the helper schema and needs a fresh read.
#[test]
fn maintenance_keeps_the_value_reading_before_helper_axioms() {
    for (constraint, target, expected) in [
        (
            "rdfs:subPropertyOf owl:bottomDataProperty",
            ":a",
            Verdict::Inconsistent,
        ),
        ("owl:propertyDisjointWith :p", ":b", Verdict::Undecided),
    ] {
        let store = StoreService::new(StoreConfig::in_memory()).unwrap();
        let schema = format!(
            "{PREFIXES} :p a owl:DatatypeProperty . :q a owl:DatatypeProperty ;
             {constraint} . :b :p \"2000-01-01T00:00:00.0000000000000000001Z\"^^xsd:dateTimeStamp ."
        );
        let raw = |text: &str| {
            RdfParser::from_format(RdfFormat::Turtle)
                .for_reader(text.as_bytes())
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        };
        {
            let mut tx = store.engine().transaction();
            for quad in raw(&schema) {
                tx.insert(quad.as_ref());
            }
            tx.commit().unwrap();
        }
        let budget = Budget::unlimited();
        let imports = BTreeSet::new();
        let binding = || Binding {
            budget: &budget,
            unresolved: &imports,
            custom_rules: false,
        };
        let before = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
        let mut tx = store.engine().transaction();
        let fact = format!("{PREFIXES} {target} :q \"4\"^^xsd:integer .");
        tx.insert(raw(&fact)[0].as_ref());
        let fresh = decide(&tx.pending_snapshot(), binding(), &|| false).unwrap();
        assert_eq!(fresh.verdict(), expected, "{constraint}");
        let after = before
            .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
            .unwrap();
        if target == ":a" {
            after
                .expect("the other source keeps its helper schema")
                .assert_fresh(&fresh);
        } else {
            assert!(
                after.is_none(),
                "the new identity request takes the full read"
            );
            assert!(fresh.omissions.causes.contains(&Cause::Unsupported));
        }
    }
}

pub(super) fn raw_quads(body: &str) -> Vec<nrese_rdf::Quad> {
    RdfParser::from_format(RdfFormat::Turtle)
        .for_reader(format!("{PREFIXES} {body}").as_bytes())
        .map(Result::unwrap)
        .collect()
}

/// Design §4 and P10 allow an annotation insertion or deletion to reuse the
/// kept theory. A batch can carry an annotation and still check its plain fact.
#[test]
fn maintenance_keeps_an_annotation_write_local() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let base = raw_quads(":A a owl:Class . :B a owl:Class . :A owl:disjointWith :B . :a a :A .");
    let mut tx = store.engine().transaction();
    for quad in &base {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let mut assessment = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
    let changes = raw_quads(":a rdfs:label \"a\" . :a a :B .");
    for (insert, with_fact, want) in [
        (true, false, Verdict::Consistent),
        (false, false, Verdict::Consistent),
        (true, true, Verdict::Inconsistent),
    ] {
        let mut tx = store.engine().transaction();
        if insert {
            tx.insert(changes[0].as_ref());
        } else {
            tx.remove(changes[0].as_ref());
        }
        if with_fact {
            tx.insert(changes[1].as_ref());
        }
        let next = assessment
            .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
            .unwrap()
            .expect("an annotation leaves W(S) unchanged");
        assert_eq!(next.verdict(), want);
        next.assert_fresh(&decide(&tx.pending_snapshot(), binding(), &|| false).unwrap());
        tx.commit().unwrap();
        assessment = next;
    }
}

fn check_shacl_reading(base: &str, delta: &str, expected: &[bool]) {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let shacl = "@prefix sh: <http://www.w3.org/ns/shacl#> .";
    let mut tx = store.engine().transaction();
    for quad in raw_quads(&format!("{shacl} {base}")) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let mut before = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
    let change = raw_quads(&format!("{shacl} {delta}"));
    for (i, &undeclared) in expected.iter().enumerate() {
        let mut tx = store.engine().transaction();
        if i == 0 {
            tx.insert(change[0].as_ref());
        } else {
            tx.remove(change[0].as_ref());
        }
        let snapshot = tx.pending_snapshot();
        let fresh = decide(&snapshot, binding(), &|| false).unwrap();
        assert_eq!(
            fresh
                .exact_readings()
                .unwrap()
                .contains(&StoreReading::UndeclaredProperty(
                    "http://www.w3.org/ns/shacl#path".to_owned()
                )),
            undeclared
        );
        let kept = before
            .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
            .unwrap();
        let next = if before.unchanged(&tx, &|| false, None).unwrap() {
            &before
        } else if let Some(kept) = &kept {
            kept
        } else {
            let invalid = before.invalid_after(&tx, &|| false, None).unwrap().unwrap();
            let next = decide_from_witness(&snapshot, binding(), &|| false, invalid).unwrap();
            next.assert_fresh(&fresh);
            tx.commit().unwrap();
            before = next;
            continue;
        };
        next.assert_fresh(&fresh);
        panic!("a delta that can change the SHACL reading must go fresh");
    }
}

#[test]
fn maintenance_rereads_shacl_content_when_its_property_is_named() {
    check_shacl_reading(
        ":q a owl:ObjectProperty . :x :q sh:path .",
        ":a sh:path :b .",
        &[true],
    );
}

#[test]
fn maintenance_rereads_shacl_content_when_the_header_names_its_property() {
    check_shacl_reading(
        "<urn:ontology> a owl:Ontology . :S sh:path :p .",
        "<urn:ontology> :note sh:path .",
        &[true, false],
    );
}

/// HS-1 and HS-1r in design §4 require fresh compilation in both directions.
#[test]
fn maintenance_recompiles_the_helper_schema_in_both_directions() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let base = raw_quads(
        ":p a owl:DatatypeProperty ; owl:propertyDisjointWith :q .
        :q a owl:DatatypeProperty .
        :a :p \"2000-01-01T00:00:00.0000000000000000001Z\"^^xsd:dateTimeStamp ;
           :q \"2000-01-01T00:00:00.0000000000000000002Z\"^^xsd:dateTimeStamp .",
    );
    let extra =
        raw_quads(":a :p \"2000-01-01T00:00:00.0000000000000000002Z\"^^xsd:dateTimeStamp .");
    let extra = extra[0].as_ref();
    let mut tx = store.engine().transaction();
    for quad in &base {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let mut assessment = decide(&store.engine().snapshot(), binding(), &|| false).unwrap();
    assert_eq!(assessment.verdict(), Verdict::Undecided);
    let initial_gaps = assessment.omissions.values.clone();
    for (insert, expected) in [(true, Verdict::Inconsistent), (false, Verdict::Undecided)] {
        let mut tx = store.engine().transaction();
        if insert {
            tx.insert(extra);
        } else {
            tx.remove(extra);
        }
        assert!(
            assessment
                .maintain(&tx, tx.asserted_identity_after(), &|| false, None)
                .unwrap()
                .is_none()
        );
        let fresh = decide(&tx.pending_snapshot(), binding(), &|| false).unwrap();
        assert_eq!(fresh.verdict(), expected);
        if insert {
            assert!(!fresh.keys.is_empty());
        } else {
            assert!(fresh.keys.is_empty());
            assert_eq!(fresh.omissions.values, initial_gaps);
        }
        tx.commit().unwrap();
        assessment = fresh;
    }
}

/// Publication keeps the source allocation charged after rebuild returns.
#[test]
fn maintenance_charges_the_published_sources() {
    use std::fmt::Write as _;
    use std::sync::Arc;
    let runtime = Arc::new(crate::Runtime::new(64 << 20, 8 << 20));
    let config = StoreConfig {
        process_memory_bytes: crate::ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory().with_ql_consistency(crate::QlConsistency::On)
    };
    let store = StoreService::with_runtime(config, Arc::clone(&runtime)).unwrap();
    let mut data = ":A a owl:Class . ".to_owned();
    for i in 0..256 {
        write!(data, ":a{i} a :A . ").unwrap();
    }
    let mut tx = store.engine().transaction();
    for quad in raw_quads(&data) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let budget = runtime.query_memory().unwrap();
    let before = budget.used();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
        .unwrap();
    assert!(budget.used().saturating_sub(before) >= 256 * size_of::<Statement>());
}

thread_local! {
    static ASSESSMENT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ASSESSMENT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn note_attempt() {
    ASSESSMENT_CALLS.set(ASSESSMENT_CALLS.get() + 1);
}

pub(super) fn note_build() {
    ASSESSMENT_BUILDS.set(ASSESSMENT_BUILDS.get() + 1);
    crate::service::ql_process_memory_tests::begin_assessment();
}

/// Rebuilding inferred rows over the same assertions and QL rules reuses the assessment.
#[test]
fn an_inferred_only_rebuild_reuses_ql_assessment() {
    let store = StoreService::new(StoreConfig {
        process_memory_bytes: crate::ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory().with_ql_consistency(crate::QlConsistency::On)
    })
    .unwrap();
    let mut tx = store.engine().transaction();
    for quad in raw_quads(":Item a owl:Class . :item a :Item .") {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    let rules = nrese_reasoner::rulesets::Ruleset::Owl2Ql;
    let report = store.rematerialise(rules).unwrap();
    assert_eq!(report.consistency.verdict, "consistent");
    let identity = store.engine().snapshot().asserted_identity();
    let calls = ASSESSMENT_CALLS.get();

    let rebuilt = store.rematerialise(rules).unwrap();
    assert_eq!(rebuilt.consistency.verdict, "consistent");
    assert_eq!(store.engine().snapshot().asserted_identity(), identity);
    assert_eq!(
        ASSESSMENT_CALLS.get(),
        calls,
        "the rebuild reuses its assessment"
    );
}

/// Only the same full asserted view under the same QL reading can reuse a verdict.
#[test]
fn reuse_requires_the_full_asserted_ql_reading() {
    let at = dataset([":Item a owl:Class . :item a :Item ."]);
    let changed = dataset([":Item a owl:Class . :other a :Item ."]);
    let masked = at.with_inferred_subset(nrese_engine::InferredSubset::Without(Vec::new()));
    let identity = at.asserted_identity();
    assert_eq!(masked.asserted_identity(), identity);
    let assessment = Arc::new(
        decide(
            &at,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap(),
    );
    let stop = Arc::new(QlAssessment::assessment_memory_stop());
    for (prior, view, full, before, after, expected) in [
        (&assessment, &at, &at, "owl2-ql", "owl2-ql", true),
        (&assessment, &changed, &changed, "owl2-ql", "owl2-ql", false),
        (&assessment, &masked, &at, "owl2-ql", "owl2-ql", false),
        (&assessment, &at, &at, "owl2-ql", "rdfs", false),
        (
            &assessment,
            &at,
            &at,
            "owl2-ql",
            "owl2-ql+custom:rules",
            false,
        ),
        (&stop, &at, &at, "owl2-ql", "owl2-ql", false),
    ] {
        let reused = prior.reuse_at(identity, view, full, before, after).unwrap();
        assert_eq!(reused.is_some(), expected, "{before} to {after}");
    }
}

/// The fresh route reports an assessment budget refusal and still honours caller cancellation.
#[test]
fn fresh_assessment_distinguishes_memory_refusal_and_cancellation() {
    let at = dataset([":Item a owl:Class . :item a :Item ."]);
    let budget = Budget::new(1);
    let unresolved = BTreeSet::new();
    let assess = |stop: &dyn Fn() -> bool| {
        decide_kept(
            &at,
            Binding {
                budget: &budget,
                unresolved: &unresolved,
                custom_rules: false,
            },
            stop,
            None,
            Arc::new(Budget::unlimited()),
            crate::config::DEFAULT_QL_HUB_DEGREE,
            None,
        )
    };
    assert!(matches!(
        assess(&|| true),
        Err(StoreError::MaterialisationCancelled)
    ));
    let assessment = assess(&|| false).expect("QL memory refusal produces a verdict");
    assert_eq!(assessment.verdict(), Verdict::Undecided);
    assert!(assessment.stopped_for_memory());
}

/// A candidate can fit its pending snapshot while its fresh QL assessment runs out of room.
#[test]
fn a_schema_write_reports_assessment_memory() {
    use std::fmt::Write as _;

    let store = StoreService::new(StoreConfig {
        process_memory_bytes: crate::ProcessMemory::Bytes(0),
        ..StoreConfig::in_memory().with_ql_consistency(crate::QlConsistency::On)
    })
    .unwrap();
    let mut input = ":Item a owl:Class . ".to_owned();
    for i in 0..4096 {
        write!(input, ":item{i} a :Item . ").unwrap();
    }
    let mut initial = store.engine().transaction();
    for quad in raw_quads(&input) {
        initial.insert(quad.as_ref());
    }
    initial.commit().unwrap();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
        .unwrap();

    let mut tx = store.engine().transaction();
    for quad in raw_quads(":Sub rdfs:subClassOf :Item .") {
        tx.insert(quad.as_ref());
    }
    let budget = Arc::new(Budget::new(64 << 10));
    drop(tx.pending_snapshot_within(&budget).unwrap());
    let ruleset = Some(nrese_reasoner::rulesets::Ruleset::Owl2Ql);
    assert!(matches!(
        store.ql_candidate(ruleset, &tx, &budget, || AssessmentStop::new(
            &|| true,
            &|| false,
            None
        )),
        Err(StoreError::MaterialisationCancelled)
    ));
    let assessment = store
        .ql_candidate(ruleset, &tx, &budget, || {
            AssessmentStop::new(&|| false, &|| false, None)
        })
        .expect("memory refusal in the fresh candidate produces a verdict")
        .expect("QL candidate");
    assert_eq!(assessment.verdict(), Verdict::Undecided);
    assert!(assessment.stopped_for_memory());
}

/// Refusing a local update's QL allocations leaves an undecided assessment.
#[test]
fn a_guarded_write_reports_assessment_memory() {
    let store = StoreService::new(StoreConfig::in_memory()).unwrap();
    let mut initial = store.engine().transaction();
    for quad in raw_quads(":Item a owl:Class . :item a :Item .") {
        initial.insert(quad.as_ref());
    }
    initial.commit().unwrap();
    let kept = Arc::new(Budget::new(1 << 20));
    let assessment = decide_kept(
        &store.engine().snapshot(),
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
    let mut tx = store.engine().transaction();
    for quad in raw_quads(":other a :Item .") {
        tx.insert(quad.as_ref());
    }
    let identity = tx.asserted_identity_after();
    assert!(matches!(
        assessment.maintain(&tx, identity, &|| true, None),
        Err(StoreError::MaterialisationCancelled)
    ));
    let mut held = Reservation::new(Arc::clone(&kept));
    held.charge(kept.limit() - kept.used()).unwrap();
    let assessment = assessment
        .maintain(&tx, identity, &|| false, None)
        .unwrap()
        .expect("the guarded path decided its resource failure");
    assert_eq!(assessment.verdict(), Verdict::Undecided);
    assert!(assessment.stopped_for_memory());
}

const SMALL_QUERY_POOL: usize = 128 << 10;

fn budget_store(dir: &std::path::Path) -> StoreConfig {
    use std::fmt::Write as _;

    let mut config = StoreConfig::on_disk(dir).with_ql_consistency(crate::QlConsistency::On);
    config.process_memory_bytes = crate::ProcessMemory::Bytes(0);
    let store = StoreService::new(config.clone()).unwrap();
    let mut data = ":Item a owl:Class . ".to_owned();
    for i in 0..10_000 {
        write!(data, ":item{i} a :Item . ").unwrap();
    }
    let mut tx = store.engine().transaction();
    for quad in raw_quads(&data) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    store
        .rematerialise(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
        .unwrap();
    store.settle().unwrap();
    config.total_query_memory_bytes = SMALL_QUERY_POOL;
    config
}

fn assert_budget_verdict(store: &StoreService) {
    let report = store.publication_report();
    let ql = report.claim.ql_report().unwrap();
    assert_eq!(ql.verdict, "undecided");
    assert_eq!(ql.causes, ["assessment-memory"]);
}

/// An over-budget QL store opens with an undecided verdict without building the kernel.
#[test]
fn kept_budget_open_stops_before_building() {
    let dir = tempfile::tempdir().unwrap();
    let config = budget_store(dir.path());
    let builds = ASSESSMENT_BUILDS.get();
    let store = StoreService::new(config).unwrap();
    assert_eq!(
        ASSESSMENT_BUILDS.get(),
        builds,
        "open must skip the assessment build"
    );
    assert_budget_verdict(&store);
    assert_eq!(store.query_memory().unwrap().0, 0);
}

fn budget_writes(policy: crate::mutation::UndecidedPolicy) {
    use crate::mutation::{MutationError, RejectKind, UndecidedPolicy};
    use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode};

    let dir = tempfile::tempdir().unwrap();
    let mut config = budget_store(dir.path());
    config.gates_undecided = policy;
    let store = Arc::new(StoreService::new(config).unwrap());
    assert_budget_verdict(&store);
    let writer = crate::MutationPipeline::new(
        Arc::clone(&store),
        Arc::new(ReasonerService::new(ReasonerConfig::for_mode(
            ReasoningMode::Owl2Ql,
        ))),
    );
    let calls = ASSESSMENT_CALLS.get();
    for change in [
        ":new a :Item",
        ":Sub rdfs:subClassOf :Item",
        ":another a :Item",
    ] {
        let revision = store.current_revision();
        let outcome = writer.execute_update_str(&format!(
            "PREFIX : <http://example.com/> PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
             INSERT DATA {{ {change} }}"
        ));
        match policy {
            UndecidedPolicy::Mark => {
                outcome.expect("mark accepts a write to the unassessed store");
                assert_eq!(store.current_revision(), revision + 1);
            }
            UndecidedPolicy::Refuse => {
                let Err(MutationError::Rejected(reject)) = outcome else {
                    panic!("refuse requires an undecided rejection, got {outcome:?}");
                };
                assert!(matches!(reject.kind, RejectKind::Undecided(_)));
                assert!(
                    [
                        "budgets.total_query_memory (NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES)",
                        "budgets.process_memory (NRESE_PROCESS_MEMORY_BYTES)",
                        "reopen or rebuild",
                    ]
                    .into_iter()
                    .all(|advice| reject.detail.contains(advice)),
                    "the refusal must name both memory settings and the recovery step: {}",
                    reject.detail
                );
                assert_eq!(store.current_revision(), revision);
            }
        }
        assert_eq!(
            ASSESSMENT_CALLS.get(),
            calls,
            "writes must not request a fresh assessment"
        );
        assert_budget_verdict(&store);
    }
}

/// With mark, the fact and schema writes publish without a fresh assessment.
#[test]
fn kept_budget_mark_carries_the_verdict_through_writes() {
    budget_writes(crate::mutation::UndecidedPolicy::Mark);
}

/// With refuse, the consistency gate rejects writes without a fresh assessment.
#[test]
fn kept_budget_refuse_explains_how_to_make_room() {
    budget_writes(crate::mutation::UndecidedPolicy::Refuse);
}

/// Rebuilding below the limit leaves the undecided publication usable. Raising the cap
/// and rebuilding gives the same consistent store its verdict.
#[test]
fn kept_budget_rebuild_recovers_after_a_raise() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = budget_store(dir.path());
    let rules = nrese_reasoner::rulesets::Ruleset::Owl2Ql;
    let store = StoreService::new(config.clone()).unwrap();
    let report = store
        .rematerialise(rules)
        .expect("over-budget rebuild publishes its verdict");
    assert_eq!(report.consistency.verdict, "undecided");
    assert_budget_verdict(&store);
    drop(store);
    config.total_query_memory_bytes = 8 << 20;
    let store = StoreService::new(config).unwrap();
    let report = store.rematerialise(rules).unwrap();
    assert_eq!(report.consistency.verdict, "consistent");
    assert_eq!(
        store.publication_report().claim.consistency(),
        crate::ConsistencyStatus::Consistent
    );
}

/// The charge for an ordinary source with class, object and data facts stays
/// small after paying for the fixed schema and the assessment root.
#[test]
fn kept_budget_estimate_covers_a_mix_of_atoms() {
    use std::fmt::Write as _;

    const SOURCES: usize = 128;
    let mut data = concat!(
        ":Item a owl:Class . :link a owl:ObjectProperty . ",
        ":value a owl:DatatypeProperty ; rdfs:range xsd:integer . "
    )
    .to_owned();
    for i in 0..SOURCES {
        write!(data, ":a{i} a :Item ; :link :b{i} ; :value {i} . ").unwrap();
    }
    let snapshot = dataset([data]);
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
    // Each row admits a named class, two existential role atoms, and a data atom.
    let atoms = 4 * SOURCES;
    let measured = kept.used().div_ceil(atoms);
    assert!(
        (1..=256).contains(&measured),
        "the fixture retained {measured} bytes per atom"
    );
}

fn verify(
    name: &str,
    assessment: &QlAssessment,
    verdict: Verdict,
    cause: Option<Cause>,
    failures: &mut Vec<String>,
) {
    let certified = assessment.clash().is_some_and(|cert| {
        !cert.keys.is_empty()
            && cert.keys.is_subset(&assessment.keys)
            && !cert.statements().is_empty()
    });
    let matched = assessment.verdict() == verdict
        && (verdict == Verdict::Inconsistent) == certified
        && cause.is_none_or(|cause| assessment.omissions.causes.contains(&cause));
    println!("{name}\t{verdict:?}\t{:?}\t{matched}", assessment.verdict());
    if !matched {
        failures.push(format!(
            "{name}: expected {verdict:?} {cause:?}, got {:?} {:?}, certified={certified}",
            assessment.verdict(),
            assessment.omissions
        ));
    }
}

/// The acceptance cases are assessed at their final asserted snapshot, including
/// inputs whose schema and facts arrived in separate writes.
#[test]
fn decides_acceptance_cases_and_controls() {
    use Cause::*;
    use Verdict::*;
    let mut failures = Vec::new();
    for line in include_str!("acceptance.tsv").lines() {
        let mut row = line.split('\t');
        let name = row.next().unwrap();
        let (verdict, cause) = match row.next().unwrap() {
            "C" => (Consistent, None),
            "CN" => (Consistent, Some(OmittedNegative)),
            "I" => (Inconsistent, None),
            "N" => (Undecided, Some(OmittedNegative)),
            "P" => (Undecided, Some(OmittedPositive)),
            value => panic!("invalid expected outcome {value}"),
        };
        let snapshot = dataset(row);
        let result = decide(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        if let Decision::Singleton(model) = &result.decision {
            assert!(singleton::replay::verifies(&snapshot, model), "{name}");
        }
        verify(name, &result, verdict, cause, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// For each witness fixture, admission and the kernel must agree on whether
/// the asserted snapshot establishes a contradiction or leaves a named omission.
#[test]
fn decides_fixed_witnesses() {
    use Cause::*;
    use Verdict::*;
    let mut failures = Vec::new();
    for line in include_str!("witnesses.tsv").lines() {
        let mut row = line.splitn(4, '\t');
        let name = row.next().unwrap();
        let verdict = match row.next().unwrap() {
            "Consistent" => Consistent,
            "Inconsistent" => Inconsistent,
            "Undecided" => Undecided,
            value => panic!("invalid expected verdict {value}"),
        };
        let causes: BTreeSet<_> = row
            .next()
            .unwrap()
            .split(',')
            .filter(|&cause| cause != "-")
            .map(|cause| match cause {
                "GlobalRestriction" => GlobalRestriction,
                "OmittedPositive" => OmittedPositive,
                "OmittedNegative" => OmittedNegative,
                "Residue" => Residue,
                "Unsupported" => Unsupported,
                "UnknownDatatype" => UnknownDatatype,
                value => panic!("invalid expected cause {value}"),
            })
            .collect();
        let snapshot = dataset([row.next().unwrap()]);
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
        if let Decision::Singleton(model) = &assessment.decision {
            assert!(singleton::replay::verifies(&snapshot, model), "{name}");
        }
        verify(name, &assessment, verdict, None, &mut failures);
        if assessment.omissions.causes != causes {
            failures.push(format!(
                "{name}: expected causes {causes:?}, got {:?}",
                assessment.omissions.causes
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[derive(Clone, Debug)]
struct ValueWithMissingRead {
    term: Term,
    missing_membership: Option<Datatype>,
    missing_identity: bool,
}

impl Evidence for ValueWithMissingRead {
    fn member(&self, fact: &DataAssertion, expected: Datatype) -> Option<bool> {
        if fact.term == self.term && self.missing_membership == Some(expected) {
            return None;
        }
        OwlValues.member(fact, expected)
    }

    fn value_key<'v>(
        &self,
        term: Term,
        value: Option<&'v nrese_xsd::owl::Value>,
    ) -> Option<&'v nrese_xsd::owl::Value> {
        if self.missing_identity && term == self.term {
            return None;
        }
        OwlValues.value_key(term, value)
    }

    fn identical(
        &self,
        left: (Term, Option<&nrese_xsd::owl::Value>),
        right: (Term, Option<&nrese_xsd::owl::Value>),
    ) -> Option<bool> {
        if self.missing_identity && [left.0, right.0].contains(&self.term) {
            return None;
        }
        OwlValues.identical(left, right)
    }
}

const DATA_PROPERTIES: &str = "
    :p a owl:DatatypeProperty .
    :q a owl:DatatypeProperty .
    :a a owl:NamedIndividual .";
const DATA_DISJOINT: &str = ":p owl:propertyDisjointWith :q .";
const SAME_NUMBER: &str = r#":a :p "1.0"^^xsd:decimal ; :q "01"^^xsd:integer ."#;

/// Equality and range membership use separate evidence. A missing reading
/// prevents the dependent check while an independent clash still has a certificate.
#[test]
fn keeps_known_evidence_when_another_value_read_is_unavailable() {
    use Verdict::*;
    let integer =
        r#":a :p "1234567890123456789012345678901234567890"^^xsd:integer ; :q "1"^^xsd:integer ."#;
    let decimal = r#":a :p "0.1234567890123456789012345678901234567891"^^xsd:decimal ; :q "0.5"^^xsd:decimal ."#;
    let different_numbers = r#":a :p "2"^^xsd:integer ; :q "1"^^xsd:integer ."#;
    let int = ":p rdfs:range xsd:integer .";
    let string = ":p rdfs:range xsd:string .";
    let mut failures = Vec::new();
    for (name, extra, facts, lexical, datatype, missing_membership, verdict) in [
        (
            "known integer conflicts with string range while identity is unknown",
            [DATA_DISJOINT, string],
            integer,
            "1234567890123456789012345678901234567890",
            Datatype::Integer,
            None,
            Inconsistent,
        ),
        (
            "integer identity is unknown without the range",
            [DATA_DISJOINT, ""],
            integer,
            "1234567890123456789012345678901234567890",
            Datatype::Integer,
            None,
            Undecided,
        ),
        (
            "decimal outside integer range with identity unknown",
            [DATA_DISJOINT, int],
            decimal,
            "0.1234567890123456789012345678901234567891",
            Datatype::Decimal,
            None,
            Inconsistent,
        ),
        (
            "decimal identity is unknown without the range",
            [DATA_DISJOINT, ""],
            decimal,
            "0.1234567890123456789012345678901234567891",
            Datatype::Decimal,
            None,
            Undecided,
        ),
        (
            "equal values clash despite missing membership",
            [DATA_DISJOINT, int],
            SAME_NUMBER,
            "1.0",
            Datatype::Decimal,
            Some(Datatype::Integer),
            Inconsistent,
        ),
        (
            "missing membership without the disjoint properties",
            ["", int],
            SAME_NUMBER,
            "1.0",
            Datatype::Decimal,
            Some(Datatype::Integer),
            Undecided,
        ),
        (
            "identity reading unavailable for distinct short integers",
            [DATA_DISJOINT, ""],
            different_numbers,
            "2",
            Datatype::Integer,
            None,
            Undecided,
        ),
        (
            "known short integer outside string range despite missing identity",
            [DATA_DISJOINT, string],
            different_numbers,
            "2",
            Datatype::Integer,
            None,
            Inconsistent,
        ),
    ] {
        let snapshot = dataset([[DATA_PROPERTIES, extra[0], extra[1], facts].join("\n")]);
        let literal = Literal::new_typed_literal(
            lexical,
            nrese_rdf::Datatype::new(NamedNode::new_unchecked(datatype.iri())).unwrap(),
        );
        let term = snapshot.lookup(literal.as_ref().into()).unwrap().raw();
        let evidence = ValueWithMissingRead {
            term,
            missing_membership,
            missing_identity: missing_membership.is_none(),
        };
        let result = decide_with_evidence(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
            &evidence,
        )
        .unwrap();
        verify(
            name,
            &result,
            verdict,
            (verdict == Undecided).then_some(Cause::Unsupported),
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn removing_one_disjoint_property_assertion_repairs_equal_values() {
    let schema = format!("{DATA_PROPERTIES} {DATA_DISJOINT}");
    assert_eq!(
        assess(&format!("{schema} {SAME_NUMBER}")).verdict(),
        Verdict::Inconsistent
    );
    assert_eq!(
        assess(&format!(r#"{schema} :a :p "1.0"^^xsd:decimal ."#)).verdict(),
        Verdict::Consistent
    );
}

#[test]
fn a_custom_program_withholds_a_positive_verdict_on_either_input_shape() {
    let tbox = ":A a owl:Class .";
    let abox = ":a a owl:NamedIndividual, :A .";
    for batches in [
        vec![format!("{tbox} {abox}")],
        vec![tbox.to_owned(), abox.to_owned()],
    ] {
        let snapshot = dataset(&batches);
        let result = decide(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: true,
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(result.verdict(), Verdict::Undecided);
        assert_eq!(result.omissions.causes, [Cause::CustomRules].into());
    }
}

#[test]
fn a_second_empty_class_or_disjoint_pair_has_its_own_key() {
    let unary = "
        :A a owl:Class ; rdfs:subClassOf owl:Nothing .
        :B a owl:Class ; rdfs:subClassOf owl:Nothing .
        :a a owl:NamedIndividual, :A .";
    let binary = "
        :r a owl:ObjectProperty ; owl:propertyDisjointWith :s .
        :s a owl:ObjectProperty .
        :t a owl:ObjectProperty ; owl:propertyDisjointWith :u .
        :u a owl:ObjectProperty .
        :p a owl:ObjectProperty ; rdfs:subPropertyOf :r, :s .
        :q a owl:ObjectProperty ; rdfs:subPropertyOf :t, :u .
        :a a owl:NamedIndividual ; :p :b . :b a owl:NamedIndividual .";
    for (base, extra, arity) in [(unary, ":a a :B .", 1), (binary, ":a :q :b .", 2)] {
        let before = assess(base);
        let after = assess(&format!("{base} {extra}"));
        assert_eq!(before.verdict(), Verdict::Inconsistent);
        assert_eq!(after.verdict(), Verdict::Inconsistent);
        assert!(before.keys.is_subset(&after.keys));
        assert_eq!(
            after
                .keys
                .difference(&before.keys)
                .filter(|key| key.individuals.len() == arity)
                .count(),
            1
        );
    }
}

#[test]
fn an_empty_datatype_requirement_preserves_the_other_ranges_key() {
    let base = "
        :d a owl:DatatypeProperty ;
            rdfs:domain [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:decimal ] .
        :A a owl:Class ;
            rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:string ] .
        :a a owl:NamedIndividual, :A .";
    let string = ":d rdfs:range xsd:string .";
    let integer = ":d rdfs:range xsd:integer .";
    assert_eq!(assess(base).verdict(), Verdict::Consistent);
    let with_both = assess(&format!("{base} {string} {integer}"));
    let with_string = assess(&format!("{base} {string}"));
    let with_integer = assess(&format!("{base} {integer}"));
    for reduced in [&with_string, &with_integer] {
        assert_eq!(reduced.verdict(), Verdict::Inconsistent);
        assert!(!reduced.keys.is_empty());
        assert!(reduced.keys.is_subset(&with_both.keys));
    }
    assert!(with_string.keys.is_disjoint(&with_integer.keys));
}

#[test]
fn a_local_contradiction_certifies_beside_an_unresolved_import() {
    let snapshot = dataset(["
        :o a owl:Ontology ; owl:imports :missing .
        :a a owl:NamedIndividual, owl:Nothing ."]);
    let missing = snapshot
        .lookup(NamedNodeRef::new_unchecked("http://example.com/missing").into())
        .unwrap();
    let result = decide(
        &snapshot,
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &[missing].into(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap();
    assert_eq!(result.verdict(), Verdict::Inconsistent);
    assert_eq!(result.unresolved, [missing].into());
    assert!(result.clash().is_some());
}

#[test]
fn cancelled_assessment_stops_and_a_refused_fit_marks_memory() {
    let snapshot = dataset([":A a owl:Class ."]);
    let budget = Budget::unlimited();
    let empty = BTreeSet::new();
    let binding = Binding {
        budget: &budget,
        unresolved: &empty,
        custom_rules: false,
    };
    assert!(matches!(
        decide(&snapshot, binding, &|| true),
        Err(StoreError::MaterialisationCancelled)
    ));
    let budget = Budget::new(0);
    let binding = Binding {
        budget: &budget,
        unresolved: &empty,
        custom_rules: false,
    };
    let result = decide(&snapshot, binding, &|| false).unwrap();
    assert!(result.stopped_for_memory());
}

#[test]
fn an_omitted_subclass_direction_with_a_denial_is_negative() {
    let mut failures = Vec::new();
    for right in ["owl:Nothing", "[ a owl:Class ; owl:complementOf :C ]"] {
        let result = assess(&format!(
            ":p a owl:ObjectProperty . :B a owl:Class . :C a owl:Class .
             :a a owl:NamedIndividual ; :p :b . :b a owl:NamedIndividual, :B .
             [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom :B ] rdfs:subClassOf {right} ."
        ));
        verify(
            right,
            &result,
            Verdict::Undecided,
            Some(Cause::OmittedNegative),
            &mut failures,
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn two_routes_to_one_denial_keep_the_same_repair_key() {
    let object = "
        :p a owl:ObjectProperty ; rdfs:range :C .
        :q a owl:ObjectProperty ; rdfs:range :C .
        :C a owl:Class ; rdfs:subClassOf owl:Nothing .
        :A a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom owl:Thing ] .
        :B a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :q ; owl:someValuesFrom owl:Thing ] .
        :a a owl:NamedIndividual, :A .";
    let data = r#"
        :d a owl:DatatypeProperty ; rdfs:range xsd:string .
        :B a owl:Class ; rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:integer ] .
        :a a owl:NamedIndividual ; :d "1.5"^^xsd:decimal ."#;
    let mut failures = Vec::new();
    for (name, base, extra) in [
        ("object", object, ":a a :B ."),
        ("data", data, r#":a :d "1"^^xsd:integer ."#),
    ] {
        let before = assess(base);
        let after = assess(&format!("{base} {extra}"));
        assert_eq!(before.verdict(), Verdict::Inconsistent);
        assert_eq!(after.verdict(), Verdict::Inconsistent);
        if before.keys.len() != 1 || before.keys != after.keys {
            failures.push(format!("{name}: {:?} -> {:?}", before.keys, after.keys));
        } else {
            let key = before.keys.first().unwrap();
            assert!(before.supports[key].is_subset(&after.supports[key]));
            assert!(after.supports[key].len() > before.supports[key].len());
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// OWL 2 Profiles, sections 3.2.3 and 3.2.4, admit a data existential
/// with an allowed datatype in a subclass position.
#[test]
fn a_qualified_data_existential_is_admitted_on_the_left() {
    let result = assess("
        :d a owl:DatatypeProperty . :A a owl:Class .
        [ a owl:Restriction ; owl:onProperty :d ; owl:someValuesFrom xsd:integer ] rdfs:subClassOf :A .");
    assert_eq!(result.verdict(), Verdict::Consistent);
    assert!(result.omissions.causes.is_empty());
}

#[test]
fn consistency_names_undeclared_property_and_single_repeated_operand() {
    let inferred = assess(":p rdfs:domain :C . :a :p :b .");
    assert_eq!(inferred.verdict(), Verdict::Consistent);
    let repeated = assess(":C a owl:Class ; owl:disjointWith :C .");
    assert_eq!(repeated.verdict(), Verdict::Consistent);
    let multiple = assess("[] a owl:AllDifferent ; owl:members (:a :a :b) .");
    assert_eq!(multiple.verdict(), Verdict::Consistent);
    assert!(multiple.exact_readings().unwrap().is_empty());
    assert_eq!(
        *inferred.exact_readings().unwrap(),
        [StoreReading::UndeclaredProperty(
            "http://example.com/p".into()
        )]
        .into()
    );
    assert_eq!(repeated.exact_readings().unwrap().len(), 1);
    assert!(matches!(
        repeated.exact_readings().unwrap().first(),
        Some(StoreReading::RepeatedOperand(_))
    ));
}

#[test]
fn a_guard_excludes_a_reading_that_an_unresolved_import_could_change() {
    let snapshot = dataset([":o a owl:Ontology ; owl:imports :missing .
        :p rdfs:domain owl:Nothing . :a :p :b ."]);
    let missing = snapshot
        .lookup(NamedNodeRef::new_unchecked("http://example.com/missing").into())
        .unwrap();
    let result = decide(
        &snapshot,
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &[missing].into(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap();
    assert!(!result.keys.is_empty(), "the full reading clashes");
    assert_eq!(result.verdict(), Verdict::Undecided);
    assert!(result.clash().is_none());
}

#[test]
fn a_guard_excludes_a_premise_that_names_a_disputed_class() {
    let result = assess(
        "
        :C a owl:Class, rdfs:Datatype ; rdfs:subClassOf owl:Nothing .
        :a a owl:NamedIndividual, :C .",
    );
    assert!(!result.keys.is_empty(), "the full reading clashes");
    assert!(result.omissions.causes.contains(&Cause::TwoKinds));
    assert_eq!(result.verdict(), Verdict::Undecided);
    assert!(result.clash().is_none());
}

#[test]
fn opaque_value_helper_keys_are_stable_across_dictionary_orders() {
    let contradiction = r#"
        :p a owl:DatatypeProperty ; owl:propertyDisjointWith :q .
        :q a owl:DatatypeProperty .
        :a a owl:NamedIndividual ; :p "v"^^:opaque ; :q "v"^^:opaque ."#;
    let snapshots = [
        dataset([contradiction]),
        dataset([
            r#":extra a owl:AnnotationProperty . :x :extra "other"^^:another ."#,
            contradiction,
        ]),
    ];
    let value = Literal::new_typed_literal(
        "v",
        nrese_rdf::Datatype::new(NamedNode::new_unchecked("http://example.com/opaque")).unwrap(),
    );
    assert_ne!(
        snapshots[0].lookup(value.as_ref().into()),
        snapshots[1].lookup(value.as_ref().into())
    );
    let [first, second] = snapshots.map(|snapshot| {
        decide(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap()
    });
    assert_eq!(first.verdict(), Verdict::Inconsistent);
    assert_eq!(second.verdict(), Verdict::Inconsistent);
    assert_eq!(first.keys, second.keys);
    assert_eq!(first.supports, second.supports);
}

#[test]
fn a_witness_class_keeps_its_repair_key_when_operands_change_order() {
    let [first, second] = [":A :B", ":B :A"].map(|operands| {
        assess(&format!(
            "_:ab a owl:Class ; owl:intersectionOf ({operands}) ; owl:disjointWith :C .
             :C a owl:Class . :x a _:ab, :C ."
        ))
    });
    assert_eq!(first.verdict(), Verdict::Inconsistent);
    assert_eq!(second.verdict(), Verdict::Inconsistent);
    assert!(!first.keys.is_empty());
    assert_eq!(first.keys, second.keys);
}

#[test]
fn a_certificate_names_its_assertion_range_and_exact_value_reads() {
    let decimal = "0.1234567890123456789012345678901234567891";
    let snapshot = dataset([format!(
        r#"
        {DATA_PROPERTIES} {DATA_DISJOINT}
        :p rdfs:range xsd:integer . :a :p "{decimal}"^^xsd:decimal ; :q "0.5"^^xsd:decimal .
    "#
    )]);
    let assess_snapshot = |snapshot: &Snapshot| {
        decide(
            snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap()
    };
    let term = |snapshot: &Snapshot, iri: &str| {
        snapshot
            .lookup(NamedNodeRef::new_unchecked(iri).into())
            .unwrap()
            .raw()
    };
    let value = Literal::new_typed_literal(decimal, nrese_rdf::vocab::xsd::DECIMAL);
    let value = snapshot.lookup(value.as_ref().into()).unwrap().raw();
    let assessment = assess_snapshot(&snapshot);
    let cert = assessment.clash().unwrap();
    assert!(
        cert.value_reads()
            .contains(&ValueRead::Membership(value, Datatype::Integer, false))
    );
    let p = term(&snapshot, "http://example.com/p");
    let a = term(&snapshot, "http://example.com/a");
    let range = term(&snapshot, "http://www.w3.org/2000/01/rdf-schema#range");
    let integer = term(&snapshot, &Datatype::Integer.iri());
    assert!(
        cert.statements()
            .iter()
            .any(|s| s.triple == [p, range, integer])
    );
    assert!(cert.statements().iter().any(|s| s.triple == [a, p, value]));

    let snapshot = dataset([format!("{DATA_PROPERTIES} {DATA_DISJOINT} {SAME_NUMBER}")]);
    let assessment = assess_snapshot(&snapshot);
    let cert = assessment.clash().unwrap();
    let values = [("1.0", Datatype::Decimal), ("01", Datatype::Integer)].map(|(text, datatype)| {
        let literal = Literal::new_typed_literal(
            text,
            nrese_rdf::Datatype::new(NamedNode::new_unchecked(datatype.iri())).unwrap(),
        );
        snapshot.lookup(literal.as_ref().into()).unwrap().raw()
    });
    assert!(cert.value_reads().contains(&ValueRead::Identity(
        values[0].min(values[1]),
        values[0].max(values[1])
    )));
}

#[test]
fn value_gaps_name_both_literals_whose_identity_was_unavailable() {
    let times = [
        "2000-01-01T00:00:00.0000000000000000001Z",
        "2000-01-01T00:00:00.0000000000000000002Z",
    ];
    let snapshot = dataset([format!(
        r#"
        {DATA_PROPERTIES} {DATA_DISJOINT} :a :p "{}"^^xsd:dateTimeStamp ; :q "{}"^^xsd:dateTimeStamp .
    "#,
        times[0], times[1]
    )]);
    let result = decide(
        &snapshot,
        Binding {
            budget: &Budget::unlimited(),
            unresolved: &BTreeSet::new(),
            custom_rules: false,
        },
        &|| false,
    )
    .unwrap();
    let expected = times.map(|text| {
        let literal = Literal::new_typed_literal(text, nrese_rdf::vocab::xsd::DATE_TIME_STAMP);
        (
            snapshot.lookup(literal.as_ref().into()).unwrap().raw(),
            [Cause::Unsupported].into(),
        )
    });
    assert_eq!(result.verdict(), Verdict::Undecided);
    assert_eq!(result.omissions.values, expected.into());
}

#[test]
fn a_certificate_keeps_exact_value_reads_beside_a_gap() {
    for extra in [
        r#":a :p "1234567890123456789012345678901234567890"^^xsd:integer ."#,
        r#":a :q "bad"^^xsd:integer ."#,
    ] {
        let snapshot = dataset([format!(
            r#"{DATA_PROPERTIES} {DATA_DISJOINT}
               :q rdfs:range xsd:string .
               :a :q "1"^^xsd:integer . {extra}"#
        )]);
        let result = decide(
            &snapshot,
            Binding {
                budget: &Budget::unlimited(),
                unresolved: &BTreeSet::new(),
                custom_rules: false,
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(result.verdict(), Verdict::Inconsistent, "{extra}");
        let exact = Literal::new_typed_literal("1", nrese_rdf::vocab::xsd::INTEGER);
        let term = snapshot.lookup(exact.as_ref().into()).unwrap().raw();
        assert!(
            result
                .clash()
                .unwrap()
                .value_reads()
                .contains(&ValueRead::Membership(term, Datatype::String, false,)),
            "{extra}"
        );
    }
}

#[test]
fn a_stray_typing_diagnostic_leaves_unrelated_class_assertions_eligible() {
    let snapshot =
        dataset([":x a :Unused . :A a owl:Class ; rdfs:subClassOf owl:Nothing . :a a :A ."]);
    let mut ontology = source::read_snapshot(&snapshot, &Treatments::default(), &|| false).unwrap();
    let term = |iri: &str| {
        snapshot
            .lookup(NamedNodeRef::new_unchecked(iri).into())
            .unwrap()
            .raw()
    };
    ontology.diagnostics.push(nrese_owl::Diagnostic::NotOwl {
        triple: [
            term("http://example.com/x"),
            term("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            term("http://example.com/Unused"),
        ],
    });
    let name = |term| {
        let Some(RdfTerm::NamedNode(iri)) = snapshot.decode(TermId::from_raw(term)) else {
            panic!("expected a named node");
        };
        iri.into_string()
    };
    let admit = admission::Admit {
        scratch: &Budget::unlimited(),
        room: None,
    };
    let (reading, _) = admission::read(&ontology, &name, &|| false, &OwlValues, admit).unwrap();
    assert!(reading.omissions.causes.contains(&Cause::Residue));
    let clauses = reading
        .premises
        .iter()
        .filter(|p| p.sound)
        .flat_map(|p| &p.clauses)
        .collect::<Vec<_>>();
    assert!(!kernel::all_keys(&clauses, &|| false).unwrap().is_empty());
}

#[test]
fn a_language_tagged_value_keeps_its_builtin_datatype() {
    let result = assess(
        "
        rdf:langString a rdfs:Datatype ; owl:equivalentClass xsd:integer .
        :p a owl:DatatypeProperty ; rdfs:range rdf:langString .
        :a a owl:NamedIndividual ; :p \"hello\"@en .",
    );
    assert_eq!(
        result.verdict(),
        Verdict::Undecided,
        "{:?}",
        result.omissions
    );
    assert!(result.omissions.causes.contains(&Cause::GlobalRestriction));
}

/// `definitions`, and a property whose range is `range`: a string is one of its values, an
/// integer isn't.
fn assert_range_is_string(range: &str, definitions: &str) {
    for (value, expected) in [
        ("\"text\"", Verdict::Consistent),
        ("1", Verdict::Inconsistent),
    ] {
        let result = assess(&format!(
            ":p a owl:DatatypeProperty ; rdfs:range {range} . {definitions}
             :x a owl:NamedIndividual ; :p {value} ."
        ));
        let causes = &result.omissions;
        assert_eq!(result.verdict(), expected, "{value}: {causes:?}");
    }
}

fn defined(name: &str, range: &str) -> String {
    format!("{name} a rdfs:Datatype ; owl:equivalentClass {range} .\n")
}

/// Spec (OWL 2 Structural Specification, 9.4): a defined datatype stands for the range of its
/// definition, however many definitions lie between.
#[test]
fn a_datatype_stands_for_its_range_through_a_long_chain_of_definitions() {
    let mut chain: String = (0..20_000)
        .map(|i| defined(&format!(":a{i}"), &format!(":a{}", i + 1)))
        .collect();
    chain += &defined(":a20000", "xsd:string");
    assert_range_is_string(":a0", &chain);
}

/// Spec (as above): and however many definitions share one.
#[test]
fn a_datatype_stands_for_its_range_where_definitions_share_others() {
    let both = |i: usize| format!("[ a rdfs:Datatype ; owl:intersectionOf ( :a{i} :b{i} ) ]");
    let mut shared: String = (0..60)
        .flat_map(|i| [("a", i), ("b", i)])
        .map(|(side, i)| defined(&format!(":{side}{i}"), &both(i + 1)))
        .collect();
    shared += &defined(":a60", "xsd:string");
    shared += &defined(":b60", "xsd:string");
    assert_range_is_string(&both(0), &shared);
}

/// Spec (docs/spec/reasoning-semantics.md, `omitted-positive`): an axiom outside OWL 2 QL that
/// states no negation is omitted as such, and a clash beside it is found, however often its
/// class shares its parts.
#[test]
fn an_omitted_class_that_shares_its_parts_leaves_the_assessment_as_it_is() {
    use std::fmt::Write as _;

    let mut ontology = ":r a owl:ObjectProperty . :s a owl:ObjectProperty . :C a owl:Class .
        :A a owl:Class ; rdfs:subClassOf
            [ a owl:Restriction ; owl:onProperty :r ; owl:someValuesFrom _:e0 ] .\n"
        .to_owned();
    for i in 0..60 {
        let some = |property: &str| {
            format!(
                "[ a owl:Restriction ; owl:onProperty :{property} ; owl:someValuesFrom _:e{} ]",
                i + 1
            )
        };
        writeln!(
            ontology,
            "_:e{i} a owl:Class ; owl:intersectionOf ( {} {} ) .",
            some("r"),
            some("s")
        )
        .unwrap();
    }
    ontology += "_:e60 a owl:Class ; owl:unionOf ( :A :C ) .\n";
    let without = assess(&ontology);
    assert_ne!(without.verdict(), Verdict::Inconsistent);
    assert!(!without.omissions.causes.contains(&Cause::OmittedNegative));
    let clash = assess(&format!(
        "{ontology} :x a owl:NamedIndividual, owl:Nothing ."
    ));
    assert_eq!(clash.verdict(), Verdict::Inconsistent);
}

/// Spec: a ruleset is OWL 2 QL by its base, all that stands before the first `+custom:`, and has
/// rules of the user's own where one follows.
#[test]
fn a_ruleset_is_ql_by_its_base() {
    for (ruleset, ql) in [
        ("owl2-ql", Some(false)),
        ("owl2-ql+custom:x", Some(true)),
        ("owl2-ql+custom:", Some(true)),
        ("owl2-ql+custom:a+custom:b", Some(true)),
        ("owl2-qlx", None),
        ("owl2-qlx+custom:x", None),
        ("owl2-ql+customx", None),
        ("owl2-rl+custom:owl2-ql", None),
        ("custom:owl2-ql", None),
        ("+custom:owl2-ql", None),
        ("", None),
    ] {
        assert_eq!(QlAssessment::ruleset(ruleset), ql, "{ruleset:?}");
    }
}
