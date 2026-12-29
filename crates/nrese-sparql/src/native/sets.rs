//! Evaluation for consumers that ignore duplicate rows: `SELECT DISTINCT`, and groups whose
//! aggregates are all `DISTINCT`, `MIN`, `MAX` or `SAMPLE`.
//!
//! Two things follow from "duplicates don't count", and both keep intermediate results
//! small where a join multiplies rows that the consumer would merge again.
//!
//! **Sets through the joins** ([`Context::eval_set`]). Every operator keeps only the
//! variables something above it reads, and drops the duplicate rows that leaves, before
//! its result is joined further. `?p :date ?d BIND(YEAR(?d) AS ?y)` with 300 dates in 10
//! years hands 10 rows to the next join, not 300.
//!
//! In a basic graph pattern, a triple pattern whose other variables nothing else reads
//! (`?x :games ?games` when only `?games` is needed) stands for the distinct values of the
//! one it shares, which a group walk over the index lists without reading its matches
//! ([`Context::bgp_set`]): the 51 games of 270 k participations, not the participations.
//!
//! **Aggregates per OPTIONAL branch** ([`Context::group_detached`]). In
//!
//! ```sparql
//! SELECT ?p (COUNT(DISTINCT ?doc) AS ?docs) (GROUP_CONCAT(DISTINCT ?place) AS ?places)
//! WHERE { ?p a :Person OPTIONAL { ?p :in ?doc } OPTIONAL { ?p :at ?place } }
//! GROUP BY ?p
//! ```
//!
//! the two OPTIONALs know nothing of each other, and evaluated as written each person has
//! documents × places rows. An OPTIONAL is *detached* if its variables feed aggregates
//! only (no group key, no other OPTIONAL, and no aggregate that also reads another
//! detached OPTIONAL) and it joins on variables that are bound in every row (on a
//! variable that may be unbound it would bind it, which changes the row). The rest is the
//! *core*. The groups and the core's aggregates come
//! from the core alone; each detached OPTIONAL is joined to the core's distinct rows by
//! itself, and its aggregates are computed from that. A `HAVING` conjunct over group keys
//! and core aggregates is applied before the detached OPTIONALs are read, so they are
//! read for the surviving groups only.
//!
//! Why that is the same result: a left join never removes or changes a row of its left
//! side, so every row of `core ⟕ branch` appears in the full join, extended by the other
//! branches, at least once; and the aggregate ignores how often.
//!
//! Row order: duplicates are dropped keeping first occurrences, so the order-dependent
//! results (`GROUP_CONCAT`, `SAMPLE`, the first of equal `MIN`/`MAX`) come out as they do
//! from the full join.

use nrese_exec::{IdTable, Reservation, UNDEF};
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{
    AggregateExpression, AggregateFunction, Expression, GraphPattern,
};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};

use super::{
    Context, NativeResult, Solutions, as_path, bound_variables, exists, expression_variables,
    pushdown, search, triple_variables, vectors,
};
use crate::QueryEvaluationError;

/// Whether `part` is a vector search or a call whose endpoint the rows beside it name: alone, the one
/// ranks every vector there is and the other has no endpoint.
fn asks_its_rows(part: &GraphPattern) -> bool {
    matches!(part, GraphPattern::Service { name, .. }
        if matches!(name, NamedNodePattern::Variable(_)) || vectors::is_search(name))
}

/// Whether the OPTIONAL `right` of `left` does, or is a call to one endpoint beside a search in `left`, which leaves
/// it few rows: alone, it is asked for all it has.
fn asks_for_the_left(left: &GraphPattern, right: &GraphPattern) -> bool {
    asks_its_rows(right) || matches!(right, GraphPattern::Service { .. }) && pushdown::ranks(left)
}

/// Whether `pattern` joins such a part, or braces with a search, which then isn't evaluated apart from the
/// others: its rows are those of the query that keeps duplicates.
fn joins_a_search(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Join { inputs } => {
            (inputs.iter()).any(|p| asks_its_rows(p) || pushdown::ranks(p))
        }
        GraphPattern::LeftJoin { left, right, .. } => asks_for_the_left(left, right),
        _ => false,
    }
}

