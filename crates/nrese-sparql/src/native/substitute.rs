//! `EXISTS` by substitution (SPARQL 1.1 §18.6): the pattern with an outer solution's
//! values put in for its variables, evaluated once per distinct outer key.
//!
//! [`super::exists`] evaluates most `EXISTS` patterns once and joins their solutions to the
//! outer ones. That gives the substitution's answer unless an outer variable is read
//! somewhere the pattern doesn't bind it first (a filter inside an OPTIONAL, a BIND, a
//! subquery): [`super::exists::correlation_safe`]. Those patterns come here.
//!
//! A value is put in as a constant. SPARQL has no syntax for a particular blank node, so a
//! blank node is put in as a made constant ([`internal::blank_constant`] of its label),
//! which the evaluation context reads as the node itself: in patterns
//! ([`Context::lookup_const`]) and in expressions ([`super::expr::Evaluator`]'s aliases).
//! Triple terms use the same typed alias route, under [`internal::class_constant`] of
//! their stored or computed id. No IRI is spelt like one.

use std::collections::HashMap;

use nrese_rdf::{NamedNode, Term, Variable};
use nrese_sparql_syntax::algebra::{
    AggregateExpression, Expression, Function, GraphPattern, OrderExpression,
};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{GroundTerm, NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::Node;

use super::{Context, NativeResult};

/// An outer solution's values, as constants to put in.
pub(super) struct Values<'a> {
    terms: &'a HashMap<Variable, Term>,
    triples: HashMap<Variable, NamedNode>,
    /// What a variable puts in a triple's predicate where that is not its value
    /// ([`super::canonical::Names::values`]).
    predicates: Option<&'a HashMap<Variable, NamedNode>>,
    /// Whether the pattern is a SERVICE's, sent as text.
    sent: bool,
}

impl<'a> Values<'a> {
    /// Triple terms have no expression constant in the algebra. Register their typed
    /// value under an existing made constant, using the context's charged computed ids
    /// when the triple is not stored. The same alias works in patterns and expressions.
    pub(super) fn new(ctx: &Context<'_>, terms: &'a HashMap<Variable, Term>) -> NativeResult<Self> {
        let mut triples = HashMap::new();
        for (variable, term) in terms {
            if matches!(term, Term::Triple(_)) {
                let id = ctx.id(term)?;
                let name = internal::class_constant(id);
                ctx.register_alias(name.as_str(), id);
                triples.insert(variable.clone(), name);
            }
        }
        Ok(Self {
            terms,
            triples,
            predicates: None,
            sent: false,
        })
    }

    /// These values, a variable in a triple's predicate put in as `predicates` gives it
    /// where it gives one.
    pub(super) fn with_predicates(self, predicates: &'a HashMap<Variable, NamedNode>) -> Self {
        Self {
            predicates: Some(predicates),
            ..self
        }
    }

    fn constant(&self, variable: &Variable) -> Option<Constant> {
        Some(match self.terms.get(variable)? {
            Term::NamedNode(n) => Constant::Iri(n.clone()),
            Term::Literal(l) => Constant::Literal(l.clone()),
            Term::BlankNode(b) => Constant::Iri(internal::blank_constant(b.as_str())),
            Term::Triple(_) => Constant::Iri(self.triples.get(variable)?.clone()),
        })
    }

    fn term_pattern(&self, term: &TermPattern) -> TermPattern {
        match term {
            TermPattern::Variable(v) => match self.constant(v) {
                Some(Constant::Iri(n)) => TermPattern::NamedNode(n),
                Some(Constant::Literal(l)) => TermPattern::Literal(l),
                None => term.clone(),
            },
            other => other.clone(),
        }
    }

    fn named_node_pattern(&self, name: &NamedNodePattern) -> NamedNodePattern {
        match name {
            NamedNodePattern::Variable(v) => match self.constant(v) {
                Some(Constant::Iri(n)) => NamedNodePattern::NamedNode(n),
                // A literal where only an IRI may stand: a node no data has.
                Some(Constant::Literal(_)) => NamedNodePattern::NamedNode(internal::no_term()),
                None => name.clone(),
            },
            other => other.clone(),
        }
    }

