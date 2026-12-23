//! Consistency rules of one name: each is a rule of its own.

use std::sync::Arc;

use nrese_engine::{EncodedQuad, Engine, EngineConfig, TermId};
use nrese_rdf::NamedNodeRef;

use crate::engine::{Program, maintain};
use crate::eval::NEVER;
use crate::{ReasonerConfig, ReasoningMode, UserRules};

/// Two denials of one name over one variable each.
const DENIALS: &str = "
Prefices { ex : http://example.com/ }
Rules
{
Consistency: denied
  x <ex:p> x
  ---------------

Consistency: denied
  x <ex:q> x
  ---------------
}
";

/// The clashes a change reports, `insert`ed and `delete`d over a state `held`, each fact a
/// predicate and the resource it relates to itself.
fn reported(held: &[[&str; 2]], insert: &[[&str; 2]], delete: &[[&str; 2]]) -> usize {
    let engine = Engine::new(EngineConfig::default()).unwrap();
    let rules = UserRules::pie("denials.pie", DENIALS).expect("the ruleset compiles");
    let rules = ReasonerConfig::for_mode(ReasoningMode::Custom)
        .with_rules(Some(Arc::new(rules)))
        .expect("custom rules")
        .materialised_program()
        .unwrap();
    let mut tx = engine.transaction();
    let program = Program::compile(&rules, &|term| tx.intern(term));
    let loops = |tx: &nrese_engine::Transaction<'_>, facts: &[[&str; 2]]| {
        let id = |name: &str| {
            let iri = format!("http://example.com/{name}");
            tx.intern(NamedNodeRef::new_unchecked(&iri).into())
        };
        let quads = facts.iter().map(|&[p, x]| {
            let (p, x) = (id(p), id(x));
            EncodedQuad::new(x, p, x, TermId::DEFAULT_GRAPH)
        });
        quads.collect::<Vec<_>>()
    };
    for quad in loops(&tx, held) {
        tx.insert_encoded(quad);
    }
    tx.commit().unwrap();
    let mut tx = engine.transaction();
    for quad in loops(&tx, insert) {
        tx.insert_encoded(quad);
    }
    for quad in loops(&tx, delete) {
        tx.remove_encoded(quad);
    }
    let found = maintain(&program, None, &mut tx, NEVER).unwrap().violations;
    assert!(found.complete());
    found.at_least()
}

/// Spec (GraphDB's rule syntax: each `Consistency` entry is a rule, its name only a name):
/// two of one name broken by one resource are two clashes.
#[test]
fn two_denials_of_one_name_are_two_clashes() {
    assert_eq!(reported(&[], &[["p", "a"], ["q", "a"]], &[]), 2);
}

/// Spec (a change is refused for each clash it introduces): a resource that broke one denial
/// before the change and breaks another of the same name by it is a new clash.
#[test]
fn an_old_clash_hides_no_new_one_of_the_same_name() {
    let held = [["p", "a"], ["p", "b"]];
    assert_eq!(reported(&held, &[["q", "a"]], &[["p", "b"]]), 1);
}
