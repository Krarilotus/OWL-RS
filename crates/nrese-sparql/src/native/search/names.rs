//! Two names for one node beside a search. Which triples are one search is what the query's text says, so where
//! the OWL 2 QL rewriting makes two nodes one it leaves both names in the searches' triples and holds them
//! together beside the pattern ([`hold`]); once the searches are read, one name is written for the two
//! ([`one_name`]).

use std::collections::{HashMap, HashSet};

use nrese_rdf::{Datatype, Literal, NamedNode, Variable};
use nrese_sparql_syntax::algebra::Expression;
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};

use super::Search;

/// What marks a condition of the rewriting's own ([`hold`]): a literal whose datatype no query can write. It
/// has no truth value, so `mark || condition` holds where the condition does, and reads no name.
fn mark() -> Expression {
    let datatype = Datatype::new(NamedNode::new_unchecked(" held")).expect("no language's");
    Expression::Literal(Literal::new_typed_literal("", datatype))
}

/// The condition that `x` is `term`; if `unbound`, only where `x` is bound. Evaluation knows it by its mark, never
/// by its form.
pub(in crate::native) fn hold(x: &Variable, term: Expression, unbound: bool) -> Expression {
    let or = |a, b| Expression::Or(Box::new(a), Box::new(b));
    let named = Box::new(Expression::Variable(x.clone()));
    let mut same = Expression::SameTerm(named, Box::new(term));
    if unbound {
        let bound = Box::new(Expression::Bound(x.clone()));
        same = or(Expression::Not(bound), same);
    }
    or(mark(), same)
}

/// The name and the term that `conjunct` holds together, if it is one of [`hold`]'s.
fn held(conjunct: &Expression) -> Option<(&Variable, TermPattern)> {
    let Expression::Or(marked, same) = conjunct else {
        return None;
    };
    (**marked == mark()).then_some(())?;
    let same = match &**same {
        Expression::Or(_, same) => same,
        _ => same,
    };
    // A value put in for the name since is no name: the condition is asked as it stands.
    let Expression::SameTerm(x, term) = &**same else {
        return None;
    };
    let term = match &**term {
        Expression::Variable(v) => v.clone().into(),
        Expression::NamedNode(n) if !internal::is_constant(n.as_str()) => n.clone().into(),
        _ => return None,
    };
    match &**x {
        Expression::Variable(x) => Some((x, term)),
        _ => None,
    }
}

/// Whether a conjunct of `expression` is one of [`hold`]'s.
pub(in crate::native) fn holds(expression: &Expression) -> bool {
    match expression {
        Expression::And(a, b) => holds(a) || holds(b),
        conjunct => held(conjunct).is_some(),
    }
}

/// Conditions with the names each reads, and others.
type Apart<'a> = (Vec<(&'a Expression, Vec<Variable>)>, Vec<&'a Expression>);

/// The conjuncts of `expression` that hold two names together ([`hold`]), and the others.
pub(in crate::native) fn held_apart(expression: &Expression) -> Apart<'_> {
    let (mut conjuncts, mut names) = (Vec::new(), Vec::new());
    crate::native::pushdown::conjuncts_of(expression, &mut conjuncts);
    conjuncts.retain(|conjunct| {
        let Some((x, term)) = held(conjunct) else {
            return true;
        };
        let mut read = vec![x.clone()];
        if let TermPattern::Variable(v) = term {
            read.push(v);
        }
        names.push((*conjunct, read));
        false
    });
    (names, conjuncts)
}

/// Writes one name for each two that `filters` hold together, in the lookups of `searches` and in
/// `triples`, which bind both; those conditions are done. Each name that is gone, with its term. One
/// that a search itself gives, that is `given` from elsewhere, or that stands as a predicate, stays.
pub(super) fn one_name(
    searches: &mut [Search],
    triples: &mut [TriplePattern],
    given: Vec<Variable>,
    filters: &mut Vec<(&Expression, Vec<Variable>)>,
) -> Vec<(Variable, TermPattern)> {
    if filters.is_empty() {
        return Vec::new();
    }
    let mut stays: HashSet<TermPattern> =
        (searches.iter().flat_map(Search::vars).map(Into::into)).collect();
    stays.extend(given.into_iter().map(Into::into));
    let lookups = searches.iter_mut().filter_map(|s| s.lookup.as_mut());
    let mut all: Vec<_> = lookups.chain(triples.iter_mut()).collect();
    // The lists are read: a blank node left is the variable it stands for, as a scan has it.
    let name = |term: &TermPattern| match term {
        TermPattern::BlankNode(b) => internal::blank_variable(b).into(),
        term => term.clone(),
    };
    let mut bound = HashSet::new();
    for triple in &all {
        bound.extend([&triple.subject, &triple.object].map(name));
        if let NamedNodePattern::Variable(v) = &triple.predicate {
            stays.insert(v.clone().into());
        }
    }
    let mut names: HashMap<TermPattern, TermPattern> = HashMap::new();
    let mut gone = Vec::new();
    filters.retain(|(conjunct, _)| {
        let Some((x, term)) = held(conjunct) else {
            return true;
        };
        let own = TermPattern::from(x.clone());
        let known = !matches!(term, TermPattern::Variable(_)) || bound.contains(&term);
        // The name that stands for others stays, and one goes once: a step from each to its term.
        if !known || !bound.contains(&own) || stays.contains(&own) || names.contains_key(&term) {
            return true;
        }
        stays.extend([own.clone(), term.clone()]);
        names.insert(own, term.clone());
        gone.push((x.clone(), term));
        false
    });
    for end in (all.iter_mut()).flat_map(|t| [&mut t.subject, &mut t.object]) {
        if let Some(term) = names.get(&name(end)) {
            *end = term.clone();
        }
    }
    gone
}
