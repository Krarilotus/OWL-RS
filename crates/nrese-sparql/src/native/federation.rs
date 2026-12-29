//! `SERVICE` ([`crate::service`]): the block goes to the endpoint as `SELECT *` under the
//! query's `BASE`, with the values bound so far as `VALUES` when it is joined to them.
//! `SERVICE ?endpoint` calls each endpoint the solutions it is joined to bind, with their
//! rows. An answer's blank nodes are its own: they join to nothing of another answer or
//! the store.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nrese_sparql_syntax::Query;
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
use nrese_sparql_syntax::term::{GroundTerm, NamedNodePattern};

use nrese_exec::{IdTable, Reservation, UNDEF};
use nrese_rdf::{BlankNode, NamedOrBlankNode, Term, Triple, Variable};

use crate::results::{CancellationToken, QueryEvaluationError};

use super::passing::{Handed, calls_endpoint, decided, holds_service};
use super::{Context, NativeError, NativeResult, Solutions, bound_variables};
use crate::service::{BIND_CHUNK, BIND_LIMIT, ServiceCall};

/// How a `SERVICE` joins what the query has bound before it.
pub(super) enum Attach<'e> {
    Join,
    /// `OPTIONAL`, with its filter.
    Optional(Option<&'e Expression>),
}

/// The rows of a `SERVICE SILENT ?e` with no endpoint to call: those whose value in
/// `column` is one of `values` (no IRI, or unbound).
struct Uncalled {
    column: usize,
    values: HashSet<u64>,
}

/// Rows estimated beside a search that are read whole rather than asked about first.
const FEW: f64 = 10.0;

