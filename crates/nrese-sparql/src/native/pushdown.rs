//! Filter pushdown: every `FILTER` conjunct moves to the smallest sub-pattern that binds
//! all its variables in every solution, so rows are dropped before they are joined.
//!
//! The parser leaves a group's filters on top of the group: in
//! `{ ?a :p ?b . ?b :q ?c OPTIONAL { ?c :r ?d } FILTER(?a = :x) }` the filter runs after
//! the join and the OPTIONAL. Evaluated as written, a selective filter doesn't keep the
//! intermediate results small; on data where they are large (materialised `owl:sameAs`,
//! for one), that is the difference between milliseconds and running out of memory.
//!
//! What moves where. A conjunct `c` with variables `V` (`FILTER(a && b)` is `FILTER(a)`
//! then `FILTER(b)`: an error in either drops the row):
//!
//! | Pattern | Rewritten as | If |
//! |---|---|---|
//! | `Join(L, R)` | `c` into `L`, into `R`, or both | `V` is certainly bound there |
//! | `LeftJoin(L, R)`, `Minus(L, R)` | `c` into `L` | `V` is certainly bound in `L` (always, for `Minus`) |
//! | `Union(L, R)` | `c` into both | always |
//! | `Filter`, `Distinct`, `Reduced`, `OrderBy` | below it | always |
//! | `Extend(P, ?v)`, `Graph(?v, P)` | below it | `?v` is not in `V` |
//! | `Project(P, vars)` | below it | `V` is within `vars` |
//!
//! From outside, no conjunct goes into a group whose vector search ranks its rows ([`ranks`]):
//! the search would rank fewer. It stays on top of what the search ranks, and the calls written
//! after the search are joined to the rows it leaves.
//!
//! "Certainly bound": bound in every solution ([`certain`]). A variable that may be
//! unbound (from an OPTIONAL, a `BIND` that can fail, one branch of a UNION) keeps its
//! filter above, where the solution is complete.
//!
//! The condition of an OPTIONAL (`OPTIONAL { P FILTER(c) }`) moves into `P` likewise when
//! `P` certainly binds its variables.
//!
//! What stays: conjuncts with `EXISTS` (it reads the whole solution), with `RAND`, `UUID`,
//! `STRUUID` or `BNODE` (evaluated per row: fewer rows, other draws), and without
//! variables.

use std::collections::HashSet;

use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{Expression, Function, GraphPattern};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern};
use nrese_sparql_syntax::visit::Node;

use super::{expression_variables, stopped};
use crate::CancellationToken;

/// Whether [`push_filters`] can change a pattern with this node in it: only a filter or an
/// OPTIONAL's condition moves; every other node is rebuilt as it was.
pub(super) fn changes_at(node: &GraphPattern) -> bool {
    matches!(
        node,
        GraphPattern::Filter { .. }
            | GraphPattern::LeftJoin {
                expression: Some(_),
                ..
            }
    )
}

/// What a filter's copies take, charged before they are made: `false` if refused. A copy is
/// made only for a second input that takes the same conjunct. A conjunct whose copies are
/// refused stays above, and the caller refuses the pattern.
pub(super) type Charge<'c> = &'c dyn Fn(usize) -> bool;

