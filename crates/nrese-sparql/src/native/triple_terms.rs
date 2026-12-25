//! SPARQL 1.2 triple-term patterns with variables, as plain algebra (step 6 of the
//! migration plan).
//!
//! RDF 1.2 allows a triple term only as an object, so the scan of the triple pattern it
//! stands in always binds it. A triple term pattern with variables (or blank nodes) inside
//! becomes a fresh variable in that scan, and either:
//!
//! - **composed**, where the basic graph pattern binds every variable of it elsewhere (an
//!   edge `?a :knows ?b` beside its reifier's `?r rdf:reifies <<( ?a :knows ?b )>>`): one
//!   condition `sameTerm(?t, TRIPLE(?a, :knows, ?b))`. The joins use it both ways
//!   (`triple_joins`): from bound parts to the triple term by one hash probe, then the
//!   reifier by the index; or from the triple term to its parts, read from its key. A hop
//!   costs a few probes per edge, not a scan of every reifier;
//! - **taken apart** otherwise, with `SUBJECT`, `PREDICATE` and `OBJECT`: a `BIND` where a
//!   variable is first bound, a `FILTER(sameTerm(…))` where it is bound already, and
//!   `isTRIPLE` on the fresh variable. Nested triple term patterns get fresh variables of
//!   their own the same way.
//!
//! The conditions that read only what the pattern binds itself go into it, so the joins
//! apply them as soon as their variables are bound; the others follow the `BIND`s. They
//! are evaluated on ids, nothing decoded (`fast`). Every operator and optimisation of the
//! executor then applies unchanged; ground triple terms stay constants (dictionary
//! lookups).

use std::collections::HashSet;

use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{Expression, Function, GraphPattern, OrderExpression};
use nrese_sparql_syntax::internal::{self, blank_variable};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::Node;

/// Whether a triple term pattern holds no variable and no blank node.
pub(super) fn ground(t: &TriplePattern) -> bool {
    let part = |p: &TermPattern| match p {
        TermPattern::NamedNode(_) | TermPattern::Literal(_) => true,
        TermPattern::Triple(t) => ground(t),
        TermPattern::Variable(_) | TermPattern::BlankNode(_) => false,
    };
    part(&t.subject) && matches!(t.predicate, NamedNodePattern::NamedNode(_)) && part(&t.object)
}

fn open(term: &TermPattern) -> bool {
    matches!(term, TermPattern::Triple(t) if !ground(t))
}

/// Whether `pattern` (its expressions' `EXISTS` included) has a triple term pattern with
/// variables in a basic graph pattern.
pub(super) fn has_open(pattern: &GraphPattern) -> bool {
    pattern.find(&mut open_bgp)
}

/// Whether `node` is a basic graph pattern with an open triple term pattern.
fn open_bgp(node: Node<'_>) -> bool {
    matches!(node, Node::Pattern(GraphPattern::Bgp { patterns })
        if patterns.iter().any(|t| open(&t.subject) || open(&t.object)))
}

/// `pattern` with every open triple term pattern rewritten (see the module's notes).
pub(super) fn rewrite(pattern: &GraphPattern) -> GraphPattern {
    Rewriter { next: 0 }.pattern(pattern)
}

/// The kind of the variables the rewrite makes.
const KIND: &str = "triple-term";

/// Whether `sameTerm(a, b)` is a condition of the rewrite's: one side is a variable it made.
/// Its `TRIPLE(…)` matches stored terms and builds nothing the request asked for, so one past
/// the ceiling matches no stored term and refuses nothing. (Its other conditions compose
/// only the query's own constants, which the parser's nesting limit bounds.)
pub(super) fn matches(a: &Expression, b: &Expression) -> bool {
    [a, b].into_iter().any(|side| {
        matches!(side, Expression::Variable(v)
            if internal::is_variable(v) && v.as_str().split(' ').next() == Some(KIND))
    })
}

struct Rewriter {
    next: usize,
}

impl Rewriter {
    fn fresh(&mut self) -> Variable {
        let v = internal::variable(KIND, self.next);
        self.next += 1;
        v
    }

