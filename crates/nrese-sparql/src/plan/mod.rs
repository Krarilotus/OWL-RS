//! The logical plan of a query (docs/design/query-plan.md, step 1): the algebra's
//! operators with joins and unions as lists, so that rewrites (step 2) can reorder and
//! merge them; a basic graph pattern is a join of its triple patterns.
//!
//! [`Plan::of`] builds it from the algebra; [`Plan::into_pattern`] moves it back.
//! Without a rewrite, lowering is the identity: `Plan::of(p).lower() == p`.
//!
//! The rewrites (step 2), each a method of [`Plan`]:
//! - [`Plan::flatten_joins`]: joins inside joins become one join, so the triple patterns
//!   of groups joined to each other are one basic graph pattern, ordered together;
//! - [`Plan::eager_aggregation`]: a group over a join aggregates the side its aggregates
//!   read before the join, so that the join's product of rows is never made.

mod properties;
mod rewrite;
#[cfg(test)]
mod tests;

pub use rewrite::{
    eager_aggregation, eager_aggregation_changes_at, eager_aggregation_where, rewrite,
    rewrite_changes_at,
};

#[cfg(test)]
thread_local! { pub(crate) static LOWERED_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression, PropertyPathExpression,
};
use nrese_sparql_syntax::term::{GroundTerm, NamedNodePattern, TermPattern, TriplePattern};

/// A node of the logical plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// One triple pattern.
    Scan(TriplePattern),
    /// A property path between two terms.
    Path {
        subject: TermPattern,
        path: PropertyPathExpression,
        object: TermPattern,
    },
    /// Its inputs joined: a basic graph pattern's triple patterns (all scans), or the two
    /// sides of a join of the algebra.
    Join(Vec<Plan>),
    LeftJoin {
        left: Box<Plan>,
        right: Box<Plan>,
        condition: Option<Expression>,
    },
    /// `LATERAL`: the right side evaluated for each solution of the left.
    Lateral {
        left: Box<Plan>,
        right: Box<Plan>,
    },
    Filter {
        condition: Expression,
        input: Box<Plan>,
    },
    /// Its inputs' solutions together.
    Union(Vec<Plan>),
    Minus {
        left: Box<Plan>,
        right: Box<Plan>,
    },
    Graph {
        name: NamedNodePattern,
        input: Box<Plan>,
    },
    /// Its bindings in order, each seeing the ones before it.
    Extend {
        input: Box<Plan>,
        bindings: Vec<(Variable, Expression)>,
    },
    Values {
        variables: Vec<Variable>,
        rows: Vec<Vec<Option<GroundTerm>>>,
    },
    OrderBy {
        input: Box<Plan>,
        keys: Vec<OrderExpression>,
    },
    Project {
        input: Box<Plan>,
        variables: Vec<Variable>,
    },
    Distinct(Box<Plan>),
    Reduced(Box<Plan>),
    Slice {
        input: Box<Plan>,
        start: usize,
        length: Option<usize>,
    },
    Group {
        input: Box<Plan>,
        keys: Vec<Variable>,
        aggregates: Vec<(Variable, AggregateExpression)>,
    },
    Service {
        name: NamedNodePattern,
        input: Box<Plan>,
        silent: bool,
    },
}