    fn triple(&self, triple: &TriplePattern) -> TriplePattern {
        TriplePattern {
            subject: self.term_pattern(&triple.subject),
            predicate: match &triple.predicate {
                NamedNodePattern::Variable(v)
                    if let Some(n) = self.predicates.and_then(|p| p.get(v)) =>
                {
                    NamedNodePattern::NamedNode(n.clone())
                }
                predicate => self.named_node_pattern(predicate),
            },
            object: self.term_pattern(&triple.object),
        }
    }

    fn expression<const PRE_BOUND: bool>(&self, expression: &Expression) -> Expression {
        let e = |x: &Expression| Box::new(self.expression::<PRE_BOUND>(x));
        match expression {
            Expression::Variable(v) => match self.constant(v) {
                Some(Constant::Iri(n)) => Expression::NamedNode(n),
                Some(Constant::Literal(l)) => Expression::Literal(l),
                None => expression.clone(),
            },
            Expression::Bound(v) if self.terms.contains_key(v) => {
                Expression::Literal(nrese_rdf::Literal::from(true))
            }
            Expression::NamedNode(_) | Expression::Literal(_) | Expression::Bound(_) => {
                expression.clone()
            }
            Expression::Or(a, b) => Expression::Or(e(a), e(b)),
            Expression::And(a, b) => Expression::And(e(a), e(b)),
            Expression::Equal(a, b) => Expression::Equal(e(a), e(b)),
            Expression::SameTerm(a, b) => Expression::SameTerm(e(a), e(b)),
            Expression::Greater(a, b) => Expression::Greater(e(a), e(b)),
            Expression::GreaterOrEqual(a, b) => Expression::GreaterOrEqual(e(a), e(b)),
            Expression::Less(a, b) => Expression::Less(e(a), e(b)),
            Expression::LessOrEqual(a, b) => Expression::LessOrEqual(e(a), e(b)),
            Expression::Add(a, b) => Expression::Add(e(a), e(b)),
            Expression::Subtract(a, b) => Expression::Subtract(e(a), e(b)),
            Expression::Multiply(a, b) => Expression::Multiply(e(a), e(b)),
            Expression::Divide(a, b) => Expression::Divide(e(a), e(b)),
            Expression::UnaryPlus(a) => Expression::UnaryPlus(e(a)),
            Expression::UnaryMinus(a) => Expression::UnaryMinus(e(a)),
            Expression::Not(a) => Expression::Not(e(a)),
            Expression::In(a, list) => Expression::In(
                e(a),
                list.iter()
                    .map(|x| self.expression::<PRE_BOUND>(x))
                    .collect(),
            ),
            Expression::If(a, b, c) => Expression::If(e(a), e(b), e(c)),
            Expression::Coalesce(list) => Expression::Coalesce(
                list.iter()
                    .map(|x| self.expression::<PRE_BOUND>(x))
                    .collect(),
            ),
            Expression::FunctionCall(function, args) => Expression::FunctionCall(
                function.clone(),
                args.iter()
                    .map(|x| self.expression::<PRE_BOUND>(x))
                    .collect(),
            ),
            Expression::Exists(pattern) => {
                Expression::Exists(Box::new(self.pattern_with::<PRE_BOUND>(pattern)))
            }
        }
    }

    /// SHACL pre-binding applies throughout the query, including subqueries whose
    /// projections leave the pre-bound variables out. Projections stop listing them.
    pub(super) fn top(&self, pattern: &GraphPattern) -> GraphPattern {
        self.pattern_with::<true>(pattern)
    }

    /// `pattern` with the values put in.
    pub(super) fn pattern(&self, pattern: &GraphPattern) -> GraphPattern {
        self.pattern_with::<false>(pattern)
    }