/// `pattern` with its filters pushed down, in every sub-pattern; their copies charged to
/// `charge`. Asks `stop`, the request's, at each conjunct.
pub(super) fn push_filters(
    pattern: GraphPattern,
    charge: Charge<'_>,
    stop: Option<&CancellationToken>,
) -> GraphPattern {
    let boxed = |pattern: Box<GraphPattern>| Box::new(push_filters(*pattern, charge, stop));
    match pattern {
        GraphPattern::Filter { expr, inner } => {
            let mut pattern = push_filters(*inner, charge, stop);
            let mut kept = Vec::new();
            for conjunct in conjuncts(expr) {
                if stopped(stop) {
                    break;
                }
                if !movable(&conjunct) {
                    kept.push(conjunct);
                    continue;
                }
                let variables = expression_variables(&conjunct);
                match sink(conjunct, &variables, pattern, charge, false) {
                    Ok(pushed) => pattern = pushed,
                    Err(back) => {
                        let (conjunct, unchanged) = *back;
                        kept.push(conjunct);
                        pattern = unchanged;
                    }
                }
            }
            match conjunction(kept) {
                Some(expr) => GraphPattern::Filter {
                    expr,
                    inner: Box::new(pattern),
                },
                None => pattern,
            }
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            let left = boxed(left);
            let mut right = push_filters(*right, charge, stop);
            let mut kept = Vec::new();
            for conjunct in expression.map(conjuncts).unwrap_or_default() {
                if stopped(stop) {
                    break;
                }
                let variables = expression_variables(&conjunct);
                if movable(&conjunct) && covers(&right, &variables) {
                    right = place(conjunct, &variables, right, charge);
                } else {
                    kept.push(conjunct);
                }
            }
            GraphPattern::LeftJoin {
                left,
                right: Box::new(right),
                expression: conjunction(kept),
            }
        }
        GraphPattern::Join { inputs } => GraphPattern::Join {
            inputs: inputs
                .into_iter()
                .map(|p| push_filters(p, charge, stop))
                .collect(),
        },
        GraphPattern::Union { inputs } => GraphPattern::Union {
            inputs: inputs
                .into_iter()
                .map(|p| push_filters(p, charge, stop))
                .collect(),
        },
        GraphPattern::Minus { left, right } => GraphPattern::Minus {
            left: boxed(left),
            right: boxed(right),
        },
        GraphPattern::Graph { name, inner } => GraphPattern::Graph {
            name,
            inner: boxed(inner),
        },
        GraphPattern::Extend { inner, bindings } => GraphPattern::Extend {
            inner: boxed(inner),
            bindings,
        },
        GraphPattern::OrderBy { inner, expression } => GraphPattern::OrderBy {
            inner: boxed(inner),
            expression,
        },
        GraphPattern::Project { inner, variables } => GraphPattern::Project {
            inner: boxed(inner),
            variables,
        },
        GraphPattern::Distinct { inner } => GraphPattern::Distinct {
            inner: boxed(inner),
        },
        GraphPattern::Reduced { inner } => GraphPattern::Reduced {
            inner: boxed(inner),
        },
        GraphPattern::Slice {
            inner,
            start,
            length,
        } => GraphPattern::Slice {
            inner: boxed(inner),
            start,
            length,
        },
        GraphPattern::Group {
            inner,
            variables,
            aggregates,
        } => GraphPattern::Group {
            inner: boxed(inner),
            variables,
            aggregates,
        },
        other => other,
    }
}

/// `conjunct` placed in `pattern`: as deep as it may go, else on top.
fn place(
    conjunct: Expression,
    variables: &[Variable],
    pattern: GraphPattern,
    charge: Charge<'_>,
) -> GraphPattern {
    sink(conjunct, variables, pattern, charge, false).unwrap_or_else(|back| on_top(back.0, back.1))
}

/// `conjunct` on top of `pattern`: in the filter there, if there is one. Balanced (ADR-0012):
/// thousands of conjuncts ending here, each added as `And(filter, conjunct)` or as a filter of
/// its own, made a chain as deep as they were many.
fn on_top(conjunct: Expression, pattern: GraphPattern) -> GraphPattern {
    let (mut all, inner) = match pattern {
        GraphPattern::Filter { expr, inner } => (conjuncts(expr), inner),
        inner => (Vec::new(), Box::new(inner)),
    };
    all.push(conjunct);
    GraphPattern::Filter {
        expr: conjunction(all).expect("a conjunct"),
        inner,
    }
}

/// [`place`] in a group of its own inside the one `conjunct` stands in: no deeper than on top of
/// what a vector search ranks, if one ranks the group's rows.
fn enter(
    conjunct: Expression,
    variables: &[Variable],
    group: GraphPattern,
    charge: Charge<'_>,
) -> GraphPattern {
    let ranked = ranks(&group);
    sink(conjunct, variables, group, charge, ranked).unwrap_or_else(|back| on_top(back.0, back.1))
}