impl Plan {
    /// The plan of `pattern`.
    pub fn of(pattern: &GraphPattern) -> Self {
        let of = |p: &GraphPattern| Box::new(Self::of(p));
        match pattern {
            GraphPattern::Bgp { patterns } => {
                Self::Join(patterns.iter().cloned().map(Self::Scan).collect())
            }
            GraphPattern::Path {
                subject,
                path,
                object,
            } => Self::Path {
                subject: subject.clone(),
                path: path.clone(),
                object: object.clone(),
            },
            GraphPattern::Join { inputs } => Self::Join(inputs.iter().map(Self::of).collect()),
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => Self::LeftJoin {
                left: of(left),
                right: of(right),
                condition: expression.clone(),
            },
            GraphPattern::Lateral { left, right } => Self::Lateral {
                left: of(left),
                right: of(right),
            },
            GraphPattern::Filter { expr, inner } => Self::Filter {
                condition: expr.clone(),
                input: of(inner),
            },
            GraphPattern::Union { inputs } => Self::Union(inputs.iter().map(Self::of).collect()),
            GraphPattern::Minus { left, right } => Self::Minus {
                left: of(left),
                right: of(right),
            },
            GraphPattern::Graph { name, inner } => Self::Graph {
                name: name.clone(),
                input: of(inner),
            },
            GraphPattern::Extend { inner, bindings } => Self::Extend {
                input: of(inner),
                bindings: bindings.clone(),
            },
            GraphPattern::Values {
                variables,
                bindings,
            } => Self::Values {
                variables: variables.clone(),
                rows: bindings.clone(),
            },
            GraphPattern::OrderBy { inner, expression } => Self::OrderBy {
                input: of(inner),
                keys: expression.clone(),
            },
            GraphPattern::Project { inner, variables } => Self::Project {
                input: of(inner),
                variables: variables.clone(),
            },
            GraphPattern::Distinct { inner } => Self::Distinct(of(inner)),
            GraphPattern::Reduced { inner } => Self::Reduced(of(inner)),
            GraphPattern::Slice {
                inner,
                start,
                length,
            } => Self::Slice {
                input: of(inner),
                start: *start,
                length: *length,
            },
            GraphPattern::Group {
                inner,
                variables,
                aggregates,
            } => Self::Group {
                input: of(inner),
                keys: variables.clone(),
                aggregates: aggregates.clone(),
            },
            GraphPattern::Service {
                name,
                inner,
                silent,
            } => Self::Service {
                name: name.clone(),
                input: of(inner),
                silent: *silent,
            },
        }
    }

    /// The algebra for this plan. Use [`Self::into_pattern`] when the plan is no longer needed.
    pub fn lower(&self) -> GraphPattern {
        self.clone().into_pattern()
    }

    /// The algebra the executor runs: a join of scans only is a basic graph pattern, a
    /// join of other inputs one n-ary join, a union likewise (ADR-0012).
    pub fn into_pattern(self) -> GraphPattern {
        self.lowered(true)
    }

    /// [`Self::into_pattern`]; `split`: a join's scans may be split where paths link them
    /// ([`parts`]), not inside a `GRAPH ?var`, where every scan shares the graph.
    fn lowered(self, split: bool) -> GraphPattern {
        #[cfg(test)]
        LOWERED_NODES.with(|count| count.set(count.get() + 1));
        let lower = |p: Box<Self>| Box::new(p.lowered(split));
        match self {
            Self::Scan(triple) => GraphPattern::Bgp {
                patterns: vec![triple],
            },
            Self::Path {
                subject,
                path,
                object,
            } => GraphPattern::Path {
                subject,
                path,
                object,
            },
            Self::Join(inputs) => {
                if inputs.iter().all(|input| matches!(input, Self::Scan(_))) {
                    return GraphPattern::Bgp {
                        patterns: inputs
                            .into_iter()
                            .map(|input| {
                                let Self::Scan(triple) = input else {
                                    unreachable!("scans only")
                                };
                                triple
                            })
                            .collect(),
                    };
                }
                let ordered = inputs.iter().any(Self::ordered);
                let mut runs = Vec::new();
                if ordered {
                    // Preserve ordered inputs' positions, merging only adjacent scans.
                    for input in inputs {
                        match (input, runs.last_mut()) {
                            (Self::Scan(triple), Some(Self::Join(run))) => {
                                run.push(Self::Scan(triple))
                            }
                            (Self::Scan(triple), _) => {
                                runs.push(Self::Join(vec![Self::Scan(triple)]))
                            }
                            (other, _) => runs.push(other),
                        }
                    }
                } else {
                    let (scans, others): (Vec<_>, Vec<_>) = inputs
                        .into_iter()
                        .partition(|input| matches!(input, Self::Scan(_)));
                    runs.extend(parts(scans, &others, split));
                    runs.extend(others);
                }
                n_ary(runs, split, |inputs| GraphPattern::Join { inputs })
            }
            Self::LeftJoin {
                left,
                right,
                condition,
            } => GraphPattern::LeftJoin {
                left: lower(left),
                right: lower(right),
                expression: condition,
            },
            Self::Lateral { left, right } => GraphPattern::Lateral {
                left: lower(left),
                right: lower(right),
            },
            Self::Filter { condition, input } => GraphPattern::Filter {
                expr: condition,
                inner: lower(input),
            },
            Self::Union(inputs) => n_ary(inputs, split, |inputs| GraphPattern::Union { inputs }),
            Self::Minus { left, right } => GraphPattern::Minus {
                left: lower(left),
                right: lower(right),
            },
            Self::Graph { name, input } => {
                let split = split && !matches!(name, NamedNodePattern::Variable(_));
                GraphPattern::Graph {
                    name,
                    inner: Box::new(input.lowered(split)),
                }
            }
            Self::Extend { input, bindings } => GraphPattern::Extend {
                inner: lower(input),
                bindings,
            },
            Self::Values { variables, rows } => GraphPattern::Values {
                variables,
                bindings: rows,
            },
            Self::OrderBy { input, keys } => GraphPattern::OrderBy {
                inner: lower(input),
                expression: keys,
            },
            Self::Project { input, variables } => GraphPattern::Project {
                inner: lower(input),
                variables,
            },
            Self::Distinct(input) => GraphPattern::Distinct {
                inner: lower(input),
            },
            Self::Reduced(input) => GraphPattern::Reduced {
                inner: lower(input),
            },
            Self::Slice {
                input,
                start,
                length,
            } => GraphPattern::Slice {
                inner: lower(input),
                start,
                length,
            },
            Self::Group {
                input,
                keys,
                aggregates,
            } => GraphPattern::Group {
                inner: lower(input),
                variables: keys,
                aggregates,
            },
            Self::Service {
                name,
                input,
                silent,
            } => GraphPattern::Service {
                name,
                inner: lower(input),
                silent,
            },
        }
    }
}

