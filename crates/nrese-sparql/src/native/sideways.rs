//! Sideways information passing: a pattern joined to rows already computed is evaluated
//! from those rows (work package W3b).
//!
//! [`Context::eval_from`] computes `Join(seed, pattern)` without evaluating `pattern` on
//! its own where the operator allows it:
//!
//! | Pattern | Evaluated as |
//! |---|---|
//! | basic graph pattern (with its filters) | joined pattern by pattern, probing the index per seed row where the seed is small |
//! | property path | followed from the seed's values of its ends |
//! | `P1 . P2` | `eval_from(eval_from(seed, P1), P2)`, a part that shares a variable with the rows so far first |
//! | `P1 UNION P2` | the union of both, each from the seed |
//! | `OPTIONAL`, `BIND`, `FILTER` | inside, when every seed variable the part reads is certainly bound by the part it applies to (else the seed's value would change what it computes) |
//! | `SELECT DISTINCT` | from the seed's distinct values of what its triples certainly bind, where the seed is small beside it |
//!
//! Anything else is evaluated alone and joined. A `FILTER`, `BIND` or OPTIONAL condition
//! that draws a new value per evaluation (`RAND`, `BNODE`, …, in an `EXISTS` too) would
//! draw once per seed row, where SPARQL draws once per solution of its pattern: its part
//! is evaluated from the seed's distinct values of the variables the part certainly binds
//! (each solution meets one), or alone where there are none. A join of
//! two groups starts with the one the statistics say is smaller, unless an ORDER BY inside
//! either fixes the row order. The right side of an OPTIONAL is evaluated from the left
//! side's distinct values of the variables the right side certainly binds.

use std::collections::{BTreeMap, HashSet};

use nrese_engine::TermId;
use nrese_exec::{IdTable, UNDEF};
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
use nrese_sparql_syntax::internal;
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern, TriplePattern};
use nrese_sparql_syntax::visit::Node;

use super::exists::mentioned;
use super::exists::reads_and_draws;
use super::spatial::constant;
use super::{
    Context, NativeResult, PROBE_FACTOR, ScanPattern, Slot, Solutions, as_path, bound_variables,
    pushdown,
};

/// What `input` joins on: a path's ends; else its variables in scope and its blank nodes.
fn join_keys(input: &GraphPattern) -> Vec<Variable> {
    match as_path(input) {
        Some(path) => [path.subject, path.object]
            .into_iter()
            .filter_map(|end| match end {
                TermPattern::Variable(v) => Some(v.clone()),
                TermPattern::BlankNode(b) => Some(internal::blank_variable(b)),
                _ => None,
            })
            .collect(),
        None => super::sets::scope_with_blank_nodes(input),
    }
}

/// The most known rows whose reach is asked of the index ([`Context::reach_little`]).
const ASKED_ROWS: usize = 128;

/// `pattern`, triples or `BIND`s over them, for a consumer that reads only `out` and takes copies out:
/// the triples of each variable it doesn't read as a `SELECT DISTINCT` of their own, so that no two
/// such variables multiply the rows. `None` for other patterns, where one triple has two of them, and
/// for a search, whose triples belong together; and once the request is `stopped`.
fn apart(
    pattern: &GraphPattern,
    out: &[Variable],
    stopped: &dyn Fn() -> bool,
) -> Option<GraphPattern> {
    match pattern {
        GraphPattern::Bgp { patterns } if !super::search::may_hold(pattern) => {
            let mut parts: BTreeMap<Vec<Variable>, Vec<TriplePattern>> = BTreeMap::new();
            for t in patterns {
                let patterns = vec![t.clone()];
                let mut hidden =
                    super::sets::scope_with_blank_nodes(&GraphPattern::Bgp { patterns });
                hidden.retain(|v| !out.contains(v));
                (hidden.len() < 2 && !stopped()).then_some(())?;
                parts.entry(hidden).or_default().push(t.clone());
            }
            let part = |(hidden, patterns): (Vec<Variable>, Vec<TriplePattern>)| {
                let inner = GraphPattern::Bgp { patterns };
                if hidden.is_empty() {
                    return inner;
                }
                let mut variables = super::sets::scope_with_blank_nodes(&inner);
                variables.retain(|v| out.contains(v));
                let inner = Box::new(inner);
                let inner = Box::new(GraphPattern::Project { inner, variables });
                GraphPattern::Distinct { inner }
            };
            Some(match parts.len() {
                0 | 1 => pattern.clone(),
                _ => GraphPattern::Join {
                    inputs: parts.into_iter().map(part).collect(),
                },
            })
        }
        GraphPattern::Extend { inner, bindings }
            if !bindings.iter().any(|(_, e)| pushdown::per_solution(e)) =>
        {
            let read = bindings
                .iter()
                .flat_map(|(_, e)| super::expression_variables(e));
            let out: Vec<Variable> = out.iter().cloned().chain(read).collect();
            let (inner, bindings) = (Box::new(apart(inner, &out, stopped)?), bindings.clone());
            Some(GraphPattern::Extend { inner, bindings })
        }
        GraphPattern::Union { inputs } => {
            let inputs = inputs
                .iter()
                .map(|p| apart(p, out, stopped))
                .collect::<Option<_>>()?;
            Some(GraphPattern::Union { inputs })
        }
        _ => None,
    }
}