/// Whether a vector search ranks the rows of `group`'s own patterns: one joined to them, or the
/// OPTIONAL of them. Braces alone make no group of their own; a subquery, a UNION or a GRAPH in
/// it is asked when it is entered.
pub(super) fn ranks(group: &GraphPattern) -> bool {
    match group {
        GraphPattern::Service { name, .. } => super::vectors::is_search(name),
        GraphPattern::Join { inputs } => inputs.iter().any(ranks),
        GraphPattern::LeftJoin { left, right, .. } => {
            ranks(left) || matches!(**right, GraphPattern::Service { .. }) && ranks(right)
        }
        GraphPattern::Filter { inner, .. }
        | GraphPattern::Extend { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Minus { left: inner, .. } => ranks(inner),
        _ => false,
    }
}

/// A conjunct and the pattern it must stay above.
type Unmoved = Box<(Expression, GraphPattern)>;

/// Moves `conjunct` below the top operator of `pattern`; `Err` gives both back if it must
/// stay above it. From outside a group whose rows are `ranked` ([`ranks`]) it goes down to the
/// join with the search, and there on top of all but the calls written after the last search.
fn sink(
    conjunct: Expression,
    variables: &[Variable],
    pattern: GraphPattern,
    charge: Charge<'_>,
    ranked: bool,
) -> Result<GraphPattern, Unmoved> {
    let put = if ranked { enter } else { place };
    let placed =
        |inner: Box<GraphPattern>, conjunct| Box::new(put(conjunct, variables, *inner, charge));
    let entered =
        |inner: Box<GraphPattern>, conjunct| Box::new(enter(conjunct, variables, *inner, charge));
    // Whether its copies for `inputs` have room: one fewer than it goes into, as `repeat_n`
    // gives the last the conjunct itself.
    let copies = |inputs: usize| {
        inputs <= 1 || charge((inputs - 1).saturating_mul(Node::Expression(&conjunct).held_bytes()))
    };
    let call = |p: &GraphPattern| matches!(p, GraphPattern::Service { .. });
    match pattern {
        // Into the inputs up to the last search; the calls after it are joined to what is left.
        GraphPattern::Join { mut inputs } if ranked && inputs.iter().any(call) => {
            let bound: std::collections::HashSet<_> = inputs.iter().flat_map(certain).collect();
            let last = inputs.iter().rposition(ranks).map_or(0, |at| at + 1);
            if !variables.iter().all(|v| bound.contains(v)) || !inputs[last..].iter().any(call) {
                return Err(Box::new((conjunct, GraphPattern::Join { inputs })));
            }
            let after: Vec<_> = inputs.extract_if(last.., |p| call(p)).collect();
            let group = enter(conjunct, variables, GraphPattern::join_all(inputs), charge);
            Ok(GraphPattern::Join {
                inputs: std::iter::once(group).chain(after).collect(),
            })
        }
        // Into every input that binds all its variables; above the join if none does.
        GraphPattern::Join { inputs } => {
            let into: Vec<bool> = inputs.iter().map(|p| covers(p, variables)).collect();
            let count = into.iter().filter(|&&into| into).count();
            if count == 0 || !copies(count) {
                return Err(Box::new((conjunct, GraphPattern::Join { inputs })));
            }
            let mut each = std::iter::repeat_n(conjunct, count);
            Ok(GraphPattern::Join {
                inputs: (inputs.into_iter().zip(into))
                    .map(|(input, into)| match into.then(|| each.next()).flatten() {
                        Some(conjunct) if ranks(&input) => put(conjunct, variables, input, charge),
                        Some(conjunct) => place(conjunct, variables, input, charge),
                        None => input,
                    })
                    .collect(),
            })
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } if covers(&left, variables)
            && (!ranked || ranks(&left) && !(call(&right) && ranks(&right))) =>
        {
            Ok(GraphPattern::LeftJoin {
                left: placed(left, conjunct),
                right,
                expression,
            })
        }
        GraphPattern::Minus { left, right } => Ok(GraphPattern::Minus {
            left: placed(left, conjunct),
            right,
        }),
        GraphPattern::Union { inputs } if !copies(inputs.len()) => {
            Err(Box::new((conjunct, GraphPattern::Union { inputs })))
        }
        GraphPattern::Union { inputs } => {
            let each = std::iter::repeat_n(conjunct, inputs.len());
            Ok(GraphPattern::Union {
                inputs: (inputs.into_iter().zip(each))
                    .map(|(input, conjunct)| enter(conjunct, variables, input, charge))
                    .collect(),
            })
        }
        // Conjuncts that end at the same place make one filter: the executor reads the
        // value ranges of a filter directly above a basic graph pattern.
        GraphPattern::Filter { expr, inner } => {
            Ok(match sink(conjunct, variables, *inner, charge, ranked) {
                Ok(inner) => GraphPattern::Filter {
                    expr,
                    inner: Box::new(inner),
                },
                Err(back) => {
                    let (conjunct, inner) = *back;
                    let inner = Box::new(inner);
                    on_top(conjunct, GraphPattern::Filter { expr, inner })
                }
            })
        }
        GraphPattern::Extend { inner, bindings }
            if bindings
                .iter()
                .all(|(variable, _)| !variables.contains(variable)) =>
        {
            Ok(GraphPattern::Extend {
                inner: placed(inner, conjunct),
                bindings,
            })
        }
        GraphPattern::Graph { name, inner } if !matches!(&name, NamedNodePattern::Variable(v) if variables.contains(v)) => {
            Ok(GraphPattern::Graph {
                name,
                inner: entered(inner, conjunct),
            })
        }
        GraphPattern::Project {
            inner,
            variables: projected,
        } if variables.iter().all(|v| projected.contains(v)) => Ok(GraphPattern::Project {
            inner: entered(inner, conjunct),
            variables: projected,
        }),
        GraphPattern::Distinct { inner } => Ok(GraphPattern::Distinct {
            inner: placed(inner, conjunct),
        }),
        GraphPattern::Reduced { inner } => Ok(GraphPattern::Reduced {
            inner: placed(inner, conjunct),
        }),
        GraphPattern::OrderBy { inner, expression } => Ok(GraphPattern::OrderBy {
            inner: placed(inner, conjunct),
            expression,
        }),
        other => Err(Box::new((conjunct, other))),
    }
}

/// The conjuncts of `a && b && …`.
fn conjuncts(expression: Expression) -> Vec<Expression> {
    match expression {
        Expression::And(a, b) => {
            let mut all = conjuncts(*a);
            all.extend(conjuncts(*b));
            all
        }
        other => vec![other],
    }
}

pub(super) fn conjunction(conjuncts: Vec<Expression>) -> Option<Expression> {
    Expression::balanced(conjuncts, Expression::And)
}

/// The conjuncts of `a && b && …`, by reference.
pub(super) fn conjuncts_of<'e>(expression: &'e Expression, out: &mut Vec<&'e Expression>) {
    match expression {
        Expression::And(a, b) => {
            conjuncts_of(a, out);
            conjuncts_of(b, out);
        }
        other => out.push(other),
    }
}

