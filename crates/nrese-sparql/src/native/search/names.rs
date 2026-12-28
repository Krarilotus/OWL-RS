//! Two names for one node beside a search. The query's text says which triples are one search, so the OWL 2 QL
//! rewriting leaves both in them, held together beside the pattern ([`hold`]) until the searches are read
//! ([`one_name`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use nrese_rdf::{Datatype, Literal, NamedNode, Variable};
use nrese_sparql_syntax::algebra::{Expression, GraphPattern, PropertyPathExpression as Path};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::{Node, NodeMut};

use nrese_exec::{IdTable, UNDEF};

use super::{Context, NativeResult, Solutions};
use crate::native::equality::SAME_AS;
use crate::native::expression_variables;

/// What marks a condition of the rewriting's own ([`hold`]): a literal whose datatype no query can write. It
/// has no truth value, so `mark || condition` holds where the condition does, and reads no name.
const MARK: &str = " held";
fn mark() -> Expression {
    let datatype = Datatype::new(NamedNode::new_unchecked(MARK)).expect("no language's");
    Expression::Literal(Literal::new_typed_literal("", datatype))
}

/// The condition that `x` is `term`. Where a search leaves one of them empty, it gets the other's value
/// ([`Context::filled`]): which place that is, the query's text doesn't always show. Evaluation knows it by its mark,
/// never by its form.
pub(in crate::native) fn hold(x: &Variable, term: Expression) -> Expression {
    let named = Box::new(Expression::Variable(x.clone()));
    let same = Expression::SameTerm(named, Box::new(term));
    Expression::Or(Box::new(mark()), Box::new(same))
}

