//! `EXISTS` and `NOT EXISTS` over any pattern, anywhere in an expression.
//!
//! `EXISTS { P }` is true for a solution μ if P, with μ's values put in for its variables,
//! has a solution (SPARQL 1.1 §18.6). P is evaluated once for all solutions, not once per
//! solution:
//!
//! - **Uncorrelated.** Where P reads μ only through variables its own patterns bind, μ
//!   agrees with one of P's solutions on the variables they share: a semi-join (UNDEF
//!   compatible with any value). Values few beside P's statements are looked up in the index
//!   instead, where P is triple patterns that meet in one ([`Context::looked_up`]; `MINUS` too).
//! - **Correlated filters.** Filters at the top of P may read other variables of μ
//!   (`FILTER EXISTS { ?y :age ?b FILTER(?b > ?a) }`). P without them is joined to μ's
//!   distinct values of the variables involved, and the filters run on the joined rows.
//! - Deeper correlation, where μ's value would change what P computes (a variable of μ
//!   read inside an OPTIONAL, MINUS or BIND of P that P doesn't bind there, or a subquery
//!   with LIMIT that sees it), is left to the general evaluator: [`correlation_safe`]
//!   decides that before the query starts.
//!
//! An `EXISTS` nested in an expression (`FILTER(?x || EXISTS {…})`, `BIND(EXISTS {…} AS
//! ?b)`, an OPTIONAL's condition, an ORDER BY key) becomes a boolean column that the
//! expression reads in its place ([`Context::with_exists`]). One in an aggregate's argument
//! is refused as unsupported, as is one in an ORDER BY key whose pattern has a triple term
//! with variables.

use std::collections::{HashMap, HashSet};

use nrese_rdf::{Literal, Term, Variable};
use nrese_sparql_syntax::algebra::{
    AggregateExpression, Expression, GraphPattern, OrderExpression,
};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern};
use nrese_sparql_syntax::visit::{Node, NodeMut};

use nrese_engine::{Seek, TermId};
use nrese_exec::join::{
    anti_join_in_place, compatible_mask, outer_join_with_undef, semi_join_in_place,
};
use nrese_exec::narrow::row_index;
use nrese_exec::{IdTable, Reservation, UNDEF};

use super::known_rows::ASKED_ROWS;
use super::{
    Context, GraphScope, NativeResult, Slot, Solutions, bound_variables, expr, has_undef, pushdown,
    search, shared_columns, sort_scratch_bytes, supported,
};

/// What [`Context::looked_up`] gives.
pub(super) enum Looked {
    /// The values it found a solution for.
    Found(Solutions),
    /// Nothing: the rows aren't few beside a triple's statements, so no start from them is shorter; or there is
    /// nothing to look for, with no triple, no name that the rows have or a constant nobody knows.
    Many,
    /// Nothing: the pattern or the rows can't be looked up so.
    Not,
}

/// Whether a table of `rows` rows can be sorted: its last row has a row number.
pub(super) fn sortable(rows: usize) -> bool {
    row_index(rows.saturating_sub(1)).is_ok()
}

/// Whether the native executor evaluates `expression` on solutions of `outer` (the
/// variables in scope where it stands), `EXISTS` included.
pub(super) fn supported_expression(expression: &Expression, outer: &[Variable]) -> bool {
    let mut patterns = Vec::new();
    let plain = split(expression, &mut patterns, &mut |n| {
        nrese_sparql_syntax::internal::variable("exists", n)
    });
    let _ = outer;
    expr::supported(&plain) && patterns.iter().all(|(_, pattern)| supported(pattern))
}

/// The conjuncts of the filters at the top of `pattern`, and what they filter.
fn top_filters(pattern: &GraphPattern) -> (Vec<&Expression>, &GraphPattern) {
    let mut conjuncts = Vec::new();
    let mut inner = pattern;
    while let GraphPattern::Filter { expr, inner: next } = inner
        && !super::search::holds(expr)
    {
        pushdown::conjuncts_of(expr, &mut conjuncts);
        inner = next;
    }
    (conjuncts, inner)
}

/// Whether evaluating `pattern` once, and joining its solutions to the outer ones on the
/// variables they share, gives what evaluating it with each outer solution's values put in
/// gives. It does unless a variable of `outer` is read somewhere `pattern` doesn't bind it
/// first: then the outer value would change what `pattern` computes there.
pub(super) fn correlation_safe(pattern: &GraphPattern, outer: &[Variable]) -> bool {
    // Every variable of `outer` among `read` is bound by the pattern that `bound` binds.
    let covered = |read: &[Variable], bound: &GraphPattern| {
        let certain = pushdown::certain(bound);
        read.iter()
            .all(|v| !outer.contains(v) || certain.contains(v))
    };
    match pattern {
        GraphPattern::Bgp { .. } | GraphPattern::Path { .. } | GraphPattern::Values { .. } => true,
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            inputs.iter().all(|input| correlation_safe(input, outer))
        }
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::OrderBy { inner, .. } => correlation_safe(inner, outer),
        GraphPattern::Filter { expr, inner } => {
            correlation_safe(inner, outer) && covered(&deep_variables(expr), inner)
        }
        GraphPattern::Extend { inner, bindings } => {
            correlation_safe(inner, outer)
                && bindings
                    .iter()
                    .all(|(_, expression)| covered(&deep_variables(expression), inner))
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            let mut read = mentioned(right);
            if let Some(expression) = expression {
                read.extend(deep_variables(expression));
            }
            correlation_safe(left, outer) && correlation_safe(right, outer) && covered(&read, left)
        }
        GraphPattern::Minus { left, right } => {
            correlation_safe(left, outer)
                && correlation_safe(right, outer)
                && covered(&mentioned(right), left)
        }
        // A subquery sees only the variables it projects.
        GraphPattern::Project { inner, variables } => {
            let visible: Vec<Variable> = outer
                .iter()
                .filter(|v| variables.contains(v))
                .cloned()
                .collect();
            correlation_safe(inner, &visible)
        }
        // A LIMIT would cut the rows before the join selects the outer values.
        GraphPattern::Slice { inner, .. } => {
            let mut in_scope = Vec::new();
            bound_variables(inner, &mut in_scope);
            in_scope.iter().all(|v| !outer.contains(v)) && correlation_safe(inner, outer)
        }
        // Groups are formed per key: an outer key value selects its group, if the rows
        // bind the key.
        GraphPattern::Group {
            inner, variables, ..
        } => {
            let keys: Vec<Variable> = outer
                .iter()
                .filter(|v| variables.contains(v))
                .cloned()
                .collect();
            covered(&keys, inner) && correlation_safe(inner, &[])
        }
        _ => false,
    }
}