/// Whether `input` shares a join key ([`join_keys`]) with `rows`; a path's end only where
/// [`Context::path_from`] follows it, a column without UNDEF (`full`, by column, once asked).
fn connects(rows: &Solutions, full: &mut [Option<bool>], input: &GraphPattern) -> bool {
    let path = as_path(input).is_some();
    let mut full =
        |c: usize| *full[c].get_or_insert_with(|| !rows.table.column(c).contains(&UNDEF));
    (join_keys(input).iter()).any(|v| rows.column(v).is_some_and(|c| !path || full(c)))
}

/// Which of the `waiting` inputs (indices into `inputs`, in written order) a join takes next
/// after `rows`: the first that shares a variable with them, the first waiting where the order
/// is `fixed` or only one waits; none when none does. Joined first, an unconnected input would
/// multiply every row so far by its own.
fn next_input(
    rows: &Solutions,
    inputs: &[GraphPattern],
    waiting: &[usize],
    fixed: bool,
) -> Option<usize> {
    if fixed || waiting.len() == 1 {
        return Some(0);
    }
    let mut full = vec![None; rows.vars.len()];
    (waiting.iter()).position(|i| connects(rows, &mut full, &inputs[*i]))
}

impl Context<'_> {
    /// Whether a join of `inputs` keeps their written order: as written, or an `ORDER BY`
    /// inside one fixes the rows' order.
    pub(super) fn fixed(&self, inputs: &[GraphPattern]) -> bool {
        self.as_written || inputs.iter().any(ordered)
    }

    /// The join of `rows` with the `waiting` inputs (indices into `inputs`, in written order),
    /// each joined by `step` in the order [`next_input`] picks: written order where `fixed`
    /// ([`Self::fixed`]), or in a query that calls an endpoint without `SILENT` anywhere (rows
    /// another order empties first could leave the call unmade). With none connected, the next
    /// whole part of them (linked through shared keys) is evaluated by `alone` and crossed with
    /// the rows. Every fold of a join's inputs goes through here (`join_inputs`, `eval_from`,
    /// `eval_set`), so the order has one rule.
    pub(super) fn fold_inputs(
        &self,
        mut rows: Solutions,
        inputs: &[GraphPattern],
        mut waiting: Vec<usize>,
        fixed: bool,
        mut step: impl FnMut(Solutions, &GraphPattern) -> NativeResult<Solutions>,
        alone: impl Fn(&GraphPattern) -> NativeResult<Solutions>,
    ) -> NativeResult<Solutions> {
        let fixed = fixed || self.calls_required;
        let mut keys: Option<Vec<Vec<Variable>>> = None;
        while !waiting.is_empty() {
            self.check()?;
            // No rows: the join is empty, and the waiting inputs only add their columns, unless
            // a call to a named endpoint in one must be made ([`calls_required_service`]).
            let calls = |i: &usize| calls_required_service(&inputs[*i]);
            if !fixed && rows.table.is_empty() && !waiting.iter().any(calls) {
                let mut vars = rows.vars.clone();
                waiting
                    .iter()
                    .for_each(|&i| bound_variables(&inputs[i], &mut vars));
                self.consumed(rows);
                let table = IdTable::new(vars.len());
                return Ok(Solutions {
                    vars,
                    table,
                    ordered: false,
                });
            }
            if let Some(next) = next_input(&rows, inputs, &waiting, fixed) {
                rows = step(rows, &inputs[waiting.remove(next)])?;
                continue;
            }
            // The first waiting input's part, in written order; the rest wait.
            let keys = keys.get_or_insert_with(|| inputs.iter().map(join_keys).collect());
            let root = crate::plan::components(waiting.iter().map(|&i| &keys[i][..]));
            let (part, rest): (Vec<_>, Vec<_>) =
                (std::mem::take(&mut waiting).into_iter().zip(root)).partition(|&(_, r)| r == 0);
            waiting = rest.into_iter().map(|(i, _)| i).collect();
            let part: Vec<usize> = part.into_iter().map(|(i, _)| i).collect();
            if let [one] = part[..] {
                rows = step(rows, &inputs[one])?;
                continue;
            }
            // A copy of the part's inputs, charged before it is made: every node in full.
            let mut held = super::Reservation::new(&*self.budget);
            let mut bytes = 0usize;
            for &i in &part {
                inputs[i].find(&mut |node| {
                    bytes = bytes.saturating_add(node.own_bytes_in_full());
                    false
                });
            }
            held.charge(bytes)
                .map_err(super::QueryEvaluationError::MemoryLimit)?;
            let inputs = part.iter().map(|&i| inputs[i].clone()).collect();
            let other = alone(&GraphPattern::Join { inputs })?;
            drop(held);
            rows = self.join(rows, other)?;
        }
        Ok(rows)
    }
}