    // The caller selects the projection rule once, outside the recursive traversal.
    fn pattern_with<const PRE_BOUND: bool>(&self, pattern: &GraphPattern) -> GraphPattern {
        let p = |x: &GraphPattern| Box::new(self.pattern_with::<PRE_BOUND>(x));
        let kept = |variables: &[Variable]| -> Vec<Variable> {
            variables
                .iter()
                .filter(|v| !self.terms.contains_key(*v))
                .cloned()
                .collect()
        };
        match pattern {
            GraphPattern::Bgp { patterns } => GraphPattern::Bgp {
                patterns: patterns.iter().map(|t| self.triple(t)).collect(),
            },
            GraphPattern::Path {
                subject,
                path,
                object,
            } => GraphPattern::Path {
                subject: self.term_pattern(subject),
                path: path.clone(),
                object: self.term_pattern(object),
            },
            GraphPattern::Lateral { left, right } => GraphPattern::Lateral {
                left: p(left),
                right: p(right),
            },
            GraphPattern::Join { inputs } => GraphPattern::Join {
                inputs: inputs.iter().map(|input| *p(input)).collect(),
            },
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => GraphPattern::LeftJoin {
                left: p(left),
                right: p(right),
                expression: expression.as_ref().map(|x| self.expression::<PRE_BOUND>(x)),
            },
            GraphPattern::Filter { expr, inner } => GraphPattern::Filter {
                expr: self.expression::<PRE_BOUND>(expr),
                inner: p(inner),
            },
            GraphPattern::Union { inputs } => GraphPattern::Union {
                inputs: inputs.iter().map(|input| *p(input)).collect(),
            },
            GraphPattern::Graph { name, inner } => GraphPattern::Graph {
                name: self.named_node_pattern(name),
                inner: p(inner),
            },
            // Binding a variable the outer solution binds: the value must be the same. A run of
            // BINDs that labels a blank node compares it itself ([`compares`]): split there, it
            // would be two solutions to `BNODE(label)`, with a node each.
            GraphPattern::Extend { inner, bindings } => {
                // Asked only where a value is put in: a LATERAL comes here for each of its rows.
                let labelled = || !self.sent && bindings.iter().any(|(_, e)| e.find(&mut labels));
                bindings
                    .iter()
                    .fold(*p(inner), |extended, (variable, expression)| {
                        let expression = self.expression::<PRE_BOUND>(expression);
                        match self.constant(variable) {
                            Some(constant) if labelled() => extended.extend(
                                internal::variable("put", variable.as_str()),
                                Expression::SameTerm(
                                    Box::new(expression),
                                    Box::new(constant.expression()),
                                ),
                            ),
                            Some(constant) => GraphPattern::Filter {
                                expr: Expression::SameTerm(
                                    Box::new(expression),
                                    Box::new(constant.expression()),
                                ),
                                inner: Box::new(extended),
                            },
                            None => extended.extend(variable.clone(), expression),
                        }
                    })
            }
            GraphPattern::Minus { left, right } => GraphPattern::Minus {
                left: p(left),
                right: p(right),
            },
            // The rows that agree with the outer values, without their columns.
            GraphPattern::Values {
                variables,
                bindings,
            } => {
                let put: Vec<(usize, &Term)> = variables
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| self.terms.get(v).map(|term| (i, term)))
                    .collect();
                let agrees = |row: &[Option<GroundTerm>]| {
                    put.iter().all(|(i, term)| match (&row[*i], *term) {
                        (None, _) => true,
                        (Some(GroundTerm::NamedNode(n)), Term::NamedNode(m)) => n == m,
                        (Some(GroundTerm::Literal(l)), Term::Literal(m)) => l == m,
                        (Some(value @ GroundTerm::Triple(_)), Term::Triple(_)) => {
                            Term::from(value.clone()) == **term
                        }
                        _ => false,
                    })
                };
                GraphPattern::Values {
                    variables: kept(variables),
                    bindings: bindings
                        .iter()
                        .filter(|row| agrees(row))
                        .map(|row| {
                            row.iter()
                                .enumerate()
                                .filter(|(i, _)| !put.iter().any(|(j, _)| j == i))
                                .map(|(_, value)| value.clone())
                                .collect()
                        })
                        .collect(),
                }
            }
            GraphPattern::OrderBy { inner, expression } => GraphPattern::OrderBy {
                inner: p(inner),
                expression: expression
                    .iter()
                    .map(|o| match o {
                        OrderExpression::Asc(x) => {
                            OrderExpression::Asc(self.expression::<PRE_BOUND>(x))
                        }
                        OrderExpression::Desc(x) => {
                            OrderExpression::Desc(self.expression::<PRE_BOUND>(x))
                        }
                    })
                    .collect(),
            },
            // Correlation sees only projected variables; pre-binding crosses projections.
            GraphPattern::Project { inner, variables } => {
                let inner = if PRE_BOUND {
                    p(inner)
                } else {
                    let visible: HashMap<Variable, Term> = self
                        .terms
                        .iter()
                        .filter(|(v, _)| variables.contains(v))
                        .map(|(v, t)| (v.clone(), t.clone()))
                        .collect();
                    Box::new(
                        Values {
                            terms: &visible,
                            triples: self.triples.clone(),
                            predicates: self.predicates,
                            sent: self.sent,
                        }
                        .pattern(inner),
                    )
                };
                GraphPattern::Project {
                    inner,
                    variables: kept(variables),
                }
            }
            GraphPattern::Distinct { inner } => GraphPattern::Distinct { inner: p(inner) },
            GraphPattern::Reduced { inner } => GraphPattern::Reduced { inner: p(inner) },
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => GraphPattern::Slice {
                inner: p(inner),
                start: *start,
                length: *length,
            },
            // A group key put in stays a key, bound to its value before the grouping: over
            // no rows, GROUP BY with keys gives no group (no row), unlike without keys.
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => GraphPattern::Group {
                inner: Box::new(variables.iter().fold(
                    self.pattern_with::<PRE_BOUND>(inner),
                    |grouped, v| match self.constant(v) {
                        Some(constant) => grouped.extend(v.clone(), constant.expression()),
                        None => grouped,
                    },
                )),
                variables: variables.clone(),
                aggregates: aggregates
                    .iter()
                    .map(|(v, a)| {
                        let a = match a {
                            AggregateExpression::CountSolutions { distinct } => {
                                AggregateExpression::CountSolutions {
                                    distinct: *distinct,
                                }
                            }
                            AggregateExpression::FunctionCall {
                                name,
                                expr,
                                distinct,
                            } => AggregateExpression::FunctionCall {
                                name: name.clone(),
                                expr: self.expression::<PRE_BOUND>(expr),
                                distinct: *distinct,
                            },
                        };
                        (v.clone(), a)
                    })
                    .collect(),
            },
            GraphPattern::Service {
                name,
                inner,
                silent,
            } => GraphPattern::Service {
                name: self.named_node_pattern(name),
                inner: Box::new(
                    Values {
                        triples: self.triples.clone(),
                        sent: true,
                        ..*self
                    }
                    .pattern_with::<PRE_BOUND>(inner),
                ),
                silent: *silent,
            },
        }
    }
}