/// The variables each aggregate reads, if none of the aggregates counts duplicate rows.
pub(super) fn insensitive_arguments(
    aggregates: &[(Variable, AggregateExpression)],
) -> Option<Vec<Vec<Variable>>> {
    aggregates
        .iter()
        .map(|(_, aggregate)| match aggregate {
            AggregateExpression::FunctionCall {
                name,
                expr,
                distinct,
            } if (*distinct
                || matches!(
                    name,
                    AggregateFunction::Min | AggregateFunction::Max | AggregateFunction::Sample
                ))
                && !pushdown::per_solution(expr) =>
            {
                Some(expression_variables(expr))
            }
            _ => None,
        })
        .collect()
}

/// Whether `pattern` combines patterns, so that evaluating it as a set can save work.
pub(super) fn joins(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Join { .. } | GraphPattern::LeftJoin { .. } | GraphPattern::Union { .. } => {
            true
        }
        GraphPattern::Extend { inner, .. } | GraphPattern::Filter { inner, .. } => joins(inner),
        _ => false,
    }
}

/// The variables whose columns `pattern`'s solutions carry: those in scope (SPARQL 1.1
/// §18.2.1), and the blank nodes of its triple patterns and path ends, which the executor
/// evaluates as variables ([`triple_variables`]). Inputs of a join share a blank node where
/// the parser split one group's triples (around a path, `[ ]` or a `FILTER`); it is then a
/// join key like a shared variable. Walks the shapes the in-scope walk walks, and stops
/// where it stops: the blank nodes under a subquery, a `GROUP BY` or `VALUES` stay theirs.
/// It also stops at `SERVICE`: the endpoint answers the variables in scope, and a blank
/// node of the remote pattern comes back as no column.
pub(super) fn scope_with_blank_nodes(pattern: &GraphPattern) -> Vec<Variable> {
    let mut variables = in_scope(pattern);
    add_blank_nodes(pattern, &mut variables);
    variables
}

/// The variables in scope (SPARQL 1.1 §18.2.1), blank nodes left out. Every choice of a
/// route takes this set; only the columns a join keeps take [`scope_with_blank_nodes`].
pub(super) fn in_scope(pattern: &GraphPattern) -> Vec<Variable> {
    let mut variables = Vec::new();
    bound_variables(pattern, &mut variables);
    variables
}

fn add_blank_nodes(pattern: &GraphPattern, to: &mut Vec<Variable>) {
    fn term(t: &TermPattern, to: &mut Vec<Variable>) {
        match t {
            TermPattern::BlankNode(b) => add(to, [internal::blank_variable(b)]),
            TermPattern::Triple(triple) => {
                term(&triple.subject, to);
                term(&triple.object, to);
            }
            TermPattern::NamedNode(_) | TermPattern::Literal(_) | TermPattern::Variable(_) => {}
        }
    }
    match pattern {
        GraphPattern::Bgp { patterns } => {
            for triple in patterns {
                term(&triple.subject, to);
                term(&triple.object, to);
            }
        }
        GraphPattern::Path {
            subject, object, ..
        } => {
            term(subject, to);
            term(object, to);
        }
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            for input in inputs {
                add_blank_nodes(input, to);
            }
        }
        GraphPattern::LeftJoin { left, right, .. } | GraphPattern::Lateral { left, right } => {
            add_blank_nodes(left, to);
            add_blank_nodes(right, to);
        }
        GraphPattern::Minus { left, .. } => add_blank_nodes(left, to),
        GraphPattern::Graph { inner, .. }
        | GraphPattern::Extend { inner, .. }
        | GraphPattern::Filter { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. } => add_blank_nodes(inner, to),
        GraphPattern::Group { .. }
        | GraphPattern::Values { .. }
        | GraphPattern::Project { .. }
        | GraphPattern::Service { .. } => {}
    }
}

fn add(to: &mut Vec<Variable>, variables: impl IntoIterator<Item = Variable>) {
    for variable in variables {
        if !to.contains(&variable) {
            to.push(variable);
        }
    }
}

pub(super) fn shares(a: &[Variable], b: &[Variable]) -> bool {
    a.iter().any(|v| b.contains(v))
}