impl Context<'_> {
    /// The join of `inputs`, some of them SERVICE clauses, in one pass however many there
    /// are. It is the join of the last SERVICE with the rest beside it, that rest the join
    /// of its own last SERVICE with the rest beside that, and so on, evaluated from the
    /// inside out: the other inputs first, then each SERVICE in order, given what is bound
    /// so far ([`Self::service_attached`]; a vector search, [`Self::vector_given`]).
    ///
    /// A vector search that goes first beside the rest ([`super::vectors::probing`]) is
    /// not given rows: it starts the pass, the rest beside
    /// it (the other inputs and the SERVICE clauses before it) a pattern it probes per hit
    /// ([`Self::vector_probe`]), in which each SERVICE is evaluated on its own. Of several,
    /// the last starts it, and the SERVICE clauses after it follow. Inputs that are all
    /// SERVICE clauses start with the first on its own.
    ///
    /// Where no row of the other inputs passes the `filter` around the group, the group is empty
    /// ([`Self::emptied`]). Their rows tell ([`Self::some_pass`]); where a call is made or a search
    /// goes first before those are there, or to save time, a reading ahead ([`Self::none_passes`]).
    /// Rows that don't pass go before the first call where no search ranks fewer without them.
    ///
    /// The rest beside the last SERVICE is a group of its own: unless the groups stay as
    /// written, its nested joins are flattened (`join_all`), and a SERVICE in one of them is
    /// then one of the group's, joined after those written before it.
    pub(super) fn service_join(
        &self,
        inputs: &[GraphPattern],
        filter: Option<Handed<'_>>,
    ) -> NativeResult<Solutions> {
        if self.as_written
            || !inputs
                .iter()
                .any(|input| matches!(input, GraphPattern::Join { .. }))
        {
            return self.service_pass(inputs, filter);
        }
        let last = inputs
            .iter()
            .rposition(|input| matches!(input, GraphPattern::Service { .. }))
            .expect("a SERVICE among the inputs");
        let rest = (0..inputs.len())
            .filter(|&at| at != last)
            .map(|at| inputs[at].clone())
            .collect();
        let mut flat = match GraphPattern::join_all(rest) {
            GraphPattern::Join { inputs } => inputs,
            GraphPattern::Bgp { patterns } if patterns.is_empty() => Vec::new(),
            rest => vec![rest],
        };
        flat.push(inputs[last].clone());
        self.service_pass(&flat, filter)
    }

    /// [`Self::service_join`] of `inputs` whose nested joins are flattened, or kept as
    /// written.
    fn service_pass(
        &self,
        inputs: &[GraphPattern],
        filter: Option<Handed<'_>>,
    ) -> NativeResult<Solutions> {
        fn service(pattern: &GraphPattern) -> (&NamedNodePattern, &GraphPattern, bool) {
            match pattern {
                GraphPattern::Service {
                    name,
                    inner,
                    silent,
                } => (name, inner, *silent),
                _ => unreachable!("a SERVICE, found above"),
            }
        }
        let services: Vec<usize> = (0..inputs.len())
            .filter(|&at| matches!(inputs[at], GraphPattern::Service { .. }))
            .collect();
        let others: Vec<&GraphPattern> = (0..inputs.len())
            .filter(|at| services.binary_search(at).is_err())
            .map(|at| &inputs[at])
            .collect();
        // The rest beside `services[s]`: the inputs but it and those after it, in the order
        // written. As written, the groups stay apart (`join_all` flattens and merges them).
        let rest = |s: usize| {
            let rest: Vec<GraphPattern> = (0..inputs.len())
                .filter(|at| services[s..].binary_search(at).is_err())
                .map(|at| inputs[at].clone())
                .collect();
            match (self.as_written, rest.len()) {
                (true, 1) => rest.into_iter().next().expect("one"),
                (true, 2..) => GraphPattern::Join { inputs: rest },
                _ => GraphPattern::join_all(rest),
            }
        };
        let first_rest = rest(0);
        // The rest's estimate and whether it draws, beside each SERVICE, unbuilt: a join's
        // estimate is the least of its inputs' ([`Self::estimate`]), the other inputs' and
        // the SERVICE clauses' before it; `join_all` leaves out those that bind nothing.
        let (others_estimate, no_others) = if self.as_written {
            let least = others.iter().map(|p| self.estimate(p));
            (least.fold(f64::INFINITY, f64::min), others.is_empty())
        } else {
            let none = matches!(&first_rest, GraphPattern::Bgp { patterns } if patterns.is_empty());
            (self.estimate(&first_rest), none)
        };
        let others_draw = self.draws && others.iter().any(|p| p.find(&mut super::pushdown::draw));
        let mut before = Vec::with_capacity(services.len());
        let (mut least, mut draws) = (f64::INFINITY, others_draw);
        for &at in &services {
            before.push((least, draws));
            least = least.min(self.estimate(&inputs[at]));
            draws = draws || (self.draws && inputs[at].find(&mut super::pushdown::draw));
        }
        let beside = |s: usize| {
            let (services_least, draws) = before[s];
            let estimate = match (s, no_others) {
                (0, _) => self.estimate(&first_rest),
                (_, true) => services_least,
                (_, false) => others_estimate.min(services_least),
            };
            (estimate, draws)
        };
        // The first of SERVICE clauses alone is evaluated on its own, not beside a rest.
        let alone = others.is_empty() && services.len() > 1;
        let mut start = None;
        for s in (usize::from(alone)..services.len()).rev() {
            let (name, inner, _) = service(&inputs[services[s]]);
            if !super::vectors::is_search(name) {
                continue;
            }
            let (estimate, draws) = beside(s);
            // Beside a text search the vector search goes after it: a hit's values are no
            // seed for a search's group, whose outputs may stay unbound, and a search put in
            // would run once per hit.
            if let Some(search) = super::vectors::probing(inner, estimate, draws)?
                && !(self.as_written && super::search::may_hold(&rest(s)))
            {
                start = Some((s, search, estimate));
                break;
            }
        }
        // Unless a search goes first, the rest is evaluated whole, before any call but one inside.
        let filter = filter.filter(|_| !self.as_written);
        let in_hand = start.is_none() && !others.iter().any(|p| calls_endpoint(p));
        // Reading a few rows costs no more than asking for one.
        let few = filter.is_some() && in_hand && others_estimate <= FEW;
        if let Some((filter, _)) = filter
            && !few
            && self.none_passes(inputs, filter, in_hand)?
        {
            return self.emptied(inputs, false);
        }
        let (mut bound, next) = match start {
            Some((s, search, estimate)) => (self.vector_probe(&rest(s), &search, estimate)?, s + 1),
            None if alone => (self.eval(&inputs[services[0]])?, 1),
            None => {
                let each = |rows: &Solutions| {
                    let mut own = services.iter().map(|&at| &inputs[at]);
                    filter.is_some_and(|(_, above)| above(rows))
                        && own.all(|s| super::vectors::finds_each(s, rows))
                };
                // A small part that decides some of the filter goes first, else the smallest, and the others
                // follow from what is left.
                let parts = match &first_rest {
                    GraphPattern::Join { inputs } if few && !inputs.iter().any(holds_service) => {
                        &inputs[..]
                    }
                    rest => std::slice::from_ref(rest),
                };
                let size = |&at: &usize| {
                    let (rows, part) = (self.estimate(&parts[at]), &parts[at..=at]);
                    let decides = filter.is_some_and(|(f, _)| decided(f, part).is_some());
                    (rows > FEW || !decides, rows)
                };
                let least = (0..parts.len()).min_by(|a, b| {
                    let (a, b) = (size(a), size(b));
                    a.0.cmp(&b.0).then(a.1.total_cmp(&b.1))
                });
                let least = least.expect("a join has inputs");
                let mut rows = self.eval(&parts[least])?;
                let pass = |rows: &mut Solutions, of| match filter {
                    Some((filter, _)) => self.some_pass(rows, of, (filter, &each)),
                    None => Ok(true),
                };
                let mut some = pass(&mut rows, &parts[least])?;
                if some && parts.len() > 1 {
                    let waiting = (0..parts.len()).filter(|&at| at != least).collect();
                    let step = |rows, part: &GraphPattern| self.eval_from(rows, part);
                    let fixed = self.fixed(parts);
                    rows = self.fold_inputs(rows, parts, waiting, fixed, step, |p| self.eval(p))?;
                    some = pass(&mut rows, &first_rest)?;
                }
                if !some {
                    self.consumed(rows);
                    return self.emptied(inputs, true);
                }
                (rows, 0)
            }
        };
        for (done, &at) in services[next..].iter().enumerate() {
            self.check()?;
            let (name, inner, silent) = service(&inputs[at]);
            bound = if super::vectors::is_search(name) {
                // A call may have left no row that passes: then there is nothing to rank.
                if let Some((filter, _)) = filter.filter(|_| done > 0) {
                    self.some_pass(&mut bound, &first_rest, (filter, &|_| false))?;
                }
                self.vector_given(bound, inner)?
            } else {
                self.service_attached(name, inner, silent, bound, Attach::Join)?
            };
        }
        Ok(bound)
    }

    /// `SERVICE name { inner }` on its own; with `silent`, a failing endpoint gives one
    /// solution without bindings.
    pub(super) fn service(
        &self,
        name: &NamedNodePattern,
        inner: &GraphPattern,
        silent: bool,
    ) -> NativeResult<Solutions> {
        Ok(self.service_found(name, inner, silent, None)?.0)
    }

    /// `SERVICE name { inner }` joined to `bound` as `attach` says. Under SILENT, the rows
    /// whose endpoint variable holds no IRI are joined to one empty solution, as a failed
    /// call's are: kept once, and joined to no endpoint's answer.
    pub(super) fn service_attached(
        &self,
        name: &NamedNodePattern,
        inner: &GraphPattern,
        silent: bool,
        bound: Solutions,
        attach: Attach<'_>,
    ) -> NativeResult<Solutions> {
        let (found, uncalled) = self.service_found(name, inner, silent, Some(&bound))?;
        let (bound, kept) = match uncalled {
            Some(uncalled) => {
                let (called, kept) = self.split(bound, &uncalled)?;
                (called, Some(kept))
            }
            None => (bound, None),
        };
        let joined = match attach {
            Attach::Join => self.join(bound, found)?,
            Attach::Optional(expression) => self.left_join(bound, found, expression)?,
        };
        match kept {
            Some(kept) => self.union(joined, kept),
            None => Ok(joined),
        }
    }

    /// `bound` split into the rows `uncalled` doesn't name and those it does, these charged
    /// (with the mask that splits them) before they are made.
    fn split(
        &self,
        mut bound: Solutions,
        uncalled: &Uncalled,
    ) -> NativeResult<(Solutions, Solutions)> {
        let (len, width) = (bound.table.len(), bound.table.width());
        let is_kept = |row| {
            uncalled
                .values
                .contains(&bound.table.get(row, uncalled.column))
        };
        let rows = (0..len).filter(|&row| is_kept(row)).count();
        let mut held = Reservation::new(Arc::clone(&self.budget));
        held.charge(len.saturating_add(rows.saturating_mul(width).saturating_mul(8)))
            .map_err(QueryEvaluationError::MemoryLimit)?;
        let called: Vec<bool> = (0..len).map(|row| !is_kept(row)).collect();
        let mut kept = IdTable::with_capacity(width, rows);
        for row in (0..len).filter(|&row| !called[row]) {
            kept.push_row(&bound.table.row(row));
        }
        bound.table.retain_mask(&called);
        drop(called);
        // From here the table's charge, released as it is consumed.
        held.resize(kept.memory_bytes())
            .map_err(QueryEvaluationError::MemoryLimit)?;
        self.transfer_table_charge(held);
        let kept = Solutions {
            vars: bound.vars.clone(),
            table: kept,
            ordered: false,
        };
        Ok((bound, kept))
    }

    /// The endpoints' answer to `SERVICE name { inner }`, joined to `bound` if given, and
    /// the rows of `bound` that SILENT keeps without a call, if any.
    fn service_found(
        &self,
        name: &NamedNodePattern,
        inner: &GraphPattern,
        silent: bool,
        bound: Option<&Solutions>,
    ) -> NativeResult<(Solutions, Option<Uncalled>)> {
        if super::vectors::is_search(name) {
            return Ok((self.vector_service(inner, bound)?, None));
        }
        let variable = match name {
            // A blank node or literal put in for the endpoint ([`super::substitute`]) is no
            // IRI: as a variable endpoint without one, never called.
            NamedNodePattern::NamedNode(endpoint)
                if nrese_sparql_syntax::internal::is_constant(endpoint.as_str()) =>
            {
                if silent {
                    return Ok((self.unit()?, None));
                }
                return Err(QueryEvaluationError::ServiceRefused(
                    "SERVICE: an endpoint must be an IRI".into(),
                )
                .into());
            }
            NamedNodePattern::NamedNode(endpoint) => {
                let found = self.call_silently(endpoint.as_str(), inner, bound, silent)?;
                return Ok((found, None));
            }
            NamedNodePattern::Variable(v) => v,
        };
        // Joined to no solutions: none names an endpoint, and the join has none.
        if bound.is_some_and(|b| b.table.is_empty()) {
            self.note_uncalled(variable);
            return Ok((self.unit()?, None));
        }
        // The endpoints are the values the joined solutions have for the variable.
        let unbound = || -> NativeResult<Solutions> {
            if silent {
                self.unit()
            } else {
                Err(QueryEvaluationError::ServiceRefused(
                    format!("SERVICE {variable}: the variable has no value").into(),
                )
                .into())
            }
        };
        let Some((bound, column)) = bound.and_then(|b| Some((b, b.column(variable)?))) else {
            return Ok((unbound()?, None));
        };
        let mut rows_of: HashMap<u64, Vec<usize>> = HashMap::new();
        for row in 0..bound.table.len() {
            rows_of
                .entry(bound.table.get(row, column))
                .or_default()
                .push(row);
        }
        let mut endpoints: Vec<(u64, Vec<usize>)> = rows_of.into_iter().collect();
        endpoints.sort_unstable_by_key(|(id, _)| *id);
        let mut all: Option<Solutions> = None;
        let mut uncalled = HashSet::new();
        for (id, rows) in endpoints {
            let endpoint = match (id != UNDEF).then(|| self.term(id)).flatten() {
                Some(Term::NamedNode(n)) => n,
                _ if silent => {
                    uncalled.insert(id);
                    continue;
                }
                _ => {
                    return Err(QueryEvaluationError::ServiceRefused(
                        format!("SERVICE {variable}: an endpoint must be an IRI").into(),
                    )
                    .into());
                }
            };
            let mut subset = IdTable::new(bound.table.width());
            for &row in &rows {
                subset.push_row(&bound.table.row(row));
            }
            let subset = Solutions {
                vars: bound.vars.clone(),
                table: subset,
                ordered: false,
            };
            let found = self.call_silently(endpoint.as_str(), inner, Some(&subset), silent)?;
            // The endpoint's rows carry the endpoint, so they join to the rows that named it, and
            // to no other's: a row that names another is dropped. Its column, or the mask of the
            // rows that stay, charged before it is made.
            let rows = found.table.len();
            let found = self.reshaped(found, rows.saturating_mul(8), |mut found| {
                if let Some(column) = found.column(variable) {
                    let mut columns = std::mem::take(&mut found.table).into_columns();
                    let own = |&value: &u64| value == id || value == UNDEF;
                    let own: Vec<bool> = columns[column].iter().map(own).collect();
                    columns[column].fill(id);
                    found.table = IdTable::from_columns(columns);
                    found.table.retain_mask(&own);
                } else {
                    found.table.push_column(vec![id; rows]);
                    found.vars.push(variable.clone());
                }
                found.ordered = false;
                found
            })?;
            all = Some(match all {
                Some(all) => self.union(all, found)?,
                None => found,
            });
        }
        let uncalled = (!uncalled.is_empty()).then_some(Uncalled {
            column,
            values: uncalled,
        });
        let found = match all {
            Some(all) => all,
            None => unbound()?,
        };
        Ok((found, uncalled))
    }

    /// A call's error: one that failed once the query was cancelled was stopped by the
    /// cancellation, whatever the client says of it.
    fn stopped(&self, error: QueryEvaluationError) -> QueryEvaluationError {
        let cancelled = self
            .cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled);
        match error {
            error if cancelled && error.is_service_failure() => QueryEvaluationError::Cancelled,
            error => error,
        }
    }

    /// One endpoint's answer; with `silent`, the endpoint's failure gives one solution
    /// without bindings. The query's own errors, its cancellation and a refusal of memory,
    /// are never ignored.
    fn call_silently(
        &self,
        endpoint: &str,
        inner: &GraphPattern,
        bound: Option<&Solutions>,
        silent: bool,
    ) -> NativeResult<Solutions> {
        match self.call_service(endpoint, inner, bound) {
            Err(NativeError::Evaluation(error)) if silent && error.is_service_failure() => {
                self.unit()
            }
            other => other,
        }
    }

    /// The services by which `endpoint` is called, or why nobody may call it.
    pub(super) fn may_call(&self, endpoint: &str) -> NativeResult<&crate::Services> {
        let why = match &self.services {
            _ if self.service_denied => "the requester may not call other endpoints",
            None => "federation is not enabled on this server",
            Some(services) => return Ok(services),
        };
        let refused = format!("SERVICE <{endpoint}>: {why}");
        Err(QueryEvaluationError::ServiceRefused(refused.into()).into())
    }

    fn call_service(
        &self,
        endpoint: &str,
        inner: &GraphPattern,
        bound: Option<&Solutions>,
    ) -> NativeResult<Solutions> {
        let services = self.may_call(endpoint)?;
        // A pattern that draws is sent once, without bindings, and joined here: sent per
        // batch, a remote solution meeting several batches would be drawn again in each.
        let bound = bound.filter(|_| !self.draws_in(inner));
        // Under canonical answers a bound value stands for its class, and the endpoint names
        // each identity as stored ([`super::canonical`]).
        let (chunks, _held) = match (bound, &self.canonical) {
            (Some(bound), None) => (bind_values(bound, inner, self), None),
            (Some(bound), Some(names)) => match self.bind_classes(bound, inner, names)? {
                Some((chunks, held)) => (Some(chunks), Some(held)),
                None => (None, None),
            },
            (None, _) => (None, None),
        };
        let patterns = chunks.unwrap_or_else(|| vec![inner.clone()]);
        if patterns.is_empty() {
            self.note_uncalled(format_args!("<{endpoint}>"));
        }
        let mut all: Option<Solutions> = None;
        for pattern in patterns {
            self.check()?;
            // No made name goes out as it is (`internal`): renamed apart from the pattern's,
            // and read back from the answer.
            let (pattern, sent) = if self.aliases.borrow().is_empty() {
                nrese_sparql_syntax::internal::printable(pattern)
            } else {
                nrese_sparql_syntax::internal::printable_with_values(pattern, |name| {
                    self.aliases
                        .borrow()
                        .get(name)
                        .and_then(|alias| self.term(alias.id))
                })
            };
            // Under the query's BASE: an `IRI()` the endpoint evaluates resolves as here.
            let query = Query::Select {
                dataset: None,
                pattern,
                base_iri: self.evaluator.base().cloned(),
            }
            .to_string();
            // Declared before the answer: released once the answer is freed.
            let mut held = Reservation::new(Arc::clone(&self.budget));
            let call = ServiceCall {
                cancellation: self.cancellation.as_ref(),
                budget: &self.budget,
                answer: &mut held,
            };
            let start = std::time::Instant::now();
            let answer = services.0.select(endpoint, &query, call);
            if self.trace.is_some() {
                let rows = answer.as_ref().map_or(0, |results| results.rows.len());
                self.note("called", format!("<{endpoint}>"), None, rows, start);
            }
            let results = answer.map_err(|error| self.stopped(error))?;
            // The endpoint's terms, its blank nodes its own, as canonical answers name them.
            let scope = Scope::new();
            let table = match &self.canonical {
                None => import(&results, |term| self.id(&scope.of(term)))?,
                Some(names) => import(&results, |term| {
                    let term = scope.of(term);
                    match names.id(&term) {
                        Some(id) => Ok(id),
                        None => self.id(&names.term(term.into_owned())),
                    }
                })?,
            };
            let solutions = self.produced(Solutions {
                vars: results
                    .variables
                    .into_iter()
                    .map(|v| sent.local(v))
                    .collect(),
                table,
                ordered: false,
            })?;
            all = Some(match all {
                Some(all) => self.union(all, solutions)?,
                None => solutions,
            });
        }
        all.map_or_else(|| self.unit(), Ok)
    }

    /// EXPLAIN's step for a call to `endpoint` that no row needed.
    pub(super) fn note_uncalled(&self, endpoint: impl std::fmt::Display) {
        if self.trace.is_some() {
            let detail = format!("{endpoint}: no row needed it");
            self.note("not called", detail, None, 0, std::time::Instant::now());
        }
    }
}

