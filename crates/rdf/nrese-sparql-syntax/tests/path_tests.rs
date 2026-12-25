//! What a property path can match, read off the path itself.

use nrese_rdf::NamedNode;
use nrese_sparql_syntax::algebra::PropertyPathExpression as P;

/// Spec (SPARQL 1.1 Query §9.3 and §18.4: `p*` and `p?` match the zero-length path, a step,
/// `p+` and a negated set don't; `^p` and `p+` do where `p` does, a sequence where every
/// step does, an alternative where one does): whether each path form can match zero steps.
#[test]
fn each_path_form_can_match_zero_steps_or_not() {
    let iri = || NamedNode::new_unchecked("http://e/p");
    let p = || P::NamedNode(iri());
    let star = || P::ZeroOrMore(Box::new(p()));
    let cases = [
        ("p", p(), false),
        ("!(p)", P::NegatedPropertySet(vec![iri()]), false),
        ("p*", star(), true),
        ("p?", P::ZeroOrOne(Box::new(p())), true),
        ("p+", P::OneOrMore(Box::new(p())), false),
        ("(p*)+", P::OneOrMore(Box::new(star())), true),
        ("^p", P::Reverse(Box::new(p())), false),
        ("^(p*)", P::Reverse(Box::new(star())), true),
        ("p*/p", P::Sequence(vec![star(), p()]), false),
        ("p*/p*", P::Sequence(vec![star(), star()]), true),
        ("p|p", P::Alternative(vec![p(), p()]), false),
        ("p|p*", P::Alternative(vec![p(), star()]), true),
    ];
    let wrong: Vec<&str> = (cases.iter())
        .filter(|(_, path, zero)| path.can_match_zero() != *zero)
        .map(|(text, ..)| *text)
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}