/// A rough share of the rows a filter conjunct keeps, for ordering joins only:
/// comparisons with a constant for equality keep few, ranges some, string tests a
/// quarter, negations most.
pub(super) fn selectivity(conjunct: &Expression) -> f64 {
    let constant = |e: &Expression| matches!(e, Expression::NamedNode(_) | Expression::Literal(_));
    match conjunct {
        Expression::Equal(a, b) | Expression::SameTerm(a, b) if constant(a) || constant(b) => 0.01,
        Expression::In(_, list) => (0.01 * list.len() as f64).min(1.0),
        Expression::Greater(..)
        | Expression::GreaterOrEqual(..)
        | Expression::Less(..)
        | Expression::LessOrEqual(..) => 0.3,
        Expression::Equal(..) | Expression::SameTerm(..) => 0.1,
        Expression::FunctionCall(..) => 0.25,
        Expression::And(a, b) => selectivity(a) * selectivity(b),
        Expression::Or(a, b) => (selectivity(a) + selectivity(b)).min(1.0),
        Expression::Not(_) => 0.9,
        _ => 1.0,
    }
}

/// Whether a conjunct means the same wherever its variables are bound: it has variables,
/// and neither reads the rest of the solution (`EXISTS`) nor draws a value per row.
pub(super) fn movable(conjunct: &Expression) -> bool {
    !expression_variables(conjunct).is_empty() && !per_solution(conjunct)
}

/// Whether the expression reads the whole solution (`EXISTS`) or draws a value per row: a
/// search, so by the shared walker (ADR-0012), which stops at the first.
pub(crate) fn per_solution(expression: &Expression) -> bool {
    expression
        .find(&mut |node| matches!(node, Node::Expression(Expression::Exists(_))) || draw(node))
}

/// Whether `node` is a call that gives a new value at each evaluation.
pub(super) fn draw(node: Node<'_>) -> bool {
    matches!(node, Node::Expression(Expression::FunctionCall(function, _)) if draws(function))
}

/// Whether a call to `function` gives a new value at each evaluation. One called by its IRI (a cast, a `geof:` function)
/// gives the same value for the same arguments.
pub(super) fn draws(function: &Function) -> bool {
    matches!(
        function,
        Function::Rand | Function::Uuid | Function::StrUuid | Function::BNode
    )
}

/// Whether `pattern` binds all of `variables` in every solution.
fn covers(pattern: &GraphPattern, variables: &[Variable]) -> bool {
    let bound = certain(pattern);
    variables.iter().all(|v| bound.contains(v))
}

/// The most names that are looked through one by one: hashing so few costs more.
pub(super) const LOOKED_THROUGH: usize = 32;

/// Those of `names` that `others` has too, in their order.
pub(super) fn among(mut names: Vec<Variable>, others: &[Variable]) -> Vec<Variable> {
    if names.len() <= LOOKED_THROUGH {
        names.retain(|v| others.contains(v));
    } else {
        let others: HashSet<&Variable> = others.iter().collect();
        names.retain(|v| others.contains(v));
    }
    names
}