/// The endpoint's rows as an id table, each term's id by `id`.
fn import(
    results: &crate::ServiceResults,
    id: impl Fn(&Term) -> NativeResult<u64>,
) -> NativeResult<IdTable> {
    let mut table = IdTable::new(results.variables.len());
    let mut row = vec![UNDEF; results.variables.len()];
    for values in &results.rows {
        for (slot, value) in row.iter_mut().zip(values) {
            *slot = value.as_ref().map_or(Ok(UNDEF), &id)?;
        }
        table.push_row(&row);
    }
    Ok(table)
}

/// The blank nodes of one endpoint answer, named apart from every other answer's and the
/// store's: a results document's labels are its own (SPARQL 1.1 Query Results JSON §3.2.2,
/// XML §2.3.1). `_:l` becomes `_:r<s>xl`, `s` random per answer (128 bits), inside triple
/// terms too; the same label within the answer stays one node.
struct Scope(u128);

impl Scope {
    fn new() -> Self {
        Self(rand::random())
    }

    fn of<'t>(&self, term: &'t Term) -> Cow<'t, Term> {
        // The triples around the innermost term, outermost first.
        let mut around = Vec::new();
        let mut inner = term;
        while let Term::Triple(triple) = inner {
            around.push(&**triple);
            inner = &triple.object;
        }
        let mut renamed = match inner {
            Term::BlankNode(b) => Cow::Owned(self.blank(b).into()),
            inner => Cow::Borrowed(inner),
        };
        for triple in around.into_iter().rev() {
            let subject = match &triple.subject {
                NamedOrBlankNode::BlankNode(b) => self.blank(b).into(),
                named @ NamedOrBlankNode::NamedNode(_) => named.clone(),
            };
            let object = renamed.into_owned();
            renamed = Cow::Owned(Triple::new(subject, triple.predicate.clone(), object).into());
        }
        renamed
    }

    fn blank(&self, b: &BlankNode) -> BlankNode {
        BlankNode::new_unchecked(format!("r{:x}x{}", self.0, b.as_str()))
    }
}