/// Whether evaluation puts the values of the solutions outside, over `outer`, into an `EXISTS`
/// instead of joining it: where it draws (`draws`), or `pattern`, the part of it that is
/// evaluated, isn't [`correlation_safe`].
pub(super) fn puts_in(pattern: &GraphPattern, draws: bool, outer: &[Variable]) -> bool {
    draws || !correlation_safe(pattern, outer)
}

/// Every variable `pattern` mentions where the outside can see it (a subquery's own
/// variables only if it projects them).
pub(super) fn mentioned(pattern: &GraphPattern) -> Vec<Variable> {
    let mut out = Walk::default();
    walk_pattern(pattern, &mut out);
    out.variables
}

/// What a walk collects: the variables, and, where asked (`Some`), whether it met a call
/// that draws a new value per evaluation.
#[derive(Default)]
struct Walk {
    variables: Vec<Variable>,
    draws: Option<bool>,
}

fn push(out: &mut Walk, variable: &Variable) {
    if !out.variables.contains(variable) {
        out.variables.push(variable.clone());
    }
}

fn walk_term(term: &TermPattern, out: &mut Walk) {
    if let TermPattern::Variable(v) = term {
        push(out, v);
    }
}

fn walk_pattern(pattern: &GraphPattern, out: &mut Walk) {
    match pattern {
        GraphPattern::Bgp { patterns } => {
            for triple in patterns {
                walk_term(&triple.subject, out);
                if let NamedNodePattern::Variable(v) = &triple.predicate {
                    push(out, v);
                }
                walk_term(&triple.object, out);
            }
        }
        GraphPattern::Path {
            subject, object, ..
        } => {
            walk_term(subject, out);
            walk_term(object, out);
        }
        GraphPattern::Graph { name, inner } => {
            if let NamedNodePattern::Variable(v) = name {
                push(out, v);
            }
            walk_pattern(inner, out);
        }
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            for input in inputs {
                walk_pattern(input, out);
            }
        }
        GraphPattern::Lateral { left, right } | GraphPattern::Minus { left, right } => {
            walk_pattern(left, out);
            walk_pattern(right, out);
        }
        GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } => {
            walk_pattern(left, out);
            walk_pattern(right, out);
            if let Some(expression) = expression {
                walk_expression(expression, out);
            }
        }
        GraphPattern::Filter { expr, inner } => {
            walk_pattern(inner, out);
            walk_expression(expr, out);
        }
        GraphPattern::Extend { inner, bindings } => {
            walk_pattern(inner, out);
            for (variable, expression) in bindings {
                if !super::substitute::compares(variable) {
                    push(out, variable);
                }
                walk_expression(expression, out);
            }
        }
        GraphPattern::Values { variables, .. } => {
            for v in variables {
                push(out, v);
            }
        }
        GraphPattern::OrderBy { inner, expression } => {
            walk_pattern(inner, out);
            for key in expression {
                let (OrderExpression::Asc(e) | OrderExpression::Desc(e)) = key;
                walk_expression(e, out);
            }
        }
        GraphPattern::Project { variables, inner } => {
            for v in variables {
                push(out, v);
            }
            // A subquery's variables stay inside it, but a draw there is evaluated per row.
            if out.draws == Some(false) {
                out.draws = Some(inner.find(&mut pushdown::draw));
            }
        }
        GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. } => walk_pattern(inner, out),
        GraphPattern::Group {
            inner,
            variables,
            aggregates,
        } => {
            walk_pattern(inner, out);
            for v in variables {
                push(out, v);
            }
            for (v, aggregate) in aggregates {
                push(out, v);
                if let AggregateExpression::FunctionCall { expr, .. } = aggregate {
                    walk_expression(expr, out);
                }
            }
        }
        GraphPattern::Service { inner, name, .. } => {
            if let NamedNodePattern::Variable(v) = name {
                push(out, v);
            }
            walk_pattern(inner, out);
        }
    }
}

/// The variables `expression` reads, those of its `EXISTS` patterns included.
pub(super) fn deep_variables(expression: &Expression) -> Vec<Variable> {
    let mut out = Walk::default();
    walk_expression(expression, &mut out);
    out.variables
}