/// The variables bound in every solution of `pattern`.
pub(crate) fn certain(pattern: &GraphPattern) -> Vec<Variable> {
    let (mut out, mut seen) = (Vec::<Variable>::new(), HashSet::new());
    let mut add = |variable: &Variable| {
        if out.len() < LOOKED_THROUGH {
            if !out.contains(variable) {
                out.push(variable.clone());
            }
            return;
        }
        if seen.is_empty() {
            seen.extend(out.iter().cloned());
        }
        if !seen.contains(variable) {
            seen.insert(variable.clone());
            out.push(variable.clone());
        }
    };
    let term = |term: &TermPattern| match term {
        TermPattern::Variable(v) => Some(v.clone()),
        _ => None,
    };
    match pattern {
        GraphPattern::Bgp { patterns } => {
            for triple in patterns {
                term(&triple.subject).iter().for_each(&mut add);
                if let NamedNodePattern::Variable(v) = &triple.predicate {
                    add(v);
                }
                term(&triple.object).iter().for_each(&mut add);
            }
        }
        GraphPattern::Path {
            subject, object, ..
        } => {
            term(subject).iter().for_each(&mut add);
            term(object).iter().for_each(&mut add);
        }
        GraphPattern::Join { inputs } => {
            for input in inputs {
                certain(input).iter().for_each(&mut add);
            }
        }
        // What every input binds.
        GraphPattern::Union { inputs } => {
            if let Some((first, rest)) = inputs.split_first() {
                let rest = rest.iter().map(certain);
                return rest.fold(certain(first), |all, bound| among(all, &bound));
            }
        }
        GraphPattern::Graph { name, inner } => {
            if let NamedNodePattern::Variable(v) = name {
                add(v);
            }
            certain(inner).iter().for_each(&mut add);
        }
        GraphPattern::Values {
            variables,
            bindings,
        } => {
            for (column, variable) in variables.iter().enumerate() {
                if bindings.iter().all(|row| row[column].is_some()) {
                    add(variable);
                }
            }
        }
        GraphPattern::Project { inner, variables }
        | GraphPattern::Group {
            inner, variables, ..
        } => return among(certain(inner), variables),
        // The left side's rows, some extended or removed. `BIND` may fail and leave its
        // variable unbound.
        GraphPattern::LeftJoin { left: inner, .. }
        | GraphPattern::Minus { left: inner, .. }
        | GraphPattern::Filter { inner, .. }
        | GraphPattern::Extend { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. } => return certain(inner),
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use nrese_sparql_syntax::algebra::GraphPattern;
    use nrese_sparql_syntax::{Query, SparqlParser};

    /// Pushed down with room for every copy.
    fn push_filters(pattern: GraphPattern) -> GraphPattern {
        super::push_filters(pattern, &|_| true, None)
    }

    /// The WHERE clause of `SELECT * WHERE { … }` after pushdown, as SPARQL.
    fn pushed(group: &str) -> String {
        rewritten(&format!("SELECT * WHERE {{ {group} }}"))
    }

    /// The WHERE clause of a SELECT.
    fn parsed(query: &str) -> GraphPattern {
        let prefixed = format!("PREFIX : <http://example.com/> {query}");
        match SparqlParser::new().parse_query(&prefixed).unwrap() {
            Query::Select { pattern, .. } => pattern,
            _ => panic!("not a SELECT"),
        }
    }

    /// The WHERE clause of `SELECT * WHERE { … }`.
    fn group_of(group: &str) -> GraphPattern {
        parsed(&format!("SELECT * WHERE {{ {group} }}"))
    }

    fn rewritten(query: &str) -> String {
        let text = push_filters(parsed(query)).to_string();
        text.replace("http://example.com/", "")
    }

    /// The same, for a group whose filters are already where they belong.
    fn written(group: &str) -> String {
        group_of(group)
            .to_string()
            .replace("http://example.com/", "")
    }

    #[test]
    fn a_filter_moves_below_joins_and_optionals_to_what_binds_its_variables() {
        // Below the OPTIONAL and the join with the path, onto the pattern that binds ?a.
        let as_parsed = "?a :p ?b . ?b :q+ ?c OPTIONAL { ?c :r ?d } FILTER(?a = :x)";
        assert_ne!(pushed(as_parsed), written(as_parsed));
        assert_eq!(
            pushed("?a :p ?b . ?b :q+ ?c OPTIONAL { ?c :r ?d } FILTER(?a = :x)"),
            written("{ ?a :p ?b FILTER(?a = :x) } ?b :q+ ?c OPTIONAL { ?c :r ?d }")
        );
        // A variable both sides bind: into both.
        assert_eq!(
            pushed("?a :p ?b . ?b :q+ ?c FILTER(?b != :x)"),
            written("{ ?a :p ?b FILTER(?b != :x) } { ?b :q+ ?c FILTER(?b != :x) }")
        );
        // Conjuncts go their own ways; those that end together make one filter.
        assert_eq!(
            pushed("?a :p ?b . ?b :q+ ?c FILTER(?a = :x && ?c = :y && ISIRI(?a) && ?a != ?c)"),
            written(
                "{ ?a :p ?b FILTER(?a = :x && ISIRI(?a)) } { ?b :q+ ?c FILTER(?c = :y) }
                 FILTER(?a != ?c)"
            )
        );
    }

    #[test]
    fn a_filter_on_a_possibly_unbound_variable_stays_above() {
        for group in [
            // ?d comes from the OPTIONAL.
            "?a :p ?b OPTIONAL { ?b :r ?d } FILTER(!BOUND(?d))",
            "?a :p ?b OPTIONAL { ?b :r ?d } FILTER(?d = :x)",
            // ?e comes from a BIND, which may fail.
            "?a :p ?b BIND(?b + 1 AS ?e) FILTER(?e > 1)",
            // EXISTS reads the whole solution.
            "?a :p ?b . ?b :q+ ?c FILTER EXISTS { ?a :r ?c }",
            "?a :p ?b . ?b :q+ ?c FILTER(?a = :x || EXISTS { ?a :r ?c })",
            // A draw per row, and a constant.
            "?a :p ?b . ?b :q+ ?c FILTER(RAND() < 0.5 || ?a = :x)",
            "?a :p ?b . ?b :q+ ?c FILTER(1 = 1)",
            // A filter on aggregates (HAVING) stays on its group.
            "{ SELECT ?a (COUNT(?b) AS ?n) WHERE { ?a :p ?b } GROUP BY ?a HAVING(COUNT(?b) > 1) }",
            // LIMIT: the filter sees only the rows the subquery returns.
            "{ SELECT ?a WHERE { ?a :p ?b } LIMIT 3 } FILTER(?a = :x)",
        ] {
            let pattern = group_of(group);
            assert_eq!(push_filters(pattern.clone()), pattern, "{group}");
        }
        // ?c is bound in one branch of the UNION only: not below the join...
        assert_eq!(
            pushed("{ ?a :p ?c } UNION { ?a :q ?b } ?a :r+ ?z FILTER(?c = :x)"),
            written("{ ?a :p ?c } UNION { ?a :q ?b } ?a :r+ ?z FILTER(?c = :x)")
        );
        // ... but a filter directly on a UNION holds for each branch.
        assert_eq!(
            pushed("{ ?a :p ?c } UNION { ?a :q ?b } FILTER(?c = :x)"),
            written("{ ?a :p ?c FILTER(?c = :x) } UNION { ?a :q ?b FILTER(?c = :x) }")
        );
    }

    /// A filter of two parts over a UNION of ten branches goes into each of them, its
    /// copies charged: refused, it stays above (and the query is refused,
    /// `optimise_tests`).
    #[test]
    fn a_filter_goes_into_every_branch_of_a_many_branch_union() {
        let filter = "FILTER(?a > 3 && REGEX(?b, \"^x\"))";
        let branches = ["{ ?a :p ?b }"; 10].join(" UNION ");
        let one = format!("{{ ?a :p ?b {filter} }}");
        let each = [one.as_str(); 10].join(" UNION ");
        let group = format!("{branches} {filter}");
        assert_eq!(pushed(&group), written(&each));
        let pattern = group_of(&group);
        let asked = std::cell::Cell::new(0);
        let refuse = |bytes: usize| {
            asked.set(asked.get() + bytes);
            false
        };
        assert_eq!(super::push_filters(pattern.clone(), &refuse, None), pattern);
        assert!(asked.get() > 0);
    }

    /// Spec: a filter is moved to where it belongs, and a copy of it is made, and charged, only
    /// for a second place: none for one part of a join, however deep, one for two parts, nine for
    /// ten branches of a UNION; two filters each their own.
    #[test]
    fn a_filter_is_copied_only_for_a_second_place() {
        let charged = |group: &str| {
            let charged = std::cell::Cell::new(0);
            let charge = |bytes: usize| {
                charged.set(charged.get() + bytes);
                true
            };
            super::push_filters(group_of(group), &charge, None);
            charged.get()
        };
        let one = charged("?a :p ?b . ?b :q+ ?c FILTER(?b != :x)");
        assert!(one > 0, "a copy for the second part");
        for (group, copies) in [
            ("?a :p ?b . ?b :q+ ?c FILTER(?a != :x)", 0),
            ("?a :p ?b . ?b :q+ ?c FILTER(?a != :x) FILTER(?c != :x)", 0),
            (
                "{ ?a :p ?b . ?b :q+ ?c } UNION { ?b :r ?d } FILTER(?b != :x)",
                2,
            ),
            ("?a :p ?b OPTIONAL { ?b :r ?d } FILTER(?a != :x)", 0),
        ] {
            assert_eq!(charged(group), copies * one, "{group}");
        }
        let branches = ["{ ?a :p ?b }"; 10].join(" UNION ");
        assert_eq!(charged(&format!("{branches} FILTER(?b != :x)")), 9 * one);
    }

    #[test]
    fn filters_pass_binds_minus_graphs_and_projections_that_keep_their_variables() {
        assert_eq!(
            pushed("?a :p ?b BIND(?b + 1 AS ?e) FILTER(?a = :x)"),
            written("{ ?a :p ?b FILTER(?a = :x) } BIND(?b + 1 AS ?e)")
        );
        assert_eq!(
            pushed("?a :p ?b MINUS { ?a :q ?c } FILTER(?a = :x)"),
            written("{ ?a :p ?b FILTER(?a = :x) } MINUS { ?a :q ?c }")
        );
        assert_eq!(
            pushed("GRAPH ?g { ?a :p ?b } FILTER(?a = :x)"),
            written("GRAPH ?g { ?a :p ?b FILTER(?a = :x) }")
        );
        let graph_variable = "GRAPH ?g { ?a :p ?b } FILTER(?g = :x)";
        assert_eq!(pushed(graph_variable), written(graph_variable));
        // Into a subquery that projects the variable, not into one that hides it.
        assert_eq!(
            pushed("{ SELECT DISTINCT ?a ?b WHERE { ?a :p ?b . ?b :q+ ?c } } FILTER(?a = :x)"),
            written("{ SELECT DISTINCT ?a ?b WHERE { { ?a :p ?b FILTER(?a = :x) } ?b :q+ ?c } }")
        );
        let hidden = "{ SELECT ?a WHERE { ?a :p ?b } } ?b :q+ ?c FILTER(?b = :x)";
        assert_eq!(
            pushed(hidden),
            written("{ SELECT ?a WHERE { ?a :p ?b } } { ?b :q+ ?c FILTER(?b = :x) }")
        );
    }

    /// Spec: SPARQL 1.1 §18.5: a filter outside a group changes no solution the group has, so it
    /// stays on top of one whose vector search would rank fewer rows, and goes on into the arm
    /// and the pattern beside it, and past an endpoint's SERVICE, which ranks nothing.
    #[test]
    fn a_filter_from_outside_stays_on_top_of_a_group_with_a_vector_search() {
        let search = "SERVICE <urn:nrese:vector:search> { ?v <urn:nrese:vector:near> \"[1]\" }";
        let group = format!("?a :e ?v . {search}");
        let far = "SERVICE :far { ?a :p ?w }";
        let (filter, other) = ("FILTER(?a = :x)", "?a :p ?b . ?b :q+ ?c");
        let below = format!("{{ ?a :p ?b {filter} }} ?b :q+ ?c");
        for (from, to) in [
            (
                format!("{{ {group} }} UNION {{ {other} }} {filter}"),
                format!("{{ {{ {group} }} {filter} }} UNION {{ {below} }}"),
            ),
            (
                format!("{{ SELECT ?a WHERE {{ {group} }} }} {other} {filter}"),
                format!("{{ SELECT ?a WHERE {{ {{ {group} }} {filter} }} }} {below}"),
            ),
            (
                format!("GRAPH :g {{ {group} }} {filter}"),
                format!("GRAPH :g {{ {{ {group} }} {filter} }}"),
            ),
            (
                "{ SELECT ?a WHERE { ?a :e ?v . SERVICE :far { ?v :p ?w } } } FILTER(?a = :x)"
                    .into(),
                "{ SELECT ?a WHERE { { ?a :e ?v FILTER(?a = :x) } SERVICE :far { ?v :p ?w } } }"
                    .into(),
            ),
            // An endpoint after the search is joined to the rows the filter leaves, also under a
            // BIND, an OPTIONAL and an ORDER BY; what the search ranks it ranks whole.
            (
                format!("{{ SELECT * WHERE {{ {group} {far} }} }} {filter}"),
                format!("{{ SELECT * WHERE {{ {{ {group} {filter} }} {far} }} }}"),
            ),
            (
                format!(
                    "GRAPH :g {{ {group} {far} OPTIONAL {{ ?a :r ?d }} BIND(1 AS ?e) }} {filter}"
                ),
                format!(
                    "GRAPH :g {{ {{ {group} {filter} }} {far} OPTIONAL {{ ?a :r ?d }} BIND(1 AS ?e) }}"
                ),
            ),
            (
                format!("GRAPH :g {{ {group} OPTIONAL {{ {far} }} }} {filter}"),
                format!("GRAPH :g {{ {{ {group} {filter} }} OPTIONAL {{ {far} }} }}"),
            ),
            // Braces that hold the search with a BIND, and the pattern beside them, take it each.
            (
                format!("GRAPH :g {{ ?a :p ?b {{ {group} {far} BIND(1 AS ?e) }} }} {filter}"),
                format!(
                    "GRAPH :g {{ {{ ?a :p ?b {filter} }}
                     {{ {{ {group} {filter} }} {far} BIND(1 AS ?e) }} }}"
                ),
            ),
            // Past the OPTIONAL of one before another.
            (
                format!("GRAPH :g {{ {group} OPTIONAL {{ {far} }} {far} }} {filter}"),
                format!("GRAPH :g {{ {{ {{ {group} {filter} }} OPTIONAL {{ {far} }} }} {far} }}"),
            ),
            // A second search ranks what the first found, also as the group's OPTIONAL.
            (
                format!("GRAPH :g {{ {group} OPTIONAL {{ {search} }} }} {filter}"),
                format!("GRAPH :g {{ {{ {group} OPTIONAL {{ {search} }} }} {filter} }}"),
            ),
            // One before the last search is part of what that ranks.
            (
                format!("GRAPH :g {{ {group} {far} {search} {far} }} {filter}"),
                format!("GRAPH :g {{ {{ {group} {far} {search} {filter} }} {far} }}"),
            ),
            // A filter on the endpoint's answer, or on a BIND, stays above it.
            (
                format!("GRAPH :g {{ {group} {far} }} FILTER(?w = :x)"),
                format!("GRAPH :g {{ {{ {group} {far} }} FILTER(?w = :x) }}"),
            ),
            (
                format!("GRAPH :g {{ {group} {far} BIND(1 AS ?e) }} FILTER(?e = 1)"),
                format!("GRAPH :g {{ {{ {group} {far} BIND(1 AS ?e) }} FILTER(?e = 1) }}"),
            ),
            // Its own group's filter goes to what binds its variables.
            (
                format!("{group} {filter}"),
                format!("{{ ?a :e ?v {filter} }} {search}"),
            ),
        ] {
            assert_eq!(pushed(&from), written(&to), "{from}");
        }
    }

    /// Spec (ADR-0012): the length of a query is not depth. Of 200 filters outside a group with
    /// a vector search, all of which stay on top of it, the plan is as deep as of the balanced
    /// tree of their conditions, not as their number.
    #[test]
    fn many_filters_stay_on_top_of_a_group_as_one() {
        let group = "?a :e ?v . SERVICE <urn:nrese:vector:search> { ?v :near ?q }";
        for apart in [
            format!("{{ SELECT ?a WHERE {{ {group} }} }}"),
            format!("{{ {group} }} UNION {{ ?a :p ?b }}"),
            format!("GRAPH :g {{ {group} }}"),
            format!("GRAPH :g {{ {group} SERVICE :far {{ ?a :p ?w }} }}"),
        ] {
            let depth = |filters: usize| {
                let filters = "FILTER(?a != :x) ".repeat(filters);
                push_filters(group_of(&format!("{apart} {filters}"))).depth()
            };
            // Eight levels of `&&` hold 256 conditions.
            assert!(depth(200) <= depth(1) + 8, "{apart}: {}", depth(200));
        }
    }

    #[test]
    fn the_condition_of_an_optional_moves_into_it_when_it_binds_the_variables() {
        assert_eq!(
            pushed("?a :p ?b OPTIONAL { ?b :r ?d . ?d :q+ ?e FILTER(?d != :x && ?d != ?a) }"),
            written(
                "?a :p ?b OPTIONAL { { ?b :r ?d FILTER(?d != :x) } { ?d :q+ ?e FILTER(?d != :x) }
                 FILTER(?d != ?a) }"
            )
        );
    }

    #[test]
    fn filters_inside_nested_patterns_are_pushed_too() {
        assert_eq!(
            rewritten(
                "SELECT ?a (COUNT(?c) AS ?n) WHERE { ?a :p ?b . ?b :q+ ?c FILTER(?a = :x) }
                 GROUP BY ?a ORDER BY ?a LIMIT 3"
            )
            .matches("FILTER")
            .count(),
            1
        );
        assert_eq!(
            pushed("{ ?a :p ?b . ?b :q+ ?c FILTER(?a = :x) } UNION { ?a :r ?b }"),
            written("{ { ?a :p ?b FILTER(?a = :x) } ?b :q+ ?c } UNION { ?a :r ?b }")
        );
    }

    /// Each once, in the order the pattern names them, however many there are.
    #[test]
    fn many_certainly_bound_variables_are_named_once_each() {
        let chain = |from: usize, to: usize| {
            let triple = |i: usize| format!("?v{i} :p ?v{} . ", i + 1);
            (from..to).map(triple).collect::<String>()
        };
        let certain = |group: String| {
            let names = super::certain(&group_of(&group));
            let names: Vec<String> = names.iter().map(|v| v.as_str().to_owned()).collect();
            names
        };
        let named = |from: usize, to: usize| -> Vec<String> {
            (from..=to).map(|i| format!("v{i}")).collect()
        };
        for n in [2, 31, 32, 80] {
            let twice = format!("{} {}", chain(0, n), chain(0, n));
            assert_eq!(certain(twice), named(0, n));
            let either = format!("{{ {} }} UNION {{ {} }}", chain(0, n), chain(1, n + 1));
            assert_eq!(certain(either), named(1, n));
            let names: String = (1..=n).rev().map(|i| format!("?v{i} ")).collect();
            for more in ["", "GROUP BY "] {
                let by = if more.is_empty() { "" } else { &names };
                let some = format!("{{ SELECT {names} {{ {} }} {more}{by} }}", chain(0, n));
                assert_eq!(certain(some), named(1, n));
            }
        }
    }
}