impl Context<'_> {
    /// [`bind_values`] under canonical answers: every combination of the identities of
    /// the classes a row's values stand for. Counted before anything is made: past
    /// [`BIND_LIMIT`] rows the block goes without `VALUES` (`None`), as a bind join would
    /// past it. The rows are reserved before they are made, the reservation held with the
    /// patterns made of them, and the query's cancellation is checked as they are.
    fn bind_classes(
        &self,
        bound: &Solutions,
        inner: &GraphPattern,
        names: &super::canonical::Names,
    ) -> NativeResult<Option<(Vec<GraphPattern>, nrese_exec::Reservation)>> {
        let mut in_scope = Vec::new();
        bound_variables(inner, &mut in_scope);
        let shared: Vec<(Variable, usize)> = in_scope
            .into_iter()
            .filter_map(|v| bound.column(&v).map(|c| (v, c)))
            .collect();
        if shared.is_empty() {
            return Ok(None);
        }
        let mut keys: Vec<Vec<u64>> = Vec::new();
        let mut seen: HashSet<Vec<u64>> = HashSet::new();
        let mut rows = 0usize;
        for r in 0..bound.table.len() {
            let key: Vec<u64> = shared.iter().map(|&(_, c)| bound.table.get(r, c)).collect();
            if seen.contains(&key) {
                continue;
            }
            let combinations = key
                .iter()
                .try_fold(1usize, |n, id| n.checked_mul(names.members(id).len()));
            match combinations.and_then(|n| rows.checked_add(n)) {
                Some(total) if total <= BIND_LIMIT => rows = total,
                _ => return Ok(None),
            }
            seen.insert(key.clone());
            keys.push(key);
        }
        // A row's terms, each a term of its own (an estimate per term, as the endpoint's
        // query text is made from them).
        let width = shared.len();
        let variables: Vec<Variable> = shared.iter().map(|(v, _)| v.clone()).collect();
        let mut held = nrese_exec::Reservation::new(std::sync::Arc::clone(&self.budget));
        held.charge(rows.saturating_mul(width) * (std::mem::size_of::<GroundTerm>() + 64))
            .map_err(QueryEvaluationError::MemoryLimit)?;
        let mut out: Vec<Vec<Option<GroundTerm>>> = Vec::with_capacity(rows.min(BIND_CHUNK));
        let mut patterns = Vec::new();
        for key in &keys {
            self.check()?;
            let mut terms: Vec<Vec<GroundTerm>> = Vec::with_capacity(width);
            for id in key {
                let mut class = Vec::new();
                for &member in names.members(id) {
                    match ground(self, member) {
                        Some(term) => class.push(term),
                        None => return Ok(None),
                    }
                }
                terms.push(class);
            }
            // Odometer order over the identities, the last value fastest.
            let mut at = vec![0usize; width];
            loop {
                out.push(
                    at.iter()
                        .zip(&terms)
                        .map(|(&i, class)| Some(class[i].clone()))
                        .collect(),
                );
                if out.len() == BIND_CHUNK {
                    patterns.push(values_join(&variables, std::mem::take(&mut out), inner));
                }
                let Some(column) = (0..width).rev().find(|&c| at[c] + 1 < terms[c].len()) else {
                    break;
                };
                at[column] += 1;
                at[column + 1..].fill(0);
            }
        }
        if !out.is_empty() {
            patterns.push(values_join(&variables, out, inner));
        }
        Ok(Some((patterns, held)))
    }
}