    fn pattern(&mut self, pattern: &GraphPattern) -> GraphPattern {
        let b = |r: &mut Self, p: &GraphPattern| Box::new(r.pattern(p));
        match pattern {
            GraphPattern::Bgp { patterns } => self.bgp(patterns),
            GraphPattern::Path { .. } | GraphPattern::Values { .. } => pattern.clone(),
            GraphPattern::Join { inputs } => GraphPattern::Join {
                inputs: inputs.iter().map(|input| self.pattern(input)).collect(),
            },
            GraphPattern::Lateral { left, right } => GraphPattern::Lateral {
                left: b(self, left),
                right: b(self, right),
            },
            GraphPattern::Union { inputs } => GraphPattern::Union {
                inputs: inputs.iter().map(|input| self.pattern(input)).collect(),
            },
            GraphPattern::Minus { left, right } => GraphPattern::Minus {
                left: b(self, left),
                right: b(self, right),
            },
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => GraphPattern::LeftJoin {
                left: b(self, left),
                right: b(self, right),
                expression: expression.as_ref().map(|e| self.expression(e)),
            },
            GraphPattern::Filter { expr, inner } => GraphPattern::Filter {
                expr: self.expression(expr),
                inner: b(self, inner),
            },
            GraphPattern::Extend { inner, bindings } => GraphPattern::Extend {
                inner: b(self, inner),
                bindings: bindings
                    .iter()
                    .map(|(variable, expression)| (variable.clone(), self.expression(expression)))
                    .collect(),
            },
            GraphPattern::Graph { name, inner } => GraphPattern::Graph {
                name: name.clone(),
                inner: b(self, inner),
            },
            GraphPattern::Service {
                name,
                inner,
                silent,
            } => GraphPattern::Service {
                name: name.clone(),
                inner: b(self, inner),
                silent: *silent,
            },
            GraphPattern::OrderBy { inner, expression } => GraphPattern::OrderBy {
                inner: b(self, inner),
                expression: expression
                    .iter()
                    .map(|key| match key {
                        OrderExpression::Asc(e) => OrderExpression::Asc(self.expression(e)),
                        OrderExpression::Desc(e) => OrderExpression::Desc(self.expression(e)),
                    })
                    .collect(),
            },
            GraphPattern::Project { inner, variables } => GraphPattern::Project {
                inner: b(self, inner),
                variables: variables.clone(),
            },
            GraphPattern::Distinct { inner } => GraphPattern::Distinct {
                inner: b(self, inner),
            },
            GraphPattern::Reduced { inner } => GraphPattern::Reduced {
                inner: b(self, inner),
            },
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => GraphPattern::Slice {
                inner: b(self, inner),
                start: *start,
                length: *length,
            },
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => GraphPattern::Group {
                inner: b(self, inner),
                variables: variables.clone(),
                aggregates: aggregates.clone(),
            },
        }
    }

    /// `EXISTS` patterns inside an expression, rewritten.
    fn expression(&mut self, expression: &Expression) -> Expression {
        if !expression.find(&mut open_bgp) {
            return expression.clone();
        }
        let e = |r: &mut Self, x: &Expression| Box::new(r.expression(x));
        let list = |r: &mut Self, l: &[Expression]| l.iter().map(|x| r.expression(x)).collect();
        match expression {
            Expression::Exists(p) => Expression::Exists(Box::new(self.pattern(p))),
            Expression::Or(a, b) => Expression::Or(e(self, a), e(self, b)),
            Expression::And(a, b) => Expression::And(e(self, a), e(self, b)),
            Expression::Equal(a, b) => Expression::Equal(e(self, a), e(self, b)),
            Expression::SameTerm(a, b) => Expression::SameTerm(e(self, a), e(self, b)),
            Expression::Greater(a, b) => Expression::Greater(e(self, a), e(self, b)),
            Expression::GreaterOrEqual(a, b) => Expression::GreaterOrEqual(e(self, a), e(self, b)),
            Expression::Less(a, b) => Expression::Less(e(self, a), e(self, b)),
            Expression::LessOrEqual(a, b) => Expression::LessOrEqual(e(self, a), e(self, b)),
            Expression::Add(a, b) => Expression::Add(e(self, a), e(self, b)),
            Expression::Subtract(a, b) => Expression::Subtract(e(self, a), e(self, b)),
            Expression::Multiply(a, b) => Expression::Multiply(e(self, a), e(self, b)),
            Expression::Divide(a, b) => Expression::Divide(e(self, a), e(self, b)),
            Expression::UnaryPlus(a) => Expression::UnaryPlus(e(self, a)),
            Expression::UnaryMinus(a) => Expression::UnaryMinus(e(self, a)),
            Expression::Not(a) => Expression::Not(e(self, a)),
            Expression::In(a, l) => Expression::In(e(self, a), list(self, l)),
            Expression::If(a, b, c) => Expression::If(e(self, a), e(self, b), e(self, c)),
            Expression::Coalesce(l) => Expression::Coalesce(list(self, l)),
            Expression::FunctionCall(f, l) => Expression::FunctionCall(f.clone(), list(self, l)),
            other => other.clone(),
        }
    }

