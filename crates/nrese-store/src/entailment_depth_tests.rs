use super::*;
use crate::StoreConfig;
use nrese_reasoner::rulesets::Ruleset;

fn iri(local: &str) -> nrese_rdf::NamedNode {
    nrese_rdf::NamedNode::new_unchecked(format!("http://example.com/{local}"))
}

/// A term `depth` levels deep around `leaf`, built without recursion.
fn deep(depth: usize, leaf: &str) -> Term {
    let mut term: Term = iri(leaf).into();
    for _ in 0..depth {
        term = Triple::new(iri("s"), iri("p"), term).into();
    }
    term
}

/// A conclusion's opposite comes from the caller: one nesting past the store's limit is
/// refused, nothing of it interned.
#[test]
fn a_refutation_past_the_limit_is_refused_interning_nothing() {
    let store = StoreService::new(StoreConfig {
        max_triple_term_depth: 4,
        ..StoreConfig::in_memory()
    })
    .unwrap();
    let opposite = Triple::new(iri("a"), iri("q"), deep(5, "leaf"));
    let result = store.refutes(
        &store.engine().snapshot(),
        &Ruleset::Owl2Rl.into(),
        &Opposite::Property(opposite),
    );
    assert!(
        matches!(result, Err(StoreError::TermTooDeep(_))),
        "{:?}",
        result.err()
    );
    let snapshot = store.engine().snapshot();
    for depth in 0..=5 {
        assert_eq!(
            snapshot.lookup(deep(depth, "leaf").as_ref()),
            None,
            "{depth}"
        );
    }
}
