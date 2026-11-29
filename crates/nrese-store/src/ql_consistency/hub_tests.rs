use super::*;
use crate::ql_consistency::atom_counts::{NEW_ENTRIES, NEW_NODES};
use crate::ql_consistency::kernel::DATA_KEY_ATOMS;
use crate::ql_consistency::{Binding, Verdict, decide_with_config, tests::raw_quads};
use crate::{StoreConfig, StoreError};
use nrese_rdf::NamedNode;
use nrese_xsd::owl::{Datatype, Value};
use std::fmt::Write as _;

thread_local! {
    pub(super) static SOURCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static CLOSURE_REBUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[test]
fn hub_record_matches_fresh_after_crossing() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let config = StoreConfig {
        ql_hub_degree: 4,
        ..StoreConfig::in_memory()
    };
    let bound = config.ql_hub_degree;
    let edges: Vec<_> = (0..bound)
        .map(|i| raw_quads(&format!(":a :p :b{i} .")).remove(0))
        .collect();
    let mut tx = engine.transaction();
    for quad in raw_quads(":p a owl:ObjectProperty .") {
        tx.insert(quad.as_ref());
    }
    for quad in &edges {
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
    let key = singleton("http://example.com/a");
    let base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
    assert!(base.state.as_ref().unwrap().sources.get(&key).is_none());
    let mut copy = edges[0].clone();
    copy.graph_name = NamedNode::new_unchecked("http://example.com/copy").into();
    let mut tx = engine.transaction();
    assert!(tx.insert(copy.as_ref()));
    let up = base
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let fresh = decide_with_config(&tx.pending_snapshot(), binding(), &config, None).unwrap();
    up.assert_fresh(&fresh);
    let record = up.state.as_ref().unwrap().sources.get(&key).unwrap();
    let rebuilt = fresh.state.as_ref().unwrap().sources.get(&key).unwrap();
    assert_eq!(record.degree, rebuilt.degree);
    assert!(record.atoms.iter().eq(rebuilt.atoms.iter()));
    assert_eq!(record.closure, rebuilt.closure);
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    assert!(tx.remove(edges[0].as_ref()));
    let inside = up
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let at = tx.pending_snapshot();
    let fresh = decide_with_config(&at, binding(), &config, None).unwrap();
    inside.assert_fresh(&fresh);
    inside
        .state
        .as_ref()
        .unwrap()
        .assert_hub_records(fresh.state.as_ref().unwrap(), &at);
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    assert!(tx.remove(copy.as_ref()));
    for quad in &edges[1..bound - 1] {
        assert!(tx.remove(quad.as_ref()));
    }
    let down = inside
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let fresh = decide_with_config(&tx.pending_snapshot(), binding(), &config, None).unwrap();
    down.assert_fresh(&fresh);
    assert_eq!(down.verdict(), Verdict::Consistent);
    assert!(down.state.as_ref().unwrap().sources.get(&key).is_none());
}

#[test]
fn a_hub_with_only_fixed_facts_matches_fresh_through_edits() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let config = StoreConfig {
        ql_hub_degree: 4,
        ..StoreConfig::in_memory()
    };
    let mut tx = engine.transaction();
    for quad in raw_quads(":p a owl:ObjectProperty .") {
        tx.insert(quad.as_ref());
    }
    for i in 0..5 {
        let mut quad = raw_quads(&format!(":a :p :b{i} .")).remove(0);
        quad.graph_name = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#Thing").into();
        assert!(tx.insert(quad.as_ref()));
    }
    tx.commit().unwrap();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let key = singleton("http://example.com/a");
    let mut base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
    let initial = base.state.as_ref().unwrap().sources.get(&key).unwrap();
    assert_eq!(initial.degree, 5);
    assert!(initial.atoms.is_empty());
    let editable = raw_quads(":a :p :editable .").remove(0);
    for insert in [true, false] {
        let mut tx = engine.transaction();
        assert!(if insert {
            tx.insert(editable.as_ref())
        } else {
            tx.remove(editable.as_ref())
        });
        let next = base
            .maintain(&tx, tx.asserted_identity_after(), &|| false)
            .unwrap()
            .unwrap();
        let at = tx.pending_snapshot();
        let fresh = decide_with_config(&at, binding(), &config, None).unwrap();
        next.assert_fresh(&fresh);
        let state = next.state.as_ref().unwrap();
        state.assert_hub_records(fresh.state.as_ref().unwrap(), &at);
        assert_eq!(
            state.sources.get(&key).unwrap().degree,
            5 + usize::from(insert)
        );
        tx.commit().unwrap();
        base = next;
    }
}