/// [`deep_variables`], and whether `expression` draws a new value per evaluation
/// (`RAND`, `UUID`, `STRUUID`, `BNODE`), in an `EXISTS` and its subqueries too: one walk
/// for both. Where the query draws nothing (`query_draws` false) it doesn't look for draws,
/// so it walks nothing more.
pub(super) fn reads_and_draws(expression: &Expression, query_draws: bool) -> (Vec<Variable>, bool) {
    let mut out = Walk {
        variables: Vec::new(),
        draws: query_draws.then_some(false),
    };
    walk_expression(expression, &mut out);
    (out.variables, out.draws == Some(true))
}

fn walk_expression(expression: &Expression, out: &mut Walk) {
    match expression {
        Expression::Variable(v) | Expression::Bound(v) => push(out, v),
        Expression::NamedNode(_) | Expression::Literal(_) => {}
        Expression::Exists(pattern) => walk_pattern(pattern, out),
        Expression::Or(a, b)
        | Expression::And(a, b)
        | Expression::Equal(a, b)
        | Expression::SameTerm(a, b)
        | Expression::Greater(a, b)
        | Expression::GreaterOrEqual(a, b)
        | Expression::Less(a, b)
        | Expression::LessOrEqual(a, b)
        | Expression::Add(a, b)
        | Expression::Subtract(a, b)
        | Expression::Multiply(a, b)
        | Expression::Divide(a, b) => {
            walk_expression(a, out);
            walk_expression(b, out);
        }
        Expression::In(a, list) => {
            walk_expression(a, out);
            list.iter().for_each(|e| walk_expression(e, out));
        }
        Expression::UnaryPlus(a) | Expression::UnaryMinus(a) | Expression::Not(a) => {
            walk_expression(a, out);
        }
        Expression::If(a, b, c) => {
            walk_expression(a, out);
            walk_expression(b, out);
            walk_expression(c, out);
        }
        Expression::Coalesce(list) => list.iter().for_each(|e| walk_expression(e, out)),
        Expression::FunctionCall(function, list) => {
            if let Some(draws) = &mut out.draws {
                *draws = *draws || pushdown::draws(function);
            }
            list.iter().for_each(|e| walk_expression(e, out));
        }
    }
}

/// `expression` with each `EXISTS` replaced by the variable `fresh` names, and the patterns
/// with their variables.
fn split(
    expression: &Expression,
    patterns: &mut Vec<(Variable, GraphPattern)>,
    fresh: &mut dyn FnMut(usize) -> Variable,
) -> Expression {
    let mut go = |e: &Expression| split(e, patterns, fresh);
    let mut boxed = |e: &Expression| Box::new(go(e));
    match expression {
        Expression::Exists(pattern) => {
            let variable = fresh(patterns.len());
            patterns.push((variable.clone(), (**pattern).clone()));
            Expression::Variable(variable)
        }
        Expression::NamedNode(_)
        | Expression::Literal(_)
        | Expression::Variable(_)
        | Expression::Bound(_) => expression.clone(),
        Expression::Or(a, b) => Expression::Or(boxed(a), boxed(b)),
        Expression::And(a, b) => Expression::And(boxed(a), boxed(b)),
        Expression::Equal(a, b) => Expression::Equal(boxed(a), boxed(b)),
        Expression::SameTerm(a, b) => Expression::SameTerm(boxed(a), boxed(b)),
        Expression::Greater(a, b) => Expression::Greater(boxed(a), boxed(b)),
        Expression::GreaterOrEqual(a, b) => Expression::GreaterOrEqual(boxed(a), boxed(b)),
        Expression::Less(a, b) => Expression::Less(boxed(a), boxed(b)),
        Expression::LessOrEqual(a, b) => Expression::LessOrEqual(boxed(a), boxed(b)),
        Expression::Add(a, b) => Expression::Add(boxed(a), boxed(b)),
        Expression::Subtract(a, b) => Expression::Subtract(boxed(a), boxed(b)),
        Expression::Multiply(a, b) => Expression::Multiply(boxed(a), boxed(b)),
        Expression::Divide(a, b) => Expression::Divide(boxed(a), boxed(b)),
        Expression::UnaryPlus(a) => Expression::UnaryPlus(boxed(a)),
        Expression::UnaryMinus(a) => Expression::UnaryMinus(boxed(a)),
        Expression::Not(a) => Expression::Not(boxed(a)),
        Expression::If(a, b, c) => Expression::If(boxed(a), boxed(b), boxed(c)),
        Expression::In(a, list) => {
            let a = boxed(a);
            Expression::In(a, list.iter().map(|e| *boxed(e)).collect())
        }
        Expression::Coalesce(list) => {
            Expression::Coalesce(list.iter().map(|e| *boxed(e)).collect())
        }
        Expression::FunctionCall(function, list) => {
            Expression::FunctionCall(function.clone(), list.iter().map(|e| *boxed(e)).collect())
        }
    }
}

/// What `arm` filters if it is what `first`, a basic graph pattern, has no solution for: `{ … FILTER NOT
/// EXISTS { first } }`, as the OWL 2 QL rewriting adds the solutions only it finds. Evaluation joins that
/// `EXISTS` ([`correlation_safe`]), so beside `first` in a union its rows are the ones to join.
pub(super) fn new_beside<'p>(
    arm: &'p GraphPattern,
    first: &GraphPattern,
) -> Option<&'p GraphPattern> {
    match arm {
        GraphPattern::Filter {
            expr: Expression::Not(exists),
            inner,
        } if matches!(first, GraphPattern::Bgp { .. })
            && matches!(&**exists, Expression::Exists(pattern) if **pattern == *first) =>
        {
            Some(inner)
        }
        _ => None,
    }
}