/// The group a row belongs to, as a column next to the row's values. No variable of a
/// query can have this name.
fn group_column() -> Variable {
    nrese_sparql_syntax::internal::variable("group", "of the row")
}

impl Context<'_> {
    /// The columns of `solutions` that `needed` names, without duplicate rows (the first
    /// of each stays, in order).
    fn distinct_on(&self, solutions: Solutions, needed: &[Variable]) -> NativeResult<Solutions> {
        let kept: Vec<usize> = (0..solutions.vars.len())
            .filter(|&column| needed.contains(&solutions.vars[column]))
            .collect();
        self.reshaped(solutions, 0, |solutions| {
            let rows = solutions.table.len();
            let vars = kept.iter().map(|&c| solutions.vars[c].clone()).collect();
            let ordered = solutions.ordered;
            let table = if kept.is_empty() {
                drop(solutions);
                // No column left: one row if there was any.
                IdTable::from_rows(0, std::iter::repeat_n(&[][..], rows.min(1)))
            } else {
                let mut table = solutions.table.project(&kept);
                table.dedup_preserving_order();
                table
            };
            Solutions {
                vars,
                table,
                ordered,
            }
        })
    }

    /// The solutions of `pattern` for a consumer that reads only `needed` and ignores
    /// duplicate rows: those variables' columns, each row once.
    pub(super) fn eval_set(
        &self,
        pattern: &GraphPattern,
        needed: &[Variable],
    ) -> NativeResult<Solutions> {
        let solutions = match pattern {
            _ if joins_a_search(pattern) => self.eval(pattern)?,
            // Paths joined to triple patterns: ordered with them (`path_joins`).
            GraphPattern::Join { .. }
                if !self.as_written && super::path_joins::PathJoin::of(pattern).is_some() =>
            {
                self.eval(pattern)?
            }
            GraphPattern::Join { inputs } => {
                // Each input keeps what the consumer reads and what it shares with any other
                // input: the order the inputs are joined in isn't known in advance.
                let scopes: Vec<Vec<Variable>> =
                    inputs.iter().map(scope_with_blank_nodes).collect();
                let mut keep = needed.to_vec();
                for (i, scope) in scopes.iter().enumerate() {
                    let other = |v: &&Variable| {
                        (scopes.iter().enumerate()).any(|(j, s)| j != i && s.contains(*v))
                    };
                    add(&mut keep, scope.iter().filter(other).cloned());
                }
                // The first input that isn't a path, with the paths before it followed from
                // what it binds; the rest by the join rule (`fold_inputs`), a path from the
                // rows so far.
                let first = inputs
                    .iter()
                    .position(|input| as_path(input).is_none())
                    .unwrap_or(0);
                let mut rows = match inputs.get(first) {
                    Some(input) => self.eval_set(input, &keep)?,
                    None => self.unit()?,
                };
                for path in inputs[..first].iter().filter_map(as_path) {
                    let reached = self.path_from(&rows, &path)?;
                    rows = self.join(reached, rows)?;
                }
                let waiting = (first + 1..inputs.len()).collect();
                let step = |rows: Solutions, input: &GraphPattern| match as_path(input) {
                    Some(path) => {
                        let reached = self.path_from(&rows, &path)?;
                        self.join(rows, reached)
                    }
                    None => {
                        let other = self.eval_set(input, &keep)?;
                        self.join(rows, other)
                    }
                };
                let alone = |part: &GraphPattern| self.eval_set(part, &keep);
                self.fold_inputs(rows, inputs, waiting, self.fixed(inputs), step, alone)?
            }
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } if !expression.as_ref().is_some_and(pushdown::per_solution) => {
                let (left_scope, right_scope) =
                    (scope_with_blank_nodes(left), scope_with_blank_nodes(right));
                let mut keep = needed.to_vec();
                add(
                    &mut keep,
                    left_scope.into_iter().filter(|v| right_scope.contains(v)),
                );
                add(&mut keep, expression.iter().flat_map(expression_variables));
                let left = self.eval_set(left, &keep)?;
                let right = match as_path(right) {
                    Some(path) => self.path_from(&left, &path)?,
                    None => self.eval_set(right, &keep)?,
                };
                self.left_join(left, right, expression.as_ref())?
            }
            GraphPattern::Union { inputs } => {
                let mut rows: Option<Solutions> = None;
                for input in inputs {
                    let next = self.eval_set(input, needed)?;
                    rows = Some(match rows.take() {
                        Some(before) => self.union(before, next)?,
                        None => next,
                    });
                }
                rows.unwrap_or_else(|| Solutions {
                    vars: needed.to_vec(),
                    table: IdTable::new(needed.len()),
                    ordered: false,
                })
            }
            // A value per row (RAND, BNODE, ...) differs between rows that are otherwise
            // duplicates: such a BIND or FILTER sees every row.
            GraphPattern::Extend { inner, bindings }
                if !bindings.iter().any(|(_, e)| pushdown::per_solution(e)) && joins(inner) =>
            {
                // From the last: a binding nothing reads is left out (a BIND neither adds
                // nor removes rows), and one that is read needs what it reads.
                let mut keep = needed.to_vec();
                let mut read = vec![false; bindings.len()];
                for (i, (variable, expression)) in bindings.iter().enumerate().rev() {
                    if keep.contains(variable) {
                        read[i] = true;
                        add(&mut keep, expression_variables(expression));
                    }
                }
                let mut solutions = self.eval_set(inner, &keep)?;
                for ((variable, expression), read) in bindings.iter().zip(read) {
                    if read {
                        solutions = self.extend(solutions, variable, expression, 0)?;
                    }
                }
                solutions
            }
            GraphPattern::Filter { expr, inner }
                if !pushdown::per_solution(expr) && joins(inner) && !joins_a_search(inner) =>
            {
                let mut keep = needed.to_vec();
                add(&mut keep, expression_variables(expr));
                let solutions = self.eval_set(inner, &keep)?;
                self.filter(solutions, expr)?
            }
            GraphPattern::Bgp { patterns } if !self.as_written => {
                match self.bgp_set(patterns, needed)? {
                    Some(solutions) => solutions,
                    None => self.eval(pattern)?,
                }
            }
            other => self.eval(other)?,
        };
        self.distinct_on(solutions, needed)
    }

    /// A BGP as a set over `needed`, from one triple pattern that has exactly one variable
    /// something else reads, in the place its index lists next: that pattern gives the
    /// distinct values of the variable by a group walk, and the other patterns join to
    /// them (as matches or as probes). `None` where no pattern qualifies. Not a text search
    /// or a GeoSPARQL relation computed from geometries: their matches aren't in the index.
    pub(super) fn bgp_set(
        &self,
        patterns: &[TriplePattern],
        needed: &[Variable],
    ) -> NativeResult<Option<Solutions>> {
        // Readers of a variable: the patterns that hold it, and the consumer if it needs it.
        let readers = |v: &Variable| {
            patterns
                .iter()
                .filter(|p| triple_variables(p).contains(v))
                .count()
                + usize::from(needed.contains(v))
        };
        for (i, triple) in patterns.iter().enumerate() {
            if search::is_search(triple, patterns) || self.is_spatial(triple) {
                continue;
            }
            let Some(scan) = self.scan_pattern(triple) else {
                continue;
            };
            if scan.merged() || !scan.in_default_graph() || scan.repeats_variable() {
                continue;
            }
            let vars = scan.vars();
            let shared: Vec<&Variable> = vars.iter().filter(|v| readers(v) > 1).collect();
            let ([kept], true) = (shared.as_slice(), vars.len() > 1) else {
                continue;
            };
            let Some(position) = (0..3).find(|&c| scan.slots[c].is_var(kept)) else {
                continue;
            };
            let permutation = scan.permutation_for(Some(kept));
            if scan.first_free(permutation) != Some(position) {
                continue;
            }
            let start = std::time::Instant::now();
            // The groups charged as they are found ([`Snapshot::group_counts_in`]).
            let Some(groups) = self
                .snapshot
                .group_counts_in(self.model, &scan.quad_pattern(), permutation, &self.budget)
                .map_err(QueryEvaluationError::MemoryLimit)?
            else {
                continue;
            };
            if self.trace.is_some() {
                let detail = format!("distinct {kept} of {triple}");
                let count = self.snapshot.estimate_in(self.model, &scan.quad_pattern());
                let estimate = Some(self.distinct(&scan, kept, count));
                self.note("group walk", detail, estimate, groups.len(), start);
            }
            // The column at once: a row at a time cost as much as the walk (DBpedia q13,
            // 363 k subjects). Charged before it is made: one id a group.
            let column_bytes = groups.len().saturating_mul(size_of::<u64>());
            let values = self.made(column_bytes, || {
                let table =
                    IdTable::from_columns(vec![groups.iter().map(|(id, _)| id.raw()).collect()]);
                Ok(Solutions {
                    vars: vec![(*kept).clone()],
                    table: table.assume_sorted_by(vec![0]),
                    ordered: false,
                })
            })?;
            // Only their column is read from here on: the other patterns have the groups' room.
            drop(groups);
            let rest: Vec<TriplePattern> = patterns
                .iter()
                .enumerate()
                .filter(|&(j, _)| j != i)
                .map(|(_, p)| p.clone())
                .collect();
            if rest.is_empty() {
                return Ok(Some(values));
            }
            return Ok(Some(self.bgp_from(values, &rest, &mut Vec::new())?));
        }
        Ok(None)
    }

    /// A group whose aggregates ignore duplicates (`arguments`: the variables each reads),
    /// with the OPTIONALs that feed aggregates only evaluated apart from the rest (the
    /// module's documentation says when and why). `None` if no OPTIONAL can be detached.
    /// `having` is the group's `HAVING`: its conjuncts over keys and core aggregates are
    /// applied here (the caller still applies all of it).
    pub(super) fn group_detached(
        &self,
        inner: &GraphPattern,
        variables: &[Variable],
        aggregates: &[(Variable, AggregateExpression)],
        arguments: &[Vec<Variable>],
        having: Option<&Expression>,
    ) -> NativeResult<Option<Solutions>> {
        // The chain of OPTIONALs on top of the group's pattern, in the order they apply.
        let (mut branches, mut asks) = (Vec::new(), Vec::new());
        let mut base = inner;
        while let GraphPattern::LeftJoin {
            left,
            right,
            expression,
        } = base
        {
            branches.push((&**right, expression.as_ref()));
            asks.push(asks_for_the_left(left, right));
            base = left;
        }
        branches.reverse();
        asks.reverse();
        // What each OPTIONAL reads (its pattern's variables, its condition's, those in an EXISTS too, and
        // the one that names its endpoint) and what it introduces.
        let mut scope = in_scope(base);
        // An OPTIONAL that shares a variable which may be unbound on its left binds it
        // where it is: it changes rows, and stays in the core.
        let certain = pushdown::certain(base);
        let (mut reads, mut introduces, mut joins_bound) = (Vec::new(), Vec::new(), Vec::new());
        for (right, expression) in &branches {
            let mut read = in_scope(right);
            let new: Vec<Variable> = read
                .iter()
                .filter(|v| !scope.contains(v))
                .cloned()
                .collect();
            joins_bound.push(read.iter().all(|v| new.contains(v) || certain.contains(v)));
            add(
                &mut read,
                expression.iter().flat_map(|e| exists::deep_variables(e)),
            );
            if let GraphPattern::Service { name, .. } = right
                && let NamedNodePattern::Variable(endpoint) = name
            {
                add(&mut read, [endpoint.clone()]);
            }
            add(&mut scope, new.iter().cloned());
            reads.push(read);
            introduces.push(new);
        }
        let mut detached: Vec<bool> = (0..branches.len())
            .map(|i| {
                let read = || arguments.iter().any(|a| shares(&introduces[i], a));
                !(asks[i] && read())
                    && !introduces[i].is_empty()
                    && joins_bound[i]
                    && !shares(&introduces[i], variables)
                    && !branches[i].1.is_some_and(pushdown::per_solution)
                    && (i + 1..branches.len()).all(|j| !shares(&introduces[i], &reads[j]))
            })
            .collect();
        // An aggregate over two detached OPTIONALs needs their product: both stay.
        for argument in arguments {
            let touched: Vec<usize> = (0..branches.len())
                .filter(|&i| detached[i] && shares(&introduces[i], argument))
                .collect();
            if touched.len() > 1 {
                touched.into_iter().for_each(|i| detached[i] = false);
            }
        }
        if !detached.contains(&true) {
            return Ok(None);
        }
        let branch_of = |argument: &[Variable]| {
            (0..branches.len()).find(|&i| detached[i] && shares(&introduces[i], argument))
        };

        // The core: the pattern without the detached OPTIONALs, as a set over the group
        // keys, the core's aggregate arguments, and what the detached OPTIONALs join on.
        let mut core = base.clone();
        for (i, (right, expression)) in branches.iter().enumerate() {
            if !detached[i] {
                core = GraphPattern::LeftJoin {
                    left: Box::new(core),
                    right: Box::new((*right).clone()),
                    expression: expression.cloned(),
                };
            }
        }
        let mut needed = variables.to_vec();
        for (i, read) in reads.iter().enumerate() {
            if detached[i] {
                add(
                    &mut needed,
                    read.iter().filter(|v| !introduces[i].contains(v)).cloned(),
                );
            }
        }
        for argument in arguments {
            let from = branch_of(argument);
            add(
                &mut needed,
                argument
                    .iter()
                    .filter(|v| from.is_none_or(|i| !introduces[i].contains(v)))
                    .cloned(),
            );
        }
        let start = std::time::Instant::now();
        let core_estimate = match self.trace {
            Some(_) => self.estimate_rows(&core),
            None => None,
        };
        let core = self.eval_set(&core, &needed)?;
        if self.trace.is_some() {
            let detail = format!(
                "the pattern without {} detached OPTIONAL(s), as a set",
                detached.iter().filter(|d| **d).count()
            );
            self.note("group core", detail, core_estimate, core.table.len(), start);
        }

        // The groups, from the core.
        let (groups, positions) = super::aggregate::groups_of(&core, variables)?;
        let group_count = groups.len();
        let members_of = |group_of: &mut dyn Iterator<Item = usize>| {
            let mut members: Vec<Vec<usize>> = vec![Vec::new(); group_count];
            for (row, group) in group_of.enumerate() {
                members[group].push(row);
            }
            members
        };
        // Aggregates in the caller's order; each column is filled by the part that
        // computes it, charged before (to `held`), however many the query names.
        let mut held = Reservation::new(&*self.budget);
        // Declared after `held`: dropped before it.
        let mut values: Vec<Option<Vec<u64>>> = vec![None; aggregates.len()];
        let compute = |solutions: &Solutions,
                       members: &[Vec<usize>],
                       selected: &[usize],
                       held: &mut Reservation<&nrese_exec::Budget>,
                       values: &mut Vec<Option<Vec<u64>>>|
         -> NativeResult<()> {
            for &a in selected {
                self.charge(held, group_count.saturating_mul(8))?;
                values[a] = Some(self.aggregate_column(solutions, members, &aggregates[a], 0)?);
            }
            Ok(())
        };
        let core_aggregates: Vec<usize> = (0..aggregates.len())
            .filter(|&a| branch_of(&arguments[a]).is_none())
            .collect();
        let members = members_of(&mut groups.group_of.iter().map(|&g| g as usize));
        let start = std::time::Instant::now();
        compute(&core, &members, &core_aggregates, &mut held, &mut values)?;
        if self.trace.is_some() {
            let detail = format!("{} aggregate(s) of the core", core_aggregates.len());
            // At most a group per row of the core (`estimate`'s rule for GROUP BY).
            let estimate = Some(core.table.len() as u64);
            self.note("aggregate", detail, estimate, group_count, start);
        }

        // HAVING over what is known by now drops groups before the OPTIONALs are read.
        let mut keep = vec![true; group_count];
        if let Some(having) = having {
            let mut vars = variables.to_vec();
            vars.extend(core_aggregates.iter().map(|&a| aggregates[a].0.clone()));
            if !vars.is_empty() {
                // What HAVING reads, a column per key and core aggregate, charged first.
                let bytes = group_count.saturating_mul(8).saturating_mul(vars.len());
                let known = self.made(bytes, || {
                    let mut columns = super::aggregate::key_columns(&groups, &positions, None);
                    for &a in &core_aggregates {
                        columns.push(values[a].clone().unwrap_or_default());
                    }
                    Ok(Solutions {
                        vars,
                        table: IdTable::from_columns(columns),
                        ordered: false,
                    })
                })?;
                let mut conjuncts = Vec::new();
                pushdown::conjuncts_of(having, &mut conjuncts);
                for conjunct in conjuncts {
                    let reads = expression_variables(conjunct);
                    if pushdown::movable(conjunct) && reads.iter().all(|v| known.vars.contains(v)) {
                        let mask = self.filter_mask(&known, conjunct)?;
                        keep.iter_mut()
                            .zip(mask)
                            .for_each(|(keep, pass)| *keep &= pass);
                    }
                }
                self.consumed(known);
            }
        }

        // Each detached OPTIONAL with aggregates: the distinct rows of the kept groups
        // it joins on, left-joined with it, aggregated per group.
        let kept_groups = keep.iter().filter(|k| **k).count();
        let group = group_column();
        for (i, (right, expression)) in branches.iter().enumerate() {
            let selected: Vec<usize> = (0..aggregates.len())
                .filter(|&a| detached[i] && branch_of(&arguments[a]) == Some(i))
                .collect();
            if selected.is_empty() {
                continue;
            }
            let mut from_core: Vec<Variable> = Vec::new();
            add(
                &mut from_core,
                reads[i]
                    .iter()
                    .filter(|v| core.column(v).is_some())
                    .cloned(),
            );
            for &a in &selected {
                add(
                    &mut from_core,
                    arguments[a]
                        .iter()
                        .filter(|v| core.column(v).is_some())
                        .cloned(),
                );
            }
            let rows: Vec<usize> = (0..core.table.len())
                .filter(|&row| keep[groups.group_of[row] as usize])
                .collect();
            let mut columns = vec![
                rows.iter()
                    .map(|&row| u64::from(groups.group_of[row]))
                    .collect::<Vec<u64>>(),
            ];
            for variable in &from_core {
                let column = core
                    .table
                    .column(core.column(variable).expect("filtered above"));
                columns.push(rows.iter().map(|&row| column[row]).collect());
            }
            // Data closed under sameAs: a plain pattern gives every identity of a key the
            // same rows, so the join, which feeds duplicate-insensitive aggregates only,
            // runs on one representative per identity class (`equality`).
            let by_representative: Vec<Variable> = match self.representatives() {
                Some(_) if expression.is_none() && matches!(right, GraphPattern::Bgp { .. }) => {
                    from_core
                        .iter()
                        .filter(|v| reads[i].contains(v))
                        .filter(|v| selected.iter().all(|&a| !arguments[a].contains(v)))
                        .cloned()
                        .collect()
                }
                _ => Vec::new(),
            };
            let representatives = self.representatives();
            let to_representatives = |vars: &[Variable], columns: &mut [Vec<u64>]| {
                if let Some(representatives) = &representatives {
                    for (variable, column) in vars.iter().zip(columns.iter_mut()) {
                        if by_representative.contains(variable) {
                            for id in column.iter_mut() {
                                *id = super::equality::representative(representatives, *id);
                            }
                        }
                    }
                }
            };
            let mut vars = vec![group.clone()];
            vars.extend(from_core.iter().cloned());
            to_representatives(&vars, &mut columns);
            let mut table = IdTable::from_columns(columns);
            table.dedup_preserving_order();
            let left = self.produced(Solutions {
                vars,
                table,
                ordered: false,
            })?;
            let mut right_needed = from_core.clone();
            add(&mut right_needed, reads[i].iter().cloned());
            for &a in &selected {
                add(&mut right_needed, arguments[a].iter().cloned());
            }
            let mut right = match as_path(right) {
                Some(path) => self.path_from(&left, &path)?,
                None => self.eval_set(right, &right_needed)?,
            };
            if !by_representative.is_empty() {
                let mut columns = std::mem::take(&mut right.table).into_columns();
                to_representatives(&right.vars, &mut columns);
                right.table = IdTable::from_columns(columns);
                right.table.dedup_preserving_order();
            }
            let start = std::time::Instant::now();
            // A left join keeps its left rows, and meets about one partner per row.
            let estimate = Some(left.table.len().max(right.table.len()) as u64);
            let joined = self.left_join(left, right, *expression)?;
            let column = joined.column(&group).expect("the left side's first column");
            let members = members_of(&mut joined.table.column(column).iter().map(|&g| g as usize));
            if self.trace.is_some() {
                let detail = format!(
                    "a detached OPTIONAL joined to {} kept group(s)",
                    kept_groups
                );
                self.note("optional", detail, estimate, joined.table.len(), start);
            }
            let start = std::time::Instant::now();
            compute(&joined, &members, &selected, &mut held, &mut values)?;
            if self.trace.is_some() {
                let detail = format!("{} aggregate(s) of the detached OPTIONAL", selected.len());
                let estimate = Some(kept_groups as u64);
                self.note("aggregate", detail, estimate, kept_groups, start);
            }
            self.consumed(joined);
        }

        // Detached OPTIONALs without aggregates contribute nothing. The kept groups, with
        // the aggregates in the caller's order.
        let kept: Vec<usize> = (0..group_count).filter(|&g| keep[g]).collect();
        let mut vars = variables.to_vec();
        vars.extend(aggregates.iter().map(|(target, _)| target.clone()));
        // The kept groups' table, a column per key and aggregate, charged before it is made.
        let bytes = kept.len().saturating_mul(8).saturating_mul(vars.len());
        let grouped = self.made(bytes, || {
            let mut columns = super::aggregate::key_columns(&groups, &positions, Some(&kept));
            for column in &values {
                columns.push(match column {
                    Some(column) => kept.iter().map(|&g| column[g]).collect(),
                    None => vec![UNDEF; kept.len()],
                });
            }
            Ok(Solutions {
                vars,
                table: IdTable::from_columns(columns),
                ordered: false,
            })
        });
        drop(values);
        drop(held);
        self.consumed(core);
        grouped.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QueryOptions;

    /// A table remade from charged ones keeps their charge, and is charged only for what it
    /// allocates beyond their capacity: under an envelope of just their bytes, none is
    /// refused (charged again, they were).
    #[test]
    fn a_table_remade_from_charged_ones_is_charged_once() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let snapshot = engine.snapshot();
        let v = Variable::new_unchecked("v");
        let table = |rows: &[u64], capacity: usize| {
            let mut table = IdTable::with_capacity(1, capacity);
            rows.iter().for_each(|&id| table.push_row(&[id]));
            Solutions {
                vars: vec![v.clone()],
                table,
                ordered: false,
            }
        };
        let concat = |ctx: &Context<'_>, parts: Vec<Solutions>| {
            let growth = super::super::concat_growth(&parts);
            ctx.reshaped(parts, growth, |parts| Solutions {
                vars: vec![v.clone()],
                table: IdTable::concat(1, parts.into_iter().map(|p| p.table).collect()),
                ordered: false,
            })
        };
        let cases: [(&str, Vec<Solutions>, usize); 3] = [
            ("a projection keeping its column", vec![table(&[], 8)], 64),
            ("one table joined into one", vec![table(&[1], 8)], 64),
            (
                "two, with room in the first",
                vec![table(&[1], 8), table(&[2], 1)],
                72,
            ),
        ];
        // Beside the tables, what the context holds of its own.
        let own = super::super::own_bytes(&snapshot);
        for (case, parts, limit) in cases {
            let mut options = QueryOptions::default();
            options.resources.memory = nrese_exec::Envelope::new(Some(own + limit), None);
            let ctx = Context::new(&snapshot, &options, None, None);
            let parts: Vec<Solutions> = parts
                .into_iter()
                .map(|p| ctx.produced(p).ok().unwrap())
                .collect();
            let remade = match case {
                "a projection keeping its column" => {
                    let rows = parts.into_iter().next().unwrap();
                    ctx.distinct_on(rows, std::slice::from_ref(&v))
                }
                _ => concat(&ctx, parts),
            };
            let remade = remade.ok().unwrap_or_else(|| panic!("{case}: refused"));
            assert_eq!(
                ctx.budget.used(),
                own + remade.table.memory_bytes(),
                "{case}"
            );
            assert!(ctx.budget.peak() <= own + limit, "{case}");
            ctx.consumed(remade);
            assert_eq!(ctx.budget.used(), own, "{case}");
        }
    }
}