    /// A basic graph pattern: open triple terms replaced by fresh variables, then the
    /// `BIND`s of their parts' first occurrences, then one filter on the rest.
    fn bgp(&mut self, patterns: &[TriplePattern]) -> GraphPattern {
        if !patterns.iter().any(|t| open(&t.subject) || open(&t.object)) {
            return GraphPattern::Bgp {
                patterns: patterns.to_vec(),
            };
        }
        // What the plain positions of the pattern bind.
        let mut bound: HashSet<Variable> = HashSet::new();
        for t in patterns {
            for term in [&t.subject, &t.object] {
                match term {
                    TermPattern::Variable(v) => {
                        bound.insert(v.clone());
                    }
                    TermPattern::BlankNode(b) => {
                        bound.insert(blank_variable(b));
                    }
                    _ => {}
                }
            }
            if let NamedNodePattern::Variable(v) = &t.predicate {
                bound.insert(v.clone());
            }
        }
        let plain = bound.clone();
        let mut parts = Parts {
            bound,
            extends: Vec::new(),
            filters: Vec::new(),
        };
        let mut rewritten = Vec::with_capacity(patterns.len());
        for t in patterns {
            let mut lift = |r: &mut Self, term: &TermPattern| -> TermPattern {
                match term {
                    TermPattern::Triple(inner) if !ground(inner) => {
                        let v = r.fresh();
                        parts.bound.insert(v.clone());
                        if within(inner, &plain) {
                            parts.same(v.clone().into(), composed(inner));
                        } else {
                            r.take_apart(&v, inner, &mut parts);
                        }
                        v.into()
                    }
                    other => other.clone(),
                }
            };
            let subject = lift(self, &t.subject);
            let object = lift(self, &t.object);
            rewritten.push(TriplePattern {
                subject,
                predicate: t.predicate.clone(),
                object,
            });
        }
        let mut pattern = GraphPattern::Bgp {
            patterns: rewritten,
        };
        // The conditions on what the pattern binds itself inside it, the others after the
        // parts' `BIND`s: one `Extend` and two balanced conjunctions, however many parts
        // (ADR-0012).
        let extended: HashSet<&Variable> = parts.extends.iter().map(|(v, _)| v).collect();
        let (late, early): (Vec<Expression>, Vec<Expression>) =
            parts.filters.into_iter().partition(|condition| {
                super::expression_variables(condition)
                    .iter()
                    .any(|v| extended.contains(v))
            });
        let filtered =
            |pattern: GraphPattern, conditions: Vec<Expression>| match Expression::balanced(
                conditions,
                Expression::And,
            ) {
                Some(expr) => GraphPattern::Filter {
                    expr,
                    inner: Box::new(pattern),
                },
                None => pattern,
            };
        pattern = filtered(pattern, early);
        for (variable, expression) in parts.extends {
            pattern = pattern.extend(variable, expression);
        }
        filtered(pattern, late)
    }