/// Keeps the rows of `solutions` that a row of `found` is compatible with, or the others if not `matching`.
fn keep_compatible(
    solutions: &mut Solutions,
    found: &Solutions,
    matching: bool,
) -> NativeResult<()> {
    let (lk, rk) = shared_columns(solutions, found);
    let (table, found) = (&mut solutions.table, &found.table);
    if has_undef(table, &lk) || has_undef(found, &rk) {
        // An unbound variable isn't put into the pattern: any value matches.
        let mask = compatible_mask(table, found, &lk, &rk, false)
            .map_err(crate::QueryEvaluationError::from)?;
        table.retain_mask(&mask.iter().map(|m| *m == matching).collect::<Vec<_>>());
        return Ok(());
    }
    match matching {
        true => semi_join_in_place(table, found, &lk, &rk),
        false => anti_join_in_place(table, found, &lk, &rk),
    }
    .map_err(crate::QueryEvaluationError::from)?;
    Ok(())
}

/// How deep in one another rows are tested in two parts ([`Context::by_names`]), for each name that only some of them have:
/// what is inside is evaluated twice then, so each level doubles it. Further in the rows are tested together, and one may
/// be missing.
const PARTED: usize = 10;

impl Context<'_> {
    /// The rows of `solutions` that none of `found` is compatible with.
    pub(super) fn not_among(
        &self,
        mut solutions: Solutions,
        found: &Solutions,
    ) -> NativeResult<Solutions> {
        let start = std::time::Instant::now();
        let input = solutions.table.len();
        keep_compatible(&mut solutions, found, false)?;
        if self.trace.is_some() {
            let detail = format!("the {} row(s) of the pattern before", found.table.len());
            let estimate = Some((input as f64 * 0.9).round() as u64);
            self.note("anti join", detail, estimate, solutions.table.len(), start);
        }
        Ok(solutions)
    }

    /// A variable no query can name, for a column the executor adds for itself (`what`, one
    /// word: [`nrese_sparql_syntax::internal::variable`]).
    pub(super) fn synthetic(&self, what: &str) -> Variable {
        let n = self.synthetic.get();
        self.synthetic.set(n + 1);
        nrese_sparql_syntax::internal::variable(what, n)
    }

    /// `solutions` (charged) with a boolean column for each `EXISTS` in `expression`, and
    /// the expression reading those columns instead; the columns are the last `count`,
    /// each charged before it is made, however many the expression holds
    /// ([`Self::drop_added`] releases them).
    pub(super) fn with_exists(
        &self,
        mut solutions: Solutions,
        expression: &Expression,
    ) -> NativeResult<(Solutions, Expression, usize)> {
        let mut patterns = Vec::new();
        let plain = split(expression, &mut patterns, &mut |_| self.synthetic("exists"));
        let yes = self.id(&Term::from(Literal::from(true)))?;
        let no = self.id(&Term::from(Literal::from(false)))?;
        for (variable, pattern) in &patterns {
            let mask = self.exists_mask(&solutions, pattern)?;
            let growth = mask.len().saturating_mul(8);
            solutions = self.reshaped(solutions, growth, |mut solutions| {
                let column = mask.iter().map(|&m| if m { yes } else { no }).collect();
                solutions.table.push_column(column);
                solutions.vars.push(variable.clone());
                solutions
            })?;
        }
        Ok((solutions, plain, patterns.len()))
    }

    /// Keeps the rows for which `EXISTS { pattern }` is `keep_matching`.
    pub(super) fn exists(
        &self,
        mut solutions: Solutions,
        pattern: &GraphPattern,
        keep_matching: bool,
    ) -> NativeResult<Solutions> {
        let start = std::time::Instant::now();
        let input = solutions.table.len();
        // EXPLAIN: how the EXISTS ran, with the filter's estimate (all rows for EXISTS,
        // nine in ten for NOT EXISTS, as `pushdown::selectivity` has it).
        let note = |operator: &str, detail: String, rows: usize| {
            if self.trace.is_some() {
                let kept = if keep_matching { 1.0 } else { 0.9 };
                let estimate = Some((input as f64 * kept).round() as u64);
                self.note(operator, detail, estimate, rows, start);
            }
        };
        let joined = if keep_matching {
            "semi join"
        } else {
            "anti join"
        };
        let (settled, parted) = self.by_names(&solutions, pattern);
        let pattern = settled.as_ref().unwrap_or(pattern);
        if parted.is_some() {
            let mask = self.exists_mask(&solutions, pattern)?;
            let kept: Vec<bool> = mask.iter().map(|m| *m == keep_matching).collect();
            solutions.table.retain_mask(&kept);
            note(
                joined,
                "EXISTS by the names a row has a value for".to_owned(),
                solutions.table.len(),
            );
            return Ok(solutions);
        }
        let (conjuncts, inner) = top_filters(pattern);
        // A pattern that draws is evaluated for each row it tests, as SPARQL's substitution
        // does: never once for all, nor once per distinct value.
        let per_row = self.draws_in(pattern);
        let correlated = !per_row
            && conjuncts
                .iter()
                .any(|c| !self.local(c, pattern) && self.reads_outer(c, &solutions));
        let mask = if correlated {
            self.exists_mask(&solutions, pattern)?
        } else {
            if puts_in(inner, per_row, &solutions.vars) {
                let mask = self.exists_substituted(&solutions, pattern, per_row)?;
                solutions
                    .table
                    .retain_mask(&mask.iter().map(|m| *m == keep_matching).collect::<Vec<_>>());
                let detail = match per_row {
                    true => "the pattern per row, as it draws",
                    false => "the pattern per distinct value of the row it reads",
                };
                note("exists per value", detail.to_owned(), solutions.table.len());
                return Ok(solutions);
            }
            // No row is left to test. The pattern is evaluated all the same where an `EXISTS` in it
            // has a `SERVICE`: that one's rows are the pattern's, so its requests are made, and
            // what is wrong with a vector search is told.
            let mut calls =
                |node: Node<'_>| matches!(node, Node::Pattern(GraphPattern::Service { .. }));
            if solutions.table.is_empty() && !pattern.find(&mut calls) {
                note(
                    joined,
                    "EXISTS not read: no row is left to test".to_owned(),
                    0,
                );
                return Ok(solutions);
            }
            // One evaluation, one semi- or anti-join. Only the shared variables' distinct
            // values matter: the pattern as a set over them (`sets`), which can make a
            // pattern a sorted group walk of its shared variable.
            let mut shared: Vec<Variable> = Vec::new();
            bound_variables(pattern, &mut shared);
            shared.retain(|v| solutions.column(v).is_some());
            // In GRAPH ?g the graph is a shared variable too, which the set would drop.
            let in_default = matches!(*self.graph.borrow(), GraphScope::Default);
            // A canonical read passes over no value: of many rows it would ask each.
            let each = self.snapshot.reads_canonically() && solutions.table.len() > ASKED_ROWS;
            let looked = match each {
                true => Looked::Not,
                false => self.looked_up(&solutions, pattern, Some(&shared))?,
            };
            let (how, found) = match looked {
                Looked::Found(found) => ("by index looks", Some(found)),
                Looked::Not if in_default && !self.as_written => {
                    let set = self.set_from(&solutions, pattern, &shared)?;
                    (set.as_ref().map_or("once", |_| "from the rows"), set)
                }
                _ => ("once", None),
            };
            let found = match found {
                Some(found) => found,
                None if self.as_written || shared.is_empty() || !in_default => {
                    self.eval(pattern)?
                }
                None => self.eval_set(pattern, &shared)?,
            };
            let shared = shared_columns(&solutions, &found).0;
            let names = shared.iter().map(|&c| solutions.vars[c].to_string());
            let names: Vec<String> = names.collect();
            let detail = format!(
                "EXISTS {how}, as a set of {} row(s) over {}",
                found.table.len(),
                names.join(" ")
            );
            keep_compatible(&mut solutions, &found, keep_matching)?;
            self.consumed(found);
            note(joined, detail, solutions.table.len());
            return Ok(solutions);
        };
        solutions
            .table
            .retain_mask(&mask.iter().map(|m| *m == keep_matching).collect::<Vec<_>>());
        let detail = "the pattern once, joined to the rows' distinct values".to_owned();
        note("correlated exists", detail, solutions.table.len());
        Ok(solutions)
    }

    /// The distinct values of the variables `rows` share with `pattern` for which it has a
    /// solution, each looked up in the index: what a semi- or anti-join of `rows` with
    /// `pattern` needs of it. It is to be evaluated instead where:
    ///
    /// - the rows aren't few against each triple pattern (by their number, before any value
    ///   is read), are too many to sort, or a shared variable is unbound in one. A look costs
    ///   what a scan or a group walk does for 30 to 75 statements: a third of the rows
    ///   [`Self::index_join`] allows;
    /// - it isn't triple patterns alone, or some names of these (another is its own then), each
    ///   read from one graph's index. (So it draws nothing and calls nothing.) Several must meet
    ///   in one shared variable and no other: then they hold together where each holds.
    ///
    /// A look ends at the first match, however many a value has. The values ascend, and a
    /// miss names the next one its triple pattern has ([`nrese_engine::ProbeCursor::seek`]):
    /// those before it are passed over, so a pattern with few distinct values takes few looks.
    ///
    /// `known`: the names they share, where the caller has them.
    pub(super) fn looked_up(
        &self,
        rows: &Solutions,
        pattern: &GraphPattern,
        known: Option<&[Variable]>,
    ) -> NativeResult<Looked> {
        let triples = match pattern {
            GraphPattern::Project { inner, .. } => &**inner,
            other => other,
        };
        let (GraphPattern::Bgp { patterns }, false) = (triples, self.as_written) else {
            return Ok(Looked::Not);
        };
        let few = |count: u64| self.index_join(rows.table.len().saturating_mul(3), count);
        // No triple pattern has more statements than the store.
        let all = self.snapshot.len_in(self.model);
        // An empty group binds nothing, so there is nothing to look for.
        if patterns.is_empty() || !few(all) || !sortable(rows.table.len()) {
            return Ok(Looked::Many);
        }
        // Nor beside rows that have none of its names: no count is asked for that.
        let mut named = known.is_some_and(|names| !names.is_empty());
        if known.is_none() {
            pattern.on_in_scope_variable(|v| named = named || rows.column(v).is_some());
        }
        if !named {
            return Ok(Looked::Many);
        }
        let start = std::time::Instant::now();
        let mut shared = Vec::new();
        // Each triple pattern with its count, and the places of the shared variables in it.
        let mut scans = Vec::with_capacity(patterns.len());
        let mut own: Vec<Variable> = Vec::new();
        for triple in patterns {
            if search::is_search(triple, patterns) || self.is_spatial(triple) {
                return Ok(Looked::Not);
            }
            let Some(scan) = self.scan_pattern(triple) else {
                return Ok(Looked::Many);
            };
            // Asked before any name is collected: most small patterns end here.
            let count = self.counted(&scan);
            if !few(count) {
                return Ok(Looked::Many);
            }
            if let Some(names) = known.filter(|_| scans.is_empty()) {
                shared.extend_from_slice(names);
            } else if scans.is_empty() {
                bound_variables(pattern, &mut shared);
                shared.retain(|v| rows.column(v).is_some());
            }
            let mut places = Vec::new();
            for (place, slot) in scan.slots.iter().enumerate() {
                let Slot::Var(v) = slot else { continue };
                match shared.iter().position(|s| s == v) {
                    Some(key) => places.push((place, key)),
                    None if own.contains(v) => return Ok(Looked::Not),
                    None => own.push(v.clone()),
                }
            }
            let one_graph = matches!(scan.slots[3], Slot::Const(_));
            if !one_graph || places.is_empty() || (patterns.len() > 1 && shared.len() > 1) {
                return Ok(Looked::Not);
            }
            scans.push((count, scan, places));
        }
        scans.sort_by_key(|&(count, ..)| count);
        let columns: Vec<usize> = shared.iter().filter_map(|v| rows.column(v)).collect();
        if columns.is_empty() || has_undef(&rows.table, &columns) {
            return Ok(Looked::Not);
        }
        // The rows' distinct values, ascending.
        let bytes = rows.table.len().saturating_mul(8 * columns.len());
        let mut keys = self.made(bytes, || {
            let copied = columns.iter().map(|&c| rows.table.column(c).to_vec());
            Ok(Solutions {
                vars: shared,
                table: IdTable::from_columns(copied.collect()),
                ordered: false,
            })
        })?;
        // The sort's scratch, then the mask in its place: a byte a value, less than the scratch.
        let refused = crate::QueryEvaluationError::MemoryLimit;
        let mut held = Reservation::new(&*self.budget);
        self.charge(&mut held, sort_scratch_bytes(&keys.table))?;
        keys.table.dedup();
        let asked = keys.table.len();
        held.resize(asked).map_err(refused)?;
        let mut mask = vec![false; asked];
        let mut cursors: Vec<_> = (scans.iter())
            .map(|_| self.snapshot.probe_cursor(self.model))
            .collect();
        // A canonical read looks a value up by its representative: the next value it names
        // says nothing of the values after this one.
        let passes_over = columns.len() == 1 && !self.snapshot.reads_canonically();
        let (mut row, mut looks) = (0, 0usize);
        while row < asked {
            let mut next = 0;
            mask[row] = true;
            for ((_, scan, places), cursor) in scans.iter_mut().zip(&mut cursors) {
                if looks.is_multiple_of(1024) {
                    self.check()?;
                }
                looks += 1;
                #[cfg(test)]
                super::graph_tests::checkpoint();
                for &(place, key) in places.iter() {
                    scan.slots[place] = Slot::Const(TermId::from_raw(keys.table.get(row, key)));
                }
                let quad = scan.quad_pattern();
                let seek = match places[..] {
                    [(place, _)] => cursor.seek(&quad, place),
                    _ if cursor.exists(&quad) => Seek::Found,
                    _ => Seek::Missing,
                };
                match seek {
                    Seek::Found => continue,
                    Seek::Next(value) => next = value,
                    Seek::Exhausted => next = UNDEF,
                    Seek::Missing => {}
                }
                mask[row] = false;
                break;
            }
            row += 1;
            if passes_over {
                row += keys.table.column(0)[row..].partition_point(|&value| value < next);
            }
        }
        // What a read was refused shows here: it may have ended early.
        self.check()?;
        keys.table.retain_mask(&mask);
        if self.trace.is_some() {
            let detail = format!("{pattern} | {asked} values, {looks} looks");
            self.note(
                "index look",
                detail,
                Some(asked as u64),
                keys.table.len(),
                start,
            );
        }
        Ok(Looked::Found(keys))
    }

    /// Whether a top filter conjunct of `pattern` reads only variables that the filtered
    /// pattern binds: it can run before the join with the outer solutions.
    fn local(&self, conjunct: &Expression, pattern: &GraphPattern) -> bool {
        let (_, inner) = top_filters(pattern);
        let certain = pushdown::certain(inner);
        deep_variables(conjunct).iter().all(|v| certain.contains(v))
    }

    fn reads_outer(&self, conjunct: &Expression, solutions: &Solutions) -> bool {
        deep_variables(conjunct)
            .iter()
            .any(|v| solutions.column(v).is_some())
    }

    /// Per row of `solutions`, whether `EXISTS { pattern }` holds, by substitution
    /// ([`super::substitute`]): the pattern with the row's values put in, evaluated once
    /// per distinct value of the outer variables it mentions, or once per row if `per_row`.
    fn exists_substituted(
        &self,
        solutions: &Solutions,
        pattern: &GraphPattern,
        per_row: bool,
    ) -> NativeResult<Vec<bool>> {
        let visible = mentioned(pattern);
        let columns: Vec<(usize, Variable)> = solutions
            .vars
            .iter()
            .enumerate()
            .filter(|(_, v)| visible.contains(v))
            .map(|(i, v)| (i, v.clone()))
            .collect();
        // Under `GRAPH ?g` evaluated for all graphs at once, each row's graph is its `?g`:
        // the pattern holds or not in that graph, not in any.
        let graph_column = match &*self.graph.borrow() {
            GraphScope::Variable(v) => solutions.column(v),
            _ => None,
        };
        let mut answers: HashMap<Vec<u64>, bool> = HashMap::new();
        let mut mask = Vec::with_capacity(solutions.table.len());
        for row in 0..solutions.table.len() {
            self.check()?;
            let mut key: Vec<u64> = columns
                .iter()
                .map(|(c, _)| solutions.table.get(row, *c))
                .collect();
            let graph = graph_column
                .map(|c| solutions.table.get(row, c))
                .filter(|&id| id != UNDEF);
            key.push(graph.unwrap_or(UNDEF));
            if let Some(&holds) = answers.get(&key).filter(|_| !per_row) {
                mask.push(holds);
                continue;
            }
            let mut terms = HashMap::new();
            for ((_, variable), &id) in columns.iter().zip(&key) {
                if id == UNDEF {
                    continue;
                }
                if let Some(term) = self.term(id) {
                    if let Term::BlankNode(b) = &term {
                        self.register_alias(
                            nrese_sparql_syntax::internal::blank_constant(b.as_str()).as_str(),
                            id,
                        );
                    }
                    terms.insert(variable.clone(), term);
                }
            }
            let substituted = super::substitute::Values::new(self, &terms)?.pattern(pattern);
            self.check_scoped_operators(&substituted)?;
            let found = match graph {
                Some(id) => self.in_graph(
                    GraphScope::Named(nrese_engine::TermId::from_raw(id)),
                    &substituted,
                )?,
                None => self.eval(&substituted)?,
            };
            let holds = !found.table.is_empty();
            self.consumed(found);
            if !per_row {
                answers.insert(key, holds);
            }
            mask.push(holds);
        }
        Ok(mask)
    }

    /// Which triples are one search is what an `EXISTS` says with a row's values in it, and the rewriting leaves
    /// names it holds together apart ([`search::hold`]). So `pattern` with one name for those that every row has a
    /// value for, if there are any; and a column of such a name that only some have one in: those rows are tested apart.
    fn by_names(
        &self,
        solutions: &Solutions,
        pattern: &GraphPattern,
    ) -> (Option<GraphPattern>, Option<usize>) {
        let (mut every, mut some) = (HashSet::new(), None);
        let held = match self.as_written {
            true => super::search::held_names(pattern),
            false => Default::default(),
        };
        for name in held {
            let Some(column) = solutions.column(&name) else {
                continue;
            };
            let ids = solutions.table.column(column).iter();
            match ids.filter(|&&id| id != UNDEF).count() {
                0 => {}
                bound if bound == solutions.table.len() => {
                    every.insert(name);
                }
                _ => some = some.or(Some(column)),
            }
        }
        let settled = (!every.is_empty()).then(|| {
            let mut settled = pattern.clone();
            // One look into the index: without a `sameAs` statement a node has one name.
            let stated = |same| self.snapshot.estimate_in(self.model, &same) > 0;
            let equal = super::equality::same_as(&self.snapshot).is_some_and(stated);
            let made: &dyn Fn() -> Variable = &|| self.synthetic("name");
            let made = equal.then_some(made);
            super::search::settle(NodeMut::Pattern(&mut settled), &every, made);
            settled
        });
        (settled, some)
    }

    /// Per row of `solutions`, whether `EXISTS { pattern }` holds.
    pub(super) fn exists_mask(
        &self,
        solutions: &Solutions,
        pattern: &GraphPattern,
    ) -> NativeResult<Vec<bool>> {
        if solutions.table.is_empty() {
            return Ok(Vec::new());
        }
        let (settled, parted) = self.by_names(solutions, pattern);
        let pattern = settled.as_ref().unwrap_or(pattern);
        let deep = self.parted.get();
        if parted.is_some() && deep >= PARTED {
            self.too_deep.set(true);
        } else if let Some(column) = parted {
            self.parted.set(deep + 1);
            let ids = solutions.table.column(column);
            let bound: Vec<bool> = ids.iter().map(|&id| id != UNDEF).collect();
            let mut mask = vec![false; bound.len()];
            for side in [true, false] {
                let own: Vec<bool> = bound.iter().map(|&bound| bound == side).collect();
                let mut table = solutions.table.clone();
                table.retain_mask(&own);
                let vars = solutions.vars.clone();
                let part = self.produced(Solutions {
                    vars,
                    table,
                    ordered: false,
                })?;
                let mut holds = self.exists_mask(&part, pattern)?.into_iter();
                self.consumed(part);
                for (row, _) in own.iter().enumerate().filter(|(_, own)| **own) {
                    mask[row] = holds.next().expect("one for each row");
                }
            }
            self.parted.set(deep);
            return Ok(mask);
        }
        let (conjuncts, inner) = top_filters(pattern);
        let per_row = self.draws_in(pattern);
        if puts_in(inner, per_row, &solutions.vars) {
            return self.exists_substituted(solutions, pattern, per_row);
        }
        let (local, correlated): (Vec<&Expression>, Vec<&Expression>) = conjuncts
            .into_iter()
            .partition(|c| self.local(c, pattern) || !self.reads_outer(c, solutions));
        if correlated.is_empty() {
            let found = match self.looked_up(solutions, pattern, None)? {
                Looked::Found(found) => found,
                _ => self.eval(pattern)?,
            };
            let (lk, rk) = shared_columns(solutions, &found);
            let mask = compatible_mask(&solutions.table, &found.table, &lk, &rk, false)
                .map_err(crate::QueryEvaluationError::from)?;
            self.consumed(found);
            return Ok(mask);
        }
        let mut found = self.eval(inner)?;
        for conjunct in local {
            found = self.filter(found, conjunct)?;
        }
        // The outer values the pattern and the correlated filters read, each set once.
        let mut read = Vec::new();
        for conjunct in &correlated {
            for v in deep_variables(conjunct) {
                if !read.contains(&v) {
                    read.push(v);
                }
            }
        }
        let keys: Vec<usize> = solutions
            .vars
            .iter()
            .enumerate()
            .filter(|(_, v)| found.column(v).is_some() || read.contains(v))
            .map(|(i, _)| i)
            .collect();
        let mut index: HashMap<Vec<u64>, u64> = HashMap::new();
        let mut key_of_row = Vec::with_capacity(solutions.table.len());
        let mut distinct = IdTable::new(keys.len() + 1);
        let mut row = vec![0u64; keys.len() + 1];
        for r in 0..solutions.table.len() {
            let key: Vec<u64> = keys.iter().map(|&c| solutions.table.get(r, c)).collect();
            let next = index.len() as u64;
            let id = *index.entry(key).or_insert_with_key(|key| {
                row[..keys.len()].copy_from_slice(key);
                row[keys.len()] = next;
                distinct.push_row(&row);
                next
            });
            key_of_row.push(id);
        }
        let key_variable = self.synthetic("exists-key");
        let mut vars: Vec<Variable> = keys.iter().map(|&c| solutions.vars[c].clone()).collect();
        vars.push(key_variable.clone());
        let distinct = self.produced(Solutions {
            vars,
            table: distinct,
            ordered: false,
        })?;
        let mut joined = self.join(distinct, found)?;
        for conjunct in correlated {
            joined = self.filter(joined, conjunct)?;
        }
        let column = joined.column(&key_variable).expect("the key column");
        let mut holds = vec![false; index.len()];
        for &id in joined.table.column(column) {
            holds[id as usize] = true;
        }
        self.consumed(joined);
        Ok(key_of_row.iter().map(|&id| holds[id as usize]).collect())
    }

    /// `OPTIONAL { right } FILTER(expression)` where the condition holds an `EXISTS`: the
    /// compatible pairs, the condition (with its `EXISTS` evaluated on each pair) keeps
    /// some, and a left row none is kept for appears once with the right side unbound.
    pub(super) fn left_join_with_exists(
        &self,
        left: Solutions,
        right: Solutions,
        expression: &Expression,
    ) -> NativeResult<Solutions> {
        let ordered = left.ordered;
        let rows = left.table.len();
        let row_variable = self.synthetic("left-row");
        // The row numbers' column, charged before it is made: `numbered` is consumed as
        // the charged table it is.
        let numbered = self.reshaped(left, rows.saturating_mul(8), |mut numbered| {
            numbered.table.push_column((0..rows as u64).collect());
            numbered.vars.push(row_variable.clone());
            numbered
        })?;
        let (lk, rk) = shared_columns(&numbered, &right);
        let vars = super::joined_vars(&numbered, &right, &rk);
        let pairs = self.within_rows(vars.len(), |limit| {
            outer_join_with_undef(&numbered.table, &right.table, &lk, &rk, None, false, limit)
        })?;
        self.consumed(right);
        let pairs = self.produced(Solutions {
            vars,
            table: pairs,
            ordered: false,
        })?;
        let (mut pairs, plain, added) = self.with_exists(pairs, expression)?;
        let mask = self.filter_mask(&pairs, &plain)?;
        pairs.table.retain_mask(&mask);
        // The pairs' columns: the left's, the row number, the right's payload, then the
        // EXISTS columns; the output drops the last three kinds' extras.
        let row_column = numbered.vars.len() - 1;
        let width = pairs.vars.len() - added;
        let mut matched = vec![false; rows];
        for &r in pairs.table.column(row_column) {
            matched[r as usize] = true;
        }
        // The kept pairs, in left order, with the left rows none was kept for in between.
        let mut out = IdTable::new(width - 1);
        let mut line = vec![UNDEF; width - 1];
        let mut next = 0;
        let mut unmatched_before = |upto: usize, out: &mut IdTable, line: &mut [u64]| {
            while next < upto {
                if !matched[next] {
                    line.fill(UNDEF);
                    for (c, value) in line.iter_mut().enumerate().take(row_column) {
                        *value = numbered.table.get(next, c);
                    }
                    out.push_row(line);
                }
                next += 1;
            }
        };
        for p in 0..pairs.table.len() {
            unmatched_before(pairs.table.get(p, row_column) as usize, &mut out, &mut line);
            for (c, value) in line.iter_mut().enumerate() {
                let source = if c < row_column { c } else { c + 1 };
                *value = pairs.table.get(p, source);
            }
            out.push_row(&line);
        }
        unmatched_before(rows, &mut out, &mut line);
        let vars: Vec<Variable> = pairs.vars[..width]
            .iter()
            .filter(|v| **v != row_variable)
            .cloned()
            .collect();
        self.consumed(pairs);
        self.consumed(numbered);
        debug_assert_eq!(vars.len(), width - 1);
        self.produced(Solutions {
            vars,
            table: out,
            ordered,
        })
    }
}
