use super::*;
use crate::ql_consistency::{Binding, Verdict, decide, tests::raw_quads};

#[test]
fn hub_record_matches_fresh_after_crossing() {
    let engine = nrese_engine::Engine::new(nrese_engine::EngineConfig::default()).unwrap();
    let bound = hub_degree();
    let edges: Vec<_> = (0..bound + 1)
        .map(|i| raw_quads(&format!(":a :p :b{i} .")).remove(0))
        .collect();
    let mut tx = engine.transaction();
    for quad in raw_quads(":p a owl:ObjectProperty .") {
        tx.insert(quad.as_ref());
    }
    for quad in &edges[..bound] {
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
    let base = decide(&engine.snapshot(), binding(), &|| false).unwrap();
    assert!(base.state.as_ref().unwrap().sources.get(&key).is_none());
    let mut tx = engine.transaction();
    assert!(tx.insert(edges[bound].as_ref()));
    let up = base
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let fresh = decide(&tx.pending_snapshot(), binding(), &|| false).unwrap();
    up.assert_fresh(&fresh);
    let record = up.state.as_ref().unwrap().sources.get(&key).unwrap();
    let rebuilt = fresh.state.as_ref().unwrap().sources.get(&key).unwrap();
    assert_eq!(record.degree, rebuilt.degree);
    assert_eq!(record.atoms, rebuilt.atoms);
    assert_eq!(record.closure, rebuilt.closure);
    assert_eq!(record.data_reads, rebuilt.data_reads);
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    assert!(tx.remove(edges[bound].as_ref()));
    let inside = up
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let at = tx.pending_snapshot();
    let fresh = decide(&at, binding(), &|| false).unwrap();
    inside
        .state
        .as_ref()
        .unwrap()
        .assert_hub_records(fresh.state.as_ref().unwrap(), &at);
    tx.commit().unwrap();

    let mut tx = engine.transaction();
    for quad in &edges[bound / 2 - 1..bound] {
        assert!(tx.remove(quad.as_ref()));
    }
    let down = inside
        .maintain(&tx, tx.asserted_identity_after(), &|| false)
        .unwrap()
        .unwrap();
    let fresh = decide(&tx.pending_snapshot(), binding(), &|| false).unwrap();
    down.assert_fresh(&fresh);
    assert_eq!(down.verdict(), Verdict::Consistent);
    assert!(down.state.as_ref().unwrap().sources.get(&key).is_none());
}