    /// The conditions that make the term bound to `whole` match `pattern`.
    fn take_apart(&mut self, whole: &Variable, pattern: &TriplePattern, parts: &mut Parts) {
        let call = |f: Function| Expression::FunctionCall(f, vec![whole.clone().into()]);
        parts.filters.push(Expression::FunctionCall(
            Function::IsTriple,
            vec![whole.clone().into()],
        ));
        let predicate = match &pattern.predicate {
            NamedNodePattern::NamedNode(n) => TermPattern::NamedNode(n.clone()),
            NamedNodePattern::Variable(v) => TermPattern::Variable(v.clone()),
        };
        for (function, part) in [
            (Function::Subject, &pattern.subject),
            (Function::Predicate, &predicate),
            (Function::Object, &pattern.object),
        ] {
            let value = call(function);
            match part {
                TermPattern::Variable(v) => parts.bind(v.clone(), value),
                TermPattern::BlankNode(b) => parts.bind(blank_variable(b), value),
                TermPattern::NamedNode(n) => parts.same(value, n.clone().into()),
                TermPattern::Literal(l) => parts.same(value, l.clone().into()),
                TermPattern::Triple(inner) if ground(inner) => {
                    parts.same(value, composed(inner));
                }
                TermPattern::Triple(inner) => {
                    let v = self.fresh();
                    parts.bind(v.clone(), value);
                    self.take_apart(&v, inner, parts);
                }
            }
        }
    }
}

/// The `BIND`s and filters a basic graph pattern's triple terms add.
struct Parts {
    bound: HashSet<Variable>,
    extends: Vec<(Variable, Expression)>,
    filters: Vec<Expression>,
}

impl Parts {
    /// `variable` must equal `value`: bound here if nothing binds it yet, else compared.
    fn bind(&mut self, variable: Variable, value: Expression) {
        if self.bound.insert(variable.clone()) {
            self.extends.push((variable, value));
        } else {
            self.same(value, variable.into());
        }
    }

    fn same(&mut self, a: Expression, b: Expression) {
        self.filters
            .push(Expression::SameTerm(Box::new(a), Box::new(b)));
    }
}

/// Whether every variable and blank node of `t` is among `bound`.
fn within(t: &TriplePattern, bound: &HashSet<Variable>) -> bool {
    let part = |p: &TermPattern| match p {
        TermPattern::Variable(v) => bound.contains(v),
        TermPattern::BlankNode(b) => bound.contains(&blank_variable(b)),
        TermPattern::NamedNode(_) | TermPattern::Literal(_) => true,
        TermPattern::Triple(t) => within(t, bound),
    };
    let predicate = match &t.predicate {
        NamedNodePattern::Variable(v) => bound.contains(v),
        NamedNodePattern::NamedNode(_) => true,
    };
    part(&t.subject) && predicate && part(&t.object)
}

/// A triple term pattern as an expression: `TRIPLE(s, p, o)` of its parts, nested ones
/// composed the same way.
fn composed(t: &TriplePattern) -> Expression {
    let part = |p: &TermPattern| -> Expression {
        match p {
            TermPattern::NamedNode(n) => n.clone().into(),
            TermPattern::Literal(l) => l.clone().into(),
            TermPattern::Triple(t) => composed(t),
            TermPattern::Variable(v) => v.clone().into(),
            TermPattern::BlankNode(b) => blank_variable(b).into(),
        }
    };
    let predicate: Expression = match &t.predicate {
        NamedNodePattern::NamedNode(n) => n.clone().into(),
        NamedNodePattern::Variable(v) => v.clone().into(),
    };
    Expression::FunctionCall(
        Function::Triple,
        vec![part(&t.subject), predicate, part(&t.object)],
    )
}

#[cfg(test)]
mod tests {
    use nrese_sparql_syntax::{Query, SparqlParser};

    /// The parts of thousands of triple terms in one basic graph pattern are one `Extend`
    /// and a balanced conjunction, not a chain as long as the pattern (ADR-0012).
    #[test]
    fn the_rewrite_of_a_long_pattern_stays_shallow() {
        let triples: String = (0..5_000)
            .map(|i| format!("?s <http://e/p> <<( ?a{i} <http://e/q> ?o )>> . "))
            .collect();
        let text = format!("SELECT * WHERE {{ ?s <http://e/r> ?o . {triples} }}");
        let Query::Select { pattern, .. } = SparqlParser::new().parse_query(&text).unwrap() else {
            unreachable!("a SELECT")
        };
        let rewritten = super::rewrite(&pattern);
        assert!(rewritten.depth() < 24, "{} deep", rewritten.depth());
    }
}