/// `inputs` lowered into one n-ary node (ADR-0012); one input is itself, none an empty
/// basic graph pattern (the join's identity; an empty union never arises).
fn n_ary(
    inputs: Vec<Plan>,
    split: bool,
    node: impl Fn(Vec<GraphPattern>) -> GraphPattern,
) -> GraphPattern {
    let mut lowered: Vec<GraphPattern> = inputs.into_iter().map(|p| p.lowered(split)).collect();
    match lowered.len() {
        0 => GraphPattern::Bgp {
            patterns: Vec::new(),
        },
        1 => lowered.pop().expect("one"),
        _ => node(lowered),
    }
}

/// A join's `scans` as one join of scans, or, where a path among the join's `others` links two
/// sets of scans that share no variable or blank node (`split`), one join per such set, in
/// the written order of its first scan: one join of them all would be their cross product.
/// A scan with a triple term keeps the scans whole.
fn parts(scans: Vec<Plan>, others: &[Plan], split: bool) -> Vec<Plan> {
    if scans.is_empty() {
        return Vec::new();
    }
    let key = |term: &TermPattern| {
        matches!(term, TermPattern::Variable(_) | TermPattern::BlankNode(_))
            .then(|| term.to_string())
    };
    let mut triple_term = false;
    let keys: Vec<Vec<String>> = (scans.iter())
        .map(|scan| match scan {
            Plan::Scan(t) => {
                let terms = [&t.subject, &t.object];
                triple_term |= terms.iter().any(|t| matches!(t, TermPattern::Triple(_)));
                let predicate = match &t.predicate {
                    NamedNodePattern::Variable(v) => key(&TermPattern::Variable(v.clone())),
                    NamedNodePattern::NamedNode(_) => None,
                };
                terms.into_iter().filter_map(key).chain(predicate).collect()
            }
            _ => Vec::new(),
        })
        .collect();
    // Each scan's part: the first scan it reaches through shared keys.
    let mut part: Vec<usize> = (0..scans.len()).collect();
    while let Some((i, j)) = (0..scans.len())
        .flat_map(|i| (0..scans.len()).map(move |j| (i, j)))
        .find(|&(i, j)| part[j] < part[i] && keys[i].iter().any(|k| keys[j].contains(k)))
    {
        part[i] = part[j];
    }
    let part_of = |end: &TermPattern| {
        let key = key(end)?;
        keys.iter().position(|k| k.contains(&key)).map(|s| part[s])
    };
    let linked = others.iter().any(|other| match other {
        Plan::Path {
            subject, object, ..
        } => {
            matches!((part_of(subject), part_of(object)), (Some(a), Some(b)) if a != b)
        }
        _ => false,
    });
    if !split || !linked || triple_term {
        return vec![Plan::Join(scans)];
    }
    let mut joins: Vec<(usize, Vec<Plan>)> = Vec::new();
    for (scan, p) in scans.into_iter().zip(part) {
        match joins.iter_mut().find(|(q, _)| *q == p) {
            Some((_, join)) => join.push(scan),
            None => joins.push((p, vec![scan])),
        }
    }
    joins
        .into_iter()
        .map(|(_, join)| Plan::Join(join))
        .collect()
}