/// What `conjunct` holds together, if it is one of [`hold`]'s.
fn both(conjunct: &Expression) -> Option<(&Expression, &Expression)> {
    match conjunct {
        Expression::Or(marked, same) => match (&**marked, &**same) {
            (Expression::Literal(l), Expression::SameTerm(x, term)) => {
                (l.datatype().as_str() == MARK).then_some((&**x, &**term))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The name and the term that `conjunct` holds together, if it is one of [`hold`]'s: a value put in for one of the two
/// since is the term, on whichever side it stands.
fn held(conjunct: &Expression) -> Option<(&Variable, TermPattern)> {
    let (x, term) = match both(conjunct)? {
        (Expression::Variable(x), term) | (term, Expression::Variable(x)) => (x, term),
        _ => return None,
    };
    let term = match term {
        Expression::Variable(v) => v.clone().into(),
        Expression::NamedNode(n) => n.clone().into(),
        _ => return None,
    };
    Some((x, term))
}

/// The name that `conjunct` holds to an IRI, if it is one of [`hold`]'s.
pub(super) fn held_to_iri(conjunct: &Expression) -> Option<&Variable> {
    held(conjunct).and_then(|(x, term)| matches!(term, TermPattern::NamedNode(_)).then_some(x))
}

impl Context<'_> {
    /// `solutions` where of two names that `held` holds together ([`hold`]) one that the searches left empty has the
    /// other's value: first those that others are held to.
    pub(in crate::native) fn filled(
        &self,
        mut solutions: Solutions,
        held: &[(&Expression, Vec<Variable>)],
    ) -> NativeResult<Solutions> {
        let sides = held.iter().filter_map(|(conjunct, _)| both(conjunct));
        for (name, value) in (sides.clone().map(|(x, term)| (term, x))).chain(sides) {
            let Expression::Variable(name) = name else {
                continue;
            };
            let at = solutions.column(name);
            if at.is_some_and(|at| !solutions.table.column(at).contains(&UNDEF)) {
                continue;
            }
            solutions = self.extend(solutions, name, value, 0)?;
            let Some(at) = at else {
                continue;
            };
            solutions = self.reshaped(solutions, 0, |solutions| {
                let (mut vars, ordered) = (solutions.vars, solutions.ordered);
                let mut columns = solutions.table.into_columns();
                let (_, values) = (vars.pop(), columns.pop().expect("the values"));
                for (id, value) in columns[at].iter_mut().zip(values) {
                    *id = if *id == UNDEF { value } else { *id };
                }
                let table = IdTable::from_columns(columns);
                Solutions {
                    vars,
                    table,
                    ordered,
                }
            })?;
        }
        Ok(solutions)
    }
}

/// Whether a conjunct of `expression` is one of [`hold`]'s.
pub(in crate::native) fn holds(expression: &Expression) -> bool {
    match expression {
        Expression::And(a, b) => holds(a) || holds(b),
        conjunct => held(conjunct).is_some(),
    }
}

/// The names that a condition of [`hold`]'s in `pattern` holds together, those in an `EXISTS` inside it too.
pub(in crate::native) fn held_names(pattern: &GraphPattern) -> BTreeSet<Variable> {
    let mut names = BTreeSet::new();
    pattern.find(&mut |node| {
        if let Node::Expression(expression) = node
            && let Some((x, term)) = held(expression)
        {
            names.insert(x.clone());
            if let TermPattern::Variable(v) = term {
                names.insert(v);
            }
        }
        false
    });
    names
}

/// Where a node may have two names: makes a variable for them that no other pattern has, or a `MINUS` compares by it.
type Made<'a> = Option<&'a dyn Fn() -> Variable>;

/// Writes below `node` one name for those of `bound` that conditions of [`hold`]'s hold together, and their values beside
/// it: with values put in for all of `bound`, the text has one node there.
pub(in crate::native) fn settle(node: NodeMut<'_>, bound: &HashSet<Variable>, made: Made<'_>) {
    let pattern = match node {
        NodeMut::Pattern(pattern) => pattern,
        NodeMut::Expression(expression) => {
            return (expression.children_mut().into_iter())
                .for_each(|child| settle(child, bound, made));
        }
    };
    if let GraphPattern::Filter { expr, inner } = pattern
        && holds(expr)
    {
        let (conditions, others) = held_apart(expr);
        let mut others: Vec<Expression> = others.into_iter().cloned().collect();
        // Where the term they are held to has no value, the first of them stands for the others.
        let (mut names, mut first) = (BTreeMap::new(), HashMap::new());
        for (conjunct, _) in conditions {
            let (x, term) = held(conjunct).expect("one of them");
            let stands = match &term {
                TermPattern::Variable(v) if !bound.contains(v) => first.get(&term).cloned(),
                _ => Some(term.clone()),
            };
            match stands.filter(|_| bound.contains(x)) {
                Some(stands) => drop(names.insert(x.clone(), stands)),
                None => {
                    others.push(conjunct.clone());
                    if bound.contains(x) {
                        first.insert(term, TermPattern::from(x.clone()));
                    }
                }
            }
        }
        write(inner, &names);
        let mut settled = crate::native::one_filter(std::mem::take(&mut **inner), others);
        for (x, term) in names {
            let mut value: Expression = match &term {
                TermPattern::NamedNode(n) => n.clone().into(),
                TermPattern::Variable(v) => v.clone().into(),
                _ => unreachable!("held to a name or an IRI"),
            };
            if let Some(made) = made {
                // The solution may have the node under another of its names in the graphs read. Under its
                // own it always is one, also where no statement there has it as subject or object.
                let same = || Path::NamedNode(NamedNode::new_unchecked(SAME_AS));
                let either = Path::Alternative(vec![same(), Path::Reverse(Box::new(same()))]);
                let name = made();
                let names = GraphPattern::Path {
                    subject: name.clone().into(),
                    path: Path::ZeroOrOne(Box::new(either)),
                    object: term,
                };
                settled = GraphPattern::LeftJoin {
                    left: Box::new(settled),
                    right: Box::new(names),
                    expression: None,
                };
                value = Expression::Coalesce(vec![name.into(), value]);
            }
            settled = settled.extend(x, value);
        }
        *pattern = settled;
    }
    // A name that a subquery doesn't hand out is its own.
    let mut bound = bound.clone();
    if let GraphPattern::Project { variables, .. } = pattern {
        bound.retain(|v| variables.contains(v));
    }
    (pattern.children_mut().into_iter()).for_each(|child| settle(child, &bound, made));
}

/// Writes the term for each of `names` in the triples of `pattern`.
fn write(pattern: &mut GraphPattern, names: &BTreeMap<Variable, TermPattern>) {
    if let GraphPattern::Bgp { patterns } = pattern {
        for end in (patterns.iter_mut()).flat_map(|t| [&mut t.subject, &mut t.object]) {
            if let TermPattern::Variable(v) = &*end
                && let Some(term) = names.get(v)
            {
                *end = term.clone();
            }
        }
    }
    for child in pattern.children_mut() {
        if let NodeMut::Pattern(pattern) = child {
            write(pattern, names);
        }
    }
}

/// Takes the mark out of a step's text, which leaves with the plan.
pub(in crate::native) fn unmark(text: &mut String) {
    *text = text.replace(&format!("{} || ", mark()), "");
}

/// Conditions with the names each reads, and others.
type Apart<'a> = (Vec<(&'a Expression, Vec<Variable>)>, Vec<&'a Expression>);

/// The conjuncts of `expression` that hold two names together ([`hold`]), and the others.
pub(in crate::native) fn held_apart(expression: &Expression) -> Apart<'_> {
    let (mut conjuncts, mut names) = (Vec::new(), Vec::new());
    crate::native::pushdown::conjuncts_of(expression, &mut conjuncts);
    conjuncts.retain(|conjunct| {
        let held = held(conjunct).is_some();
        if held {
            names.push((*conjunct, expression_variables(conjunct)));
        }
        !held
    });
    (names, conjuncts)
}

/// Writes one name for each two that `filters` hold together in `triples`, the searches' lookups among them,
/// which bind both; those conditions are done. Each name that is gone, with its term. One that is a column of
/// `tables` already, or that stands as a predicate, stays.
pub(super) fn one_name(
    triples: &mut [TriplePattern],
    tables: &[Solutions],
    filters: &mut Vec<(&Expression, Vec<Variable>)>,
) -> Vec<(Variable, TermPattern)> {
    if filters.is_empty() {
        return Vec::new();
    }
    let given = tables.iter().flat_map(|rows| rows.vars.iter().cloned());
    let mut stays: HashSet<TermPattern> = given.map(Into::into).collect();
    // The lists are read: a blank node left is the variable it stands for, as a scan has it.
    let name = |term: &TermPattern| match term {
        TermPattern::BlankNode(b) => internal::blank_variable(b).into(),
        term => term.clone(),
    };
    let mut bound = HashSet::new();
    for triple in triples.iter() {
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
    for end in (triples.iter_mut()).flat_map(|t| [&mut t.subject, &mut t.object]) {
        if let Some(term) = names.get(&name(end)) {
            *end = term.clone();
        }
    }
    gone
}