/// Whether an ORDER BY inside `pattern` fixes the order of its rows.
fn ordered(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::OrderBy { .. } => true,
        GraphPattern::Join { inputs } | GraphPattern::Union { inputs } => {
            inputs.iter().any(ordered)
        }
        GraphPattern::LeftJoin { left, right, .. } | GraphPattern::Minus { left, right } => {
            ordered(left) || ordered(right)
        }
        GraphPattern::Filter { inner, .. }
        | GraphPattern::Extend { inner, .. }
        | GraphPattern::Graph { inner, .. }
        | GraphPattern::Project { inner, .. }
        | GraphPattern::Distinct { inner }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Slice { inner, .. }
        | GraphPattern::Group { inner, .. } => ordered(inner),
        _ => false,
    }
}

/// Whether `pattern` calls a named endpoint without `SILENT` anywhere (its subqueries, and the
/// `EXISTS` of its expressions, included): the call's failure fails the query.
pub(super) fn calls_required_service(pattern: &GraphPattern) -> bool {
    let found = pattern.find_local(|node| match node {
        Node::Pattern(GraphPattern::Service {
            name: name @ NamedNodePattern::NamedNode(_),
            silent: false,
            ..
        }) => (!super::vectors::is_search(name)).then_some(()),
        _ => None,
    });
    found.is_some()
}

/// What a query's projection and LIMIT stand around: the plainest is triple patterns alone.
pub(super) fn root(mut pattern: &GraphPattern) -> &GraphPattern {
    while let GraphPattern::Project { inner, .. } | GraphPattern::Slice { inner, .. } = pattern {
        pattern = inner;
    }
    pattern
}

/// Of a query's whole pattern: whether it calls an endpoint without `SILENT` anywhere, one a
/// variable names too, and whether a LIMIT leaves its BINDs and UNIONs whole: where it calls an
/// endpoint, or an OPTIONAL holds a vector search that isn't its whole right side. A query without
/// a call is walked once.
/// And whether it draws a value anywhere ([`pushdown::draw`]), in what an endpoint is sent too.
pub(super) fn calls(pattern: &GraphPattern) -> (bool, bool, bool) {
    if matches!(root(pattern), GraphPattern::Bgp { .. }) {
        return (false, false, false);
    }
    let (mut any, mut called, mut required, mut draws) = (false, false, false, false);
    pattern.find_local(|node| {
        draws |= pushdown::draw(node);
        if let Node::Pattern(service @ GraphPattern::Service { name, silent, .. }) = node {
            any = true;
            called |= !super::vectors::is_search(name);
            required |= !silent && !super::vectors::is_search(name);
            draws = draws || service.find(&mut pushdown::draw);
        }
        (required && draws).then_some(())
    });
    let is_call = |node: Node<'_>| matches!(node, Node::Pattern(GraphPattern::Service { .. }));
    let grouped = any
        && pattern.find(&mut |node| match node {
            Node::Pattern(GraphPattern::LeftJoin { right, .. }) => {
                !is_call(Node::Pattern(right)) && right.find(&mut |node| is_call(node))
            }
            _ => false,
        });
    (required, called || grouped, draws)
}

/// Whether the seed may go inside a part that reads `read` and whose own pattern
/// certainly binds `certain`: every seed variable read there is bound there.
fn reads_only_bound(read: &[Variable], certain: &[Variable], seed: &Solutions) -> bool {
    read.iter()
        .all(|v| seed.column(v).is_none() || certain.contains(v))
}

/// The triples of a basic graph pattern.
fn triples(pattern: &GraphPattern) -> Option<&[TriplePattern]> {
    match pattern {
        GraphPattern::Bgp { patterns } => Some(patterns),
        _ => None,
    }
}