#[test]
fn deleting_a_fact_without_denials_skips_reading_an_ordinary_source() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let config = StoreConfig::in_memory();
    let fact = raw_quads(":a a :A .").remove(0);
    let mut tx = engine.transaction();
    for quad in raw_quads(":A a owl:Class .") {
        tx.insert(quad.as_ref());
    }
    assert!(tx.insert(fact.as_ref()));
    tx.commit().unwrap();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
    assert_eq!(base.verdict(), Verdict::Consistent);
    let mut tx = engine.transaction();
    assert!(tx.remove(fact.as_ref()));
    SOURCE_READS.with(|count| count.set(0));
    let next = base
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let fresh = decide_with_config(&tx.pending_snapshot(), binding(), &config, None).unwrap();
    next.assert_fresh(&fresh);
    assert_eq!(SOURCE_READS.with(std::cell::Cell::get), 0);
}

#[test]
fn a_hub_loses_a_data_class_seed_only_with_its_last_value() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let config = StoreConfig {
        ql_hub_degree: 4,
        ..StoreConfig::in_memory()
    };
    let mut tx = engine.transaction();
    for quad in raw_quads(
        r#"
        :p a owl:DatatypeProperty .
        :A a owl:Class .
        [ owl:onProperty :p ; owl:someValuesFrom xsd:integer ] rdfs:subClassOf :A .
        :a :p 1, 2, "a", "b", "c", "d" .
    "#,
    ) {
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
    let mut base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
    let key = singleton("http://example.com/a");
    let class = Concept::Named("http://example.com/A".to_owned());
    let holds = |assessment: &QlAssessment| {
        assessment
            .state
            .as_ref()
            .unwrap()
            .sources
            .get(&key)
            .unwrap()
            .closure
            .contains(&class)
    };
    assert!(holds(&base));
    for (literal, insert, expected, rebuilds) in [
        (1, false, true, 0),
        (2, false, false, 1),
        (3, true, true, 1),
        (4, true, true, 0),
    ] {
        let quad = raw_quads(&format!(":a :p {literal} .")).remove(0);
        let mut tx = engine.transaction();
        assert!(if insert {
            tx.insert(quad.as_ref())
        } else {
            tx.remove(quad.as_ref())
        });
        CLOSURE_REBUILDS.with(|count| count.set(0));
        let next = base
            .maintain(&tx, tx.asserted_identity_after(), &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(CLOSURE_REBUILDS.with(std::cell::Cell::get), rebuilds);
        let at = tx.pending_snapshot();
        let fresh = decide_with_config(&at, binding(), &config, None).unwrap();
        next.assert_fresh(&fresh);
        next.state
            .as_ref()
            .unwrap()
            .assert_hub_records(fresh.state.as_ref().unwrap(), &at);
        assert_eq!(holds(&next), expected);
        tx.commit().unwrap();
        base = next;
    }
}

fn data_hub(values: usize) -> nrese_engine::Engine {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let mut body = String::from(
        ":p a owl:DatatypeProperty ; owl:propertyDisjointWith :q .
         :q a owl:DatatypeProperty ; rdfs:range xsd:integer .",
    );
    for value in 0..values {
        let property = if value + 1 == values { "q" } else { "p" };
        writeln!(body, ":a :{property} {value} .").unwrap();
    }
    let mut tx = engine.transaction();
    for quad in raw_quads(&body) {
        tx.insert(quad.as_ref());
    }
    tx.commit().unwrap();
    engine
}

#[test]
fn a_value_edit_shares_the_hub_and_checks_only_its_value_group() {
    let engine = data_hub(10_000);
    let config = StoreConfig::in_memory();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
    let key = singleton("http://example.com/a");
    let value = Value::parse("0", Datatype::Integer, None).unwrap();
    let group_size = |assessment: &QlAssessment| {
        assessment
            .state
            .as_ref()
            .unwrap()
            .sources
            .get(&key)
            .unwrap()
            .atoms
            .value_group(&value)
            .count()
    };
    assert_eq!(base.verdict(), Verdict::Consistent);
    assert_eq!(group_size(&base), 1);
    let quad = raw_quads(":a :q 0 .").remove(0);

    {
        let mut tx = engine.transaction();
        assert!(tx.insert(quad.as_ref()));
        NEW_ENTRIES.with(|count| count.set(0));
        let stopped = || NEW_ENTRIES.with(std::cell::Cell::get) > 0;
        assert!(matches!(
            base.maintain(&tx, tx.asserted_identity_after(), &stopped),
            Err(StoreError::MaterialisationCancelled)
        ));
        assert_eq!(group_size(&base), 1);
    }
    {
        let mut tx = engine.transaction();
        assert!(tx.insert(quad.as_ref()));
        NEW_ENTRIES.with(|count| count.set(0));
        NEW_NODES.with(|count| count.set(0));
        DATA_KEY_ATOMS.with(|count| count.set(0));
        let candidate = base
            .maintain(&tx, tx.asserted_identity_after(), &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(candidate.verdict(), Verdict::Inconsistent);
        assert_eq!(group_size(&candidate), 2);
        assert_eq!(NEW_ENTRIES.with(std::cell::Cell::get), 1);
        let nodes = NEW_NODES.with(std::cell::Cell::get);
        assert!((1..=40).contains(&nodes), "allocated {nodes} tree nodes");
        assert_eq!(DATA_KEY_ATOMS.with(std::cell::Cell::get), 2);
        let at = tx.pending_snapshot();
        let fresh = decide_with_config(&at, binding(), &config, None).unwrap();
        candidate.assert_fresh(&fresh);
        candidate
            .state
            .as_ref()
            .unwrap()
            .assert_hub_records(fresh.state.as_ref().unwrap(), &at);
    }
    assert_eq!(base.verdict(), Verdict::Consistent);
    assert_eq!(group_size(&base), 1);
}

#[test]
fn a_stable_hub_keeps_self_loop_support_until_the_loop_is_deleted() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let config = StoreConfig {
        ql_hub_degree: 4,
        ..StoreConfig::in_memory()
    };
    let mut tx = engine.transaction();
    for quad in raw_quads(
        ":r a owl:ObjectProperty, owl:IrreflexiveProperty .
         :a :r :b, :c .
         :d :r :a .
         :e :r :a .
         :f :r :a .",
    ) {
        assert!(tx.insert(quad.as_ref()));
    }
    tx.commit().unwrap();
    let budget = Budget::unlimited();
    let unresolved = BTreeSet::new();
    let binding = || Binding {
        budget: &budget,
        unresolved: &unresolved,
        custom_rules: false,
    };
    let key = singleton("http://example.com/a");
    let mut base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
    assert_eq!(base.verdict(), Verdict::Consistent);
    let closure = base
        .state
        .as_ref()
        .unwrap()
        .sources
        .get(&key)
        .unwrap()
        .closure
        .clone();
    let self_loop = raw_quads(":a :r :a .").remove(0);
    let other_edge = raw_quads(":a :r :g .").remove(0);

    for (quad, insert, expected, edge_supports) in [
        (&self_loop, true, Verdict::Inconsistent, 1),
        (&other_edge, true, Verdict::Inconsistent, 1),
        (&self_loop, false, Verdict::Consistent, 0),
    ] {
        let mut tx = engine.transaction();
        assert!(if insert {
            tx.insert(quad.as_ref())
        } else {
            tx.remove(quad.as_ref())
        });
        let next = base
            .maintain(&tx, tx.asserted_identity_after(), &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(next.verdict(), expected);
        let fresh = decide_with_config(&tx.pending_snapshot(), binding(), &config, None).unwrap();
        next.assert_fresh(&fresh);
        let record = next.state.as_ref().unwrap().sources.get(&key).unwrap();
        assert_eq!(record.closure, closure);
        assert_eq!(
            next.supports
                .values()
                .flatten()
                .filter(|support| matches!(support, Support::Edge))
                .count(),
            edge_supports
        );
        tx.commit().unwrap();
        base = next;
    }
}

#[test]
fn a_hubs_changed_value_groups_keep_the_other_clashes() {
    for bound in [256, 4] {
        let engine = data_hub(520);
        let config = StoreConfig {
            ql_hub_degree: bound,
            ..StoreConfig::in_memory()
        };
        let budget = Budget::unlimited();
        let unresolved = BTreeSet::new();
        let binding = || Binding {
            budget: &budget,
            unresolved: &unresolved,
            custom_rules: false,
        };
        let mut base = decide_with_config(&engine.snapshot(), binding(), &config, None).unwrap();
        let mut extra = String::from(":a :q 0, 1 .\n");
        for value in 1_000..1_032 {
            writeln!(extra, ":a :p {value} .").unwrap();
        }
        for (insert, body, groups, ranges) in [
            (true, extra.as_str(), 2, 0),
            (false, ":a :p 0 .", 1, 0),
            (false, ":a :q 0 .", 1, 0),
            (true, ":a :p 0 .", 1, 0),
            (true, ":a :q 0 .", 2, 0),
            (true, r#":a :q "not numeric" ."#, 2, 1),
            (false, ":a :q 1 .", 1, 1),
            (false, r#":a :q "not numeric" ."#, 1, 0),
            (false, ":a :q 0 .", 0, 0),
        ] {
            let mut tx = engine.transaction();
            for quad in raw_quads(body) {
                assert!(if insert {
                    tx.insert(quad.as_ref())
                } else {
                    tx.remove(quad.as_ref())
                });
            }
            let next = base
                .maintain(&tx, tx.asserted_identity_after(), &|| false)
                .unwrap()
                .unwrap();
            let at = tx.pending_snapshot();
            let fresh = decide_with_config(&at, binding(), &config, None).unwrap();
            next.assert_fresh(&fresh);
            next.state
                .as_ref()
                .unwrap()
                .assert_hub_records(fresh.state.as_ref().unwrap(), &at);
            let pairs = next
                .supports
                .values()
                .flatten()
                .filter(|support| matches!(support, Support::EqualValue(..)))
                .count();
            assert_eq!(pairs, groups, "bound {bound}, batch {body}");
            let violations = next
                .supports
                .values()
                .flatten()
                .filter(|support| matches!(support, Support::RangeValue(..)))
                .count();
            assert_eq!(violations, ranges, "bound {bound}, batch {body}");
            tx.commit().unwrap();
            base = next;
        }
    }
}