/// A stored term as a `VALUES` term; `None` for a blank node (no bind join then).
fn ground(ctx: &Context<'_>, id: u64) -> Option<GroundTerm> {
    Some(match ctx.term(id)? {
        Term::NamedNode(n) => GroundTerm::NamedNode(n),
        Term::Literal(l) => GroundTerm::Literal(l),
        // A triple term goes along if it holds no blank node.
        triple @ Term::Triple(_) => GroundTerm::try_from(triple).ok()?,
        Term::BlankNode(_) => return None,
    })
}

/// The `SERVICE` block joined to `rows` as `VALUES`.
fn values_join(
    variables: &[Variable],
    rows: Vec<Vec<Option<GroundTerm>>>,
    inner: &GraphPattern,
) -> GraphPattern {
    GraphPattern::Join {
        inputs: vec![
            GraphPattern::Values {
                variables: variables.to_vec(),
                bindings: rows,
            },
            inner.clone(),
        ],
    }
}

/// The `SERVICE` block with `VALUES` of the distinct values `bound` has for the
/// variables it shares with it, one pattern per [`BIND_CHUNK`] rows; `None` where a bind
/// join doesn't apply (nothing shared, a value unbound or a blank node, too many values).
fn bind_values(
    bound: &Solutions,
    inner: &GraphPattern,
    ctx: &Context<'_>,
) -> Option<Vec<GraphPattern>> {
    let mut in_scope = Vec::new();
    bound_variables(inner, &mut in_scope);
    let shared: Vec<(Variable, usize)> = in_scope
        .into_iter()
        .filter_map(|v| bound.column(&v).map(|c| (v, c)))
        .collect();
    if shared.is_empty() {
        return None;
    }
    let mut seen: HashSet<Vec<u64>> = HashSet::new();
    let mut rows: Vec<Vec<Option<GroundTerm>>> = Vec::new();
    for r in 0..bound.table.len() {
        let key: Vec<u64> = shared.iter().map(|&(_, c)| bound.table.get(r, c)).collect();
        if !seen.insert(key.clone()) {
            continue;
        }
        if seen.len() > BIND_LIMIT {
            return None;
        }
        let mut row = Vec::with_capacity(key.len());
        for id in key {
            row.push(Some(match ctx.term(id)? {
                Term::NamedNode(n) => GroundTerm::NamedNode(n),
                Term::Literal(l) => GroundTerm::Literal(l),
                // A triple term goes along if it holds no blank node.
                triple @ Term::Triple(_) => GroundTerm::try_from(triple).ok()?,
                Term::BlankNode(_) => return None,
            }));
        }
        rows.push(row);
    }
    let variables: Vec<Variable> = shared.into_iter().map(|(v, _)| v).collect();
    Some(
        rows.chunks(BIND_CHUNK)
            .map(|chunk| GraphPattern::Join {
                inputs: vec![
                    GraphPattern::Values {
                        variables: variables.clone(),
                        bindings: chunk.to_vec(),
                    },
                    inner.clone(),
                ],
            })
            .collect(),
    )
}