impl Context<'_> {
    /// A cost estimate of `pattern` alone: the rows of its most selective triple pattern,
    /// summed over union branches. Only its order of magnitude matters.
    pub(super) fn estimate(&self, pattern: &GraphPattern) -> f64 {
        let large = self.snapshot.len_in(self.model) as f64 + 1.0;
        match pattern {
            GraphPattern::Bgp { patterns } => {
                if patterns.is_empty() {
                    return 1.0;
                }
                // A relation computed from geometries between two free ends: its stated count
                // says nothing of the pairs it computes, so it is never a small start. From a
                // constant end it is computed from that one feature.
                let free = |t: &TriplePattern| ![&t.subject, &t.object].into_iter().any(constant);
                patterns
                    .iter()
                    .map(|triple| match self.scan_pattern(triple) {
                        _ if self.is_spatial(triple) && free(triple) => large,
                        Some(scan) => {
                            self.snapshot.estimate_in(self.model, &scan.quad_pattern()) as f64
                        }
                        None => 0.0,
                    })
                    .fold(f64::INFINITY, f64::min)
            }
            GraphPattern::Join { inputs } => inputs
                .iter()
                .map(|input| self.estimate(input))
                .fold(f64::INFINITY, f64::min),
            GraphPattern::Union { inputs } => inputs.iter().map(|input| self.estimate(input)).sum(),
            GraphPattern::LeftJoin { left, .. } | GraphPattern::Minus { left, .. } => {
                self.estimate(left)
            }
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Graph { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Group { inner, .. } => self.estimate(inner),
            GraphPattern::Slice { inner, length, .. } => {
                let inner = self.estimate(inner);
                length.map_or(inner, |l| inner.min(l as f64))
            }
            GraphPattern::Values { bindings, .. } => bindings.len() as f64,
            _ => large,
        }
    }

    /// `Join(left, right)`, the smaller side first and the other evaluated from it.
    ///
    /// A `VALUES` goes first whatever the other side's estimate: its rows are given, so
    /// starting from them costs nothing, and if probing from them doesn't pay the other
    /// side is evaluated alone as it would have been. A BGP's estimate is its smallest
    /// pattern's count, which says nothing of what its joins expand to: a one-row
    /// `VALUES` against a star whose smallest pattern had 7 statements stayed second, and
    /// the star was evaluated for all of a provenance-rich graph's chains before the one
    /// edge was joined.
    /// The join of `inputs` (an n-ary join of the algebra, ADR-0012), in a loop. Each
    /// input after the first is evaluated from the rows so far: a path followed from the
    /// values they bind, a pattern probed from them where that pays ([`Self::eval_from`]).
    /// The first is the most selective input that isn't a path, a `VALUES` before all
    /// (the smaller side first, the others probed from it); the written order where
    /// an `ORDER BY` inside fixes the rows' order, or as written. The rest: an input that
    /// shares a variable with the rows so far ([`connects`]) is taken before one that shares
    /// none; among the connected ones, in written order; a cross product only when nothing
    /// connected is left. Where every next input connects, that is the written order. Under
    /// an `ORDER BY` inside, or as written, the rest go in written order.
    ///
    /// As written for a search the query may hold, not because the request asks for it, the basic
    /// graph patterns the join starts with, up to one with a relation computed from geometries,
    /// are joined in one go: their searches first, each with the options and lists of its own
    /// pattern, then all their other triples ([`Self::searched`]). `filters` loses what is applied.
    pub(super) fn join_inputs(
        &self,
        inputs: &[GraphPattern],
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
    ) -> NativeResult<Solutions> {
        let for_search = self.as_written && !self.asked_as_written;
        let run: Vec<_> = (inputs.iter())
            .map_while(|p| triples(p).filter(|_| for_search))
            .take_while(|triples| !triples.iter().any(|t| self.is_spatial(t)))
            .collect();
        let one = run.len() == 1 && !filters.is_empty();
        let together = (one || run.len() > 1).then(|| super::search::split_each(&run));
        let values = |p: &GraphPattern| matches!(p, GraphPattern::Values { .. });
        let candidates = || {
            inputs
                .iter()
                .enumerate()
                .filter(|(_, input)| as_path(input).is_none())
        };
        let written = candidates().next().map_or(0, |(i, _)| i);
        let fixed = self.fixed(inputs);
        let start = if fixed {
            written
        } else if let Some((i, _)) = candidates().find(|(_, input)| values(input)) {
            i
        } else {
            // The smallest estimate, ahead of the written first only by the factor a
            // probe must pay for itself.
            let first = self.estimate(&inputs[written]);
            candidates()
                .map(|(i, input)| (i, self.estimate(input)))
                .filter(|&(i, estimate)| i == written || estimate * PROBE_FACTOR as f64 <= first)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map_or(written, |(i, _)| i)
        };
        let Some(first) = inputs.get(start) else {
            return self.unit();
        };
        let (rows, waiting): (_, Vec<usize>) = match together {
            Some(parts) => {
                let rows = match parts.0.is_empty() {
                    true => self.bgp_from(self.unit()?, &parts.1, &mut Vec::new())?,
                    false => self.searched(parts, None, filters)?,
                };
                (rows, (run.len()..inputs.len()).collect())
            }
            None => {
                let waiting = (0..inputs.len()).filter(|&i| i != start).collect();
                (self.eval(first)?, waiting)
            }
        };
        let step = |rows: Solutions, input: &GraphPattern| match (self.as_written, as_path(input)) {
            (_, Some(path)) => {
                let reached = self.path_from(&rows, &path)?;
                self.join(rows, reached)
            }
            (true, None) => {
                let other = self.eval(input)?;
                self.join(rows, other)
            }
            (false, None) => self.eval_from(rows, input),
        };
        self.fold_inputs(rows, inputs, waiting, fixed, step, |part| self.eval(part))
    }

    /// `Join(seed, pattern)`, with `pattern` evaluated from the seed where it can be.
    pub(super) fn eval_from(
        &self,
        seed: Solutions,
        pattern: &GraphPattern,
    ) -> NativeResult<Solutions> {
        if seed.vars.is_empty() && seed.table.len() == 1 {
            return self.eval(pattern);
        }
        if seed.table.is_empty() {
            // Joined to no rows, `pattern` adds none, but a call to a named endpoint in it is
            // made, for its error alone: the columns are the ones below.
            if calls_required_service(pattern) {
                let alone = self.eval(pattern)?;
                self.consumed(alone);
            }
            let mut vars = seed.vars.clone();
            bound_variables(pattern, &mut vars);
            let width = vars.len();
            self.consumed(seed);
            return Ok(Solutions {
                vars,
                table: IdTable::new(width),
                ordered: false,
            });
        }
        if let Some(path) = as_path(pattern) {
            let reached = self.path_from(&seed, &path)?;
            return self.join(seed, reached);
        }
        // An expression that draws a value per evaluation (`RAND`, `BNODE`, …) runs once per
        // solution of its pattern, or per pair of its OPTIONAL, not once per seed row: its
        // part is evaluated from the seed's distinct keys, or alone ([`Self::drawn_from_keys`]).
        // The walk for the variables it reads tells whether it draws.
        match pattern {
            GraphPattern::Bgp { patterns } if self.probes_pay(&seed, patterns) => {
                self.bgp_from(seed, patterns, &mut Vec::new())
            }
            GraphPattern::Filter { expr, inner } => {
                let (read, draws) = reads_and_draws(expr, self.draws);
                if draws {
                    return self.drawn_from_keys(seed, pattern, inner, |keys| {
                        self.filter_from(keys, expr, inner)
                    });
                }
                if !reads_only_bound(&read, &pushdown::certain(inner), &seed) {
                    return self.join_alone(seed, pattern);
                }
                self.filter_from(seed, expr, inner)
            }
            // The seed's rows are the rows so far.
            GraphPattern::Join { inputs } => {
                let waiting = (0..inputs.len()).collect();
                let fixed = self.fixed(inputs);
                let step = |rows, input: &GraphPattern| self.eval_from(rows, input);
                self.fold_inputs(seed, inputs, waiting, fixed, step, |part| self.eval(part))
            }
            GraphPattern::Union { inputs } => {
                // Each input from the seed's rows: a copy for all but the last.
                let Some((last, rest)) = inputs.split_last() else {
                    return Ok(seed);
                };
                let mut united: Option<Solutions> = None;
                for input in rest {
                    let copy = Solutions {
                        vars: seed.vars.clone(),
                        table: seed.table.clone(),
                        ordered: seed.ordered,
                    };
                    let rows = self.eval_from(self.produced(copy)?, input)?;
                    united = Some(match united.take() {
                        Some(before) => self.union(before, rows)?,
                        None => rows,
                    });
                }
                let rows = self.eval_from(seed, last)?;
                match united {
                    Some(before) => self.union(before, rows),
                    None => Ok(rows),
                }
            }
            GraphPattern::LeftJoin {
                left,
                right,
                expression,
            } => {
                let mut read = mentioned(right);
                let mut draws = false;
                if let Some(expression) = expression {
                    let (variables, drawn) = reads_and_draws(expression, self.draws);
                    read.extend(variables);
                    draws = drawn;
                }
                if draws {
                    return self.drawn_from_keys(seed, pattern, left, |keys| {
                        let left = self.eval_from(keys, left)?;
                        self.optional(left, right, expression.as_ref())
                    });
                }
                if !reads_only_bound(&read, &pushdown::certain(left), &seed) {
                    return self.join_alone(seed, pattern);
                }
                let left = self.eval_from(seed, left)?;
                self.optional(left, right, expression.as_ref())
            }
            GraphPattern::Extend { inner, bindings } => {
                let mut draws = false;
                let inside = bindings.iter().all(|(variable, expression)| {
                    seed.column(variable).is_none() && {
                        let (read, drawn) = reads_and_draws(expression, self.draws);
                        draws = drawn;
                        !drawn && reads_only_bound(&read, &pushdown::certain(inner), &seed)
                    }
                });
                // `inner` from `from`, then the bindings.
                let extend = |from: Solutions| -> NativeResult<Solutions> {
                    let solutions = self.eval_from(from, inner)?;
                    self.extend_all(solutions, bindings)
                };
                if inside {
                    extend(seed)
                } else if draws {
                    self.drawn_from_keys(seed, pattern, inner, extend)
                } else {
                    self.join_alone(seed, pattern)
                }
            }
            GraphPattern::Distinct { inner: projected }
                if let GraphPattern::Project { inner, variables } = &**projected =>
            {
                match self.set_from(&seed, inner, variables)? {
                    Some(rows) => self.join(seed, rows),
                    None => self.join_alone(seed, pattern),
                }
            }
            _ => self.join_alone(seed, pattern),
        }
    }

    /// The distinct rows of `pattern` over `out` for a consumer that joins them with the `known` rows,
    /// a `DISTINCT` or an `EXISTS`: from these rows' values, where they reach little of what the pattern
    /// reads alone ([`Self::reach_little`]). `None` where they don't, or it can't start from them
    /// ([`apart`]).
    pub(super) fn set_from(
        &self,
        known: &Solutions,
        pattern: &GraphPattern,
        out: &[Variable],
    ) -> NativeResult<Option<Solutions>> {
        if !self.reach_little(known, pattern, out) {
            return Ok(None);
        }
        // What its own triples bind for certain: what a `BIND` in it gives is compared after it.
        let mut own = pattern;
        while let GraphPattern::Extend { inner, .. } = own {
            own = inner;
        }
        let mut shared = pushdown::certain(own);
        shared.retain(|v| out.contains(v));
        // A copy of the pattern in parts, charged before it is made: every node in full. The keys are
        // charged too, so they are made only for what starts from them.
        let mut held = super::Reservation::new(&*self.budget);
        let mut bytes = 0usize;
        pattern.find(&mut |node| {
            bytes = bytes.saturating_add(node.own_bytes_in_full());
            false
        });
        held.charge(bytes)
            .map_err(super::QueryEvaluationError::MemoryLimit)?;
        let Some(parts) = apart(pattern, out, &|| self.cancelled_now()) else {
            return Ok(None);
        };
        let Some(keys) = self.keys(known, &shared) else {
            return Ok(None);
        };
        let rows = self.eval_from(keys, &parts)?;
        let mut rows = self.project(rows, out)?;
        rows.table.dedup_preserving_order();
        Ok(Some(rows))
    }

    /// Whether the `known` rows reach little of what `pattern` reads alone, in each of its basic graph
    /// patterns. Alone it starts at its smallest triple, whichever that is. They are few beside the
    /// statements of that one, as for triples ([`Self::probes_pay`]), and beside the groups of the triple
    /// joined to them, where only their keys are read (`sets`); and they have less than half as many
    /// statements themselves, for a node may have nearly all values of a property, which its average
    /// doesn't tell. The index is asked for each row, so of many rows the average is believed. A name that
    /// isn't among `out` is the pattern's own, though the rows may have one of that name.
    fn reach_little(&self, known: &Solutions, pattern: &GraphPattern, out: &[Variable]) -> bool {
        let count = |s: &ScanPattern| self.snapshot.estimate_in(self.model, &s.quad_pattern());
        let rows = known.table.len();
        let few = (rows as u64).saturating_mul(PROBE_FACTOR);
        let column = |v: &Variable| known.column(v).filter(|_| out.contains(v));
        let mut much = |node: Node<'_>| {
            let Node::Pattern(GraphPattern::Bgp { patterns }) = node else {
                return false;
            };
            let mentions = |v: &Variable| {
                let of = |t: &&TriplePattern| super::triple_variables(t).contains(v);
                patterns.iter().filter(of).count()
            };
            let mut least = u64::MAX;
            let mut first: Option<(u64, Variable, ScanPattern)> = None;
            for triple in patterns {
                // A constant nobody knows: nothing to read alone.
                let Some(scan) = self.scan_pattern(triple).filter(|_| !self.cancelled_now()) else {
                    return true;
                };
                let all = count(&scan);
                least = least.min(all);
                if least <= few {
                    return true;
                }
                let key = scan.vars().into_iter().find(|v| column(v).is_some());
                if let Some(key) = key
                    && first.as_ref().is_none_or(|(n, ..)| all < *n)
                {
                    first = Some((all, key, scan));
                }
            }
            let little = first.is_none_or(|(all, key, scan)| {
                let unread = |v: &Variable| *v == key || !out.contains(v) && mentions(v) == 1;
                let groups = || scan.vars().iter().all(unread);
                let of = |row: usize| {
                    let mut scan = scan.clone();
                    for slot in &mut scan.slots {
                        if let Slot::Var(v) = slot
                            && let Some(column) = column(v)
                        {
                            *slot = Slot::Const(TermId::from_raw(known.table.get(row, column)));
                        }
                    }
                    count(&scan)
                };
                let reached = || (0..rows).take_while(|_| !self.cancelled_now()).map(of);
                (!groups() || few < self.distinct(&scan, &key, all))
                    && (rows > ASKED_ROWS || reached().sum::<u64>().saturating_mul(2) < least)
            });
            !little || patterns.iter().any(|t| self.is_spatial(t))
        };
        !pattern.find(&mut much)
    }

    /// Whether the request is cancelled or past its time.
    fn cancelled_now(&self) -> bool {
        (self.cancellation.as_ref()).is_some_and(crate::CancellationToken::is_cancelled)
    }

    fn join_alone(&self, seed: Solutions, pattern: &GraphPattern) -> NativeResult<Solutions> {
        let alone = self.eval(pattern)?;
        self.join(seed, alone)
    }

    /// `Join(seed, pattern)`, where `pattern` evaluates `inner` and applies an expression
    /// that draws a value per evaluation to its rows; `apply` does both, from the rows it is
    /// given. It is given the seed's distinct values of the variables `inner` certainly
    /// binds, so each solution of `inner` meets one key and is drawn for once, as SPARQL
    /// draws; the join then copies it to every seed row it fits. If those keys are the
    /// seed itself (every seed variable among them, no row repeated), `apply` is given the
    /// seed and there is nothing to join. Without such keys (none shared, or one unbound
    /// somewhere) `pattern` is evaluated alone.
    fn drawn_from_keys(
        &self,
        seed: Solutions,
        pattern: &GraphPattern,
        inner: &GraphPattern,
        apply: impl FnOnce(Solutions) -> NativeResult<Solutions>,
    ) -> NativeResult<Solutions> {
        let Some(keys) = self.keys(&seed, &pushdown::certain(inner)) else {
            return self.join_alone(seed, pattern);
        };
        if keys.vars.len() == seed.vars.len() && keys.table.len() == seed.table.len() {
            self.consumed(keys);
            return apply(seed);
        }
        let rows = apply(keys)?;
        self.join(seed, rows)
    }

    /// `Join(seed, Filter(expr, inner))` with `inner` evaluated from the seed: a basic
    /// graph pattern applies the conjuncts that can move while it joins (never one that
    /// draws or reads an `EXISTS`), the rest after it.
    fn filter_from(
        &self,
        seed: Solutions,
        expr: &Expression,
        inner: &GraphPattern,
    ) -> NativeResult<Solutions> {
        if let GraphPattern::Bgp { patterns } = inner
            && self.probes_pay(&seed, patterns)
        {
            let mut all = Vec::new();
            pushdown::conjuncts_of(expr, &mut all);
            let (early, late): (Vec<_>, Vec<_>) =
                all.into_iter().partition(|c| pushdown::movable(c));
            let mut early: Vec<(&Expression, Vec<Variable>)> = early
                .into_iter()
                .map(|c| (c, super::expression_variables(c)))
                .collect();
            let mut solutions = self.bgp_from(seed, patterns, &mut early)?;
            for conjunct in early.into_iter().map(|(c, _)| c).chain(late) {
                solutions = self.filter(solutions, conjunct)?;
            }
            return Ok(solutions);
        }
        let solutions = self.eval_from(seed, inner)?;
        self.filter(solutions, expr)
    }

    /// Whether joining `seed` pattern by pattern will probe the index from it: by the pattern
    /// [`Self::bgp_from`] joins first. Where another triple pattern shares a variable with the
    /// seed, those join first, and the seed is small against one of them; where none does, a
    /// relation computed from geometries that shares one joins first (its stated count says
    /// nothing, [`Self::estimate`]).
    fn probes_pay(&self, seed: &Solutions, patterns: &[TriplePattern]) -> bool {
        let shares = |t: &TriplePattern| {
            (super::triple_variables(t).iter()).any(|v| seed.column(v).is_some())
        };
        let (spatial, plain): (Vec<_>, Vec<_>) = patterns.iter().partition(|t| self.is_spatial(t));
        if !plain.iter().any(|t| shares(t)) {
            return spatial.into_iter().any(shares);
        }
        plain.into_iter().any(|triple| {
            shares(triple)
                && self.scan_pattern(triple).is_some_and(|scan| {
                    (seed.table.len() as u64).saturating_mul(PROBE_FACTOR)
                        < self.snapshot.estimate_in(self.model, &scan.quad_pattern())
                })
        })
    }

    /// `OPTIONAL { right } FILTER(expression)` after `left`: the right side from the
    /// left side's distinct values of the variables it certainly binds.
    pub(super) fn optional(
        &self,
        left: Solutions,
        right: &GraphPattern,
        expression: Option<&Expression>,
    ) -> NativeResult<Solutions> {
        let found = match as_path(right) {
            Some(path) => self.path_from(&left, &path)?,
            None => match self.keys(&left, &pushdown::certain(right)) {
                Some(keys) => self.eval_from(keys, right)?,
                None => self.eval(right)?,
            },
        };
        self.left_join(left, found, expression)
    }

    /// The distinct rows of `solutions` over the variables of `variables` it has; `None`
    /// if there are none, or one is unbound somewhere.
    pub(super) fn keys(&self, solutions: &Solutions, variables: &[Variable]) -> Option<Solutions> {
        let columns: Vec<(Variable, usize)> = variables
            .iter()
            .filter_map(|v| solutions.column(v).map(|c| (v.clone(), c)))
            .collect();
        if columns.is_empty() {
            return None;
        }
        let mut seen: HashSet<Vec<u64>> = HashSet::new();
        let mut table = IdTable::new(columns.len());
        for r in 0..solutions.table.len() {
            let key: Vec<u64> = columns
                .iter()
                .map(|&(_, c)| solutions.table.get(r, c))
                .collect();
            if key.contains(&UNDEF) {
                return None;
            }
            if seen.insert(key.clone()) {
                table.push_row(&key);
            }
        }
        self.produced(Solutions {
            vars: columns.into_iter().map(|(v, _)| v).collect(),
            table,
            ordered: false,
        })
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QueryOptions;
    use nrese_rdf::{GraphName, NamedNode, Quad};
    use nrese_sparql_syntax::{Query, SparqlParser};

    /// What can't start from the known rows holds nothing for having been asked: the last triple has two
    /// names that nobody reads.
    #[test]
    fn a_pattern_that_cannot_start_from_the_rows_holds_no_charge() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let node = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
        let mut tx = engine.transaction();
        for i in 0..200 {
            for (of, p) in [("s", "p"), ("u", "q")] {
                let (of, what) = (node(format!("{of}{i}")), node(format!("o{i}")));
                tx.insert(Quad::new(of, node(p.into()), what, GraphName::DefaultGraph).as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let ctx = Context::new(&snapshot, &QueryOptions::default(), None, None);
        let known = "SELECT * { VALUES ?s { <http://e/s1> } }";
        let own = "SELECT ?s ?o { ?s <http://e/p> ?o . ?u <http://e/q> ?v }";
        let [known, own] = [known, own].map(|text| match SparqlParser::new().parse_query(text) {
            Ok(Query::Select { pattern, .. }) => pattern,
            other => panic!("{other:?}"),
        });
        let GraphPattern::Project { inner, variables } = own else {
            panic!("a projection");
        };
        let known = ctx.eval(&known).ok().unwrap();
        let before = ctx.budget.used();
        assert!(
            ctx.reach_little(&known, &inner, &variables),
            "asked further"
        );
        assert!(
            ctx.set_from(&known, &inner, &variables)
                .ok()
                .unwrap()
                .is_none()
        );
        assert_eq!(ctx.budget.used(), before);
    }
}