/// Whether `variable` is made to say, for its run's rows, whether a value put in fits: at the run's
/// end the rows where it doesn't go, and it goes too ([`Context::extend_all`]). No list of a
/// pattern's names has it (`bound_variables`, `mentioned`): two runs may each make one of its name.
pub(super) fn compares(variable: &Variable) -> bool {
    variable.as_str().starts_with("put ")
}

/// Whether `node` is a call of `BNODE(label)`.
fn labels(node: Node<'_>) -> bool {
    matches!(node, Node::Expression(Expression::FunctionCall(Function::BNode, args)) if !args.is_empty())
}

enum Constant {
    Iri(NamedNode),
    Literal(nrese_rdf::Literal),
}

impl Constant {
    fn expression(self) -> Expression {
        match self {
            Constant::Iri(n) => Expression::NamedNode(n),
            Constant::Literal(l) => Expression::Literal(l),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nrese_sparql_syntax::SparqlParser;

    #[test]
    fn values_go_in_everywhere_a_variable_is_read() {
        let query = SparqlParser::new()
            .parse_query(
                "SELECT * WHERE { ?x <http://e/p> ?y OPTIONAL { ?y <http://e/q> ?z FILTER(?z > ?o) } BIND(?o AS ?w) VALUES ?o { 1 2 } }",
            )
            .unwrap();
        let nrese_sparql_syntax::Query::Select { pattern, .. } = query else {
            panic!()
        };
        let terms = HashMap::from([
            (
                Variable::new_unchecked("o"),
                Term::from(nrese_rdf::Literal::from(1)),
            ),
            (
                Variable::new_unchecked("x"),
                Term::from(nrese_rdf::BlankNode::new_unchecked("b7")),
            ),
        ]);
        let text = Values {
            terms: &terms,
            triples: HashMap::new(),
            predicates: None,
            sent: false,
        }
        .pattern(&pattern)
        .to_string();
        assert!(!text.contains("?o"), "{text}");
        assert!(
            text.contains(&format!("<{}>", internal::blank_constant("b7").as_str())),
            "{text}"
        );
        // VALUES keeps the agreeing row and drops the column.
        assert!(!text.contains(" 2 "), "{text}");
    }
}
