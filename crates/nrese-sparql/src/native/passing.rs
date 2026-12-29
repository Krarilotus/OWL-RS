//! Whether any row of a group passes the `FILTER` around it, asked before its calls are made.
//!
//! A `FILTER` around a group with a vector search stays above the search, which ranks the group's
//! rows: put below it, it would have the search rank fewer. So it says nothing of them until the
//! group is evaluated and its calls are made. Where it lets none of them pass, these are for
//! nothing, and one that fails would fail the query. So whether it does is asked of the rows of
//! the patterns beside them ([`Context::some_pass`], [`Context::none_passes`]); the `FILTER` stays
//! where it is, and what the search ranks doesn't change.

use std::collections::HashSet;
use std::sync::Arc;

use nrese_exec::Reservation;
use nrese_rdf::{Term, Variable};
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
use nrese_sparql_syntax::term::{NamedNodePattern, TermPattern};
use nrese_sparql_syntax::visit::Node;

use super::{Context, NativeError, NativeResult, Solutions, bound_variables, none_over, pushdown};
use crate::results::QueryEvaluationError;

/// Whether `pattern` holds a call to an endpoint: a `SERVICE` but a vector search.
pub(super) fn calls_endpoint(pattern: &GraphPattern) -> bool {
    pattern.find(&mut |node| {
        matches!(node, Node::Pattern(GraphPattern::Service { name, .. })
            if !super::vectors::is_search(name))
    })
}

/// Whether `pattern` holds a SERVICE, a call or a vector search.
fn holds_service(pattern: &GraphPattern) -> bool {
    pattern.find(&mut |node| matches!(node, Node::Pattern(GraphPattern::Service { .. })))
}

/// `pattern` read without its SERVICE clauses: what each of its solutions binds of the names this
/// one binds, a solution of this one does too. `None` where that isn't said.
fn without_services(pattern: &GraphPattern) -> Option<GraphPattern> {
    if !holds_service(pattern) {
        return Some(pattern.clone());
    }
    match pattern {
        GraphPattern::Join { inputs } => {
            let read = tied(inputs.iter());
            (!read.is_empty()).then(|| GraphPattern::join_all(read))
        }
        // An OPTIONAL and a BIND only add names, a MINUS and a FILTER only take rows away.
        GraphPattern::LeftJoin { left, .. } | GraphPattern::Minus { left, .. } => {
            without_services(left)
        }
        GraphPattern::Filter { inner, .. }
        | GraphPattern::Extend { inner, .. }
        | GraphPattern::OrderBy { inner, .. }
        | GraphPattern::Reduced { inner }
        | GraphPattern::Distinct { inner } => without_services(inner),
        GraphPattern::Graph { name, inner } => Some(GraphPattern::Graph {
            name: name.clone(),
            inner: Box::new(without_services(inner)?),
        }),
        // Only names that each solution binds: one that a call alone would give joins to every row.
        GraphPattern::Union { inputs } => {
            let inputs = inputs.iter().map(without_services).collect::<Option<_>>()?;
            let inner = Box::new(GraphPattern::Union { inputs });
            let variables = pushdown::certain(&inner);
            Some(GraphPattern::Project { inner, variables })
        }
        GraphPattern::Project { inner, variables } => {
            let (kept, inner) = (variables, Box::new(without_services(inner)?));
            let mut variables = pushdown::certain(&inner);
            variables.retain(|v| kept.contains(v));
            Some(GraphPattern::Project { inner, variables })
        }
        _ => None,
    }
}

/// `inputs`, each [`without_services`], but for one that only its call may have tied to the others: it
/// would multiply their rows.
fn tied<'p>(inputs: impl Iterator<Item = &'p GraphPattern>) -> Vec<GraphPattern> {
    let (cut, whole): (Vec<_>, Vec<_>) = inputs.partition(|p| holds_service(p));
    let mut read: Vec<_> = whole.into_iter().cloned().collect();
    for part in cut.into_iter().filter_map(without_services) {
        let bound: HashSet<_> = read.iter().flat_map(pushdown::certain).collect();
        if read.is_empty() || pushdown::certain(&part).iter().any(|v| bound.contains(v)) {
            read.push(part);
        }
    }
    read
}

/// Whether a query that failed with `error` had no room for what it read.
pub(super) fn out_of_room(error: &NativeError) -> bool {
    use QueryEvaluationError::{MemoryLimit, TooLarge};
    matches!(error, NativeError::Evaluation(MemoryLimit(_) | TooLarge(_)))
}

/// What of `filter` the solutions of `patterns` decide: its parts that are the same wherever they
/// are evaluated and read only what those surely bind.
pub(super) fn decided(filter: &Expression, patterns: &[GraphPattern]) -> Option<Expression> {
    let bound: HashSet<Variable> = patterns.iter().flat_map(pushdown::certain).collect();
    let mut parts = Vec::new();
    pushdown::conjuncts_of(filter, &mut parts);
    parts.retain(|part| {
        let read = super::expression_variables(part);
        pushdown::movable(part) && read.iter().all(|v| bound.contains(v))
    });
    pushdown::conjunction(parts.into_iter().cloned().collect())
}

/// The most rows of one triple pattern or VALUES that are read to tell whether a row passes.
pub(super) const FEW: usize = 10;

/// The most rows the index counts of a triple pattern in a group that is then read without asking ahead.
const MANY: f64 = 10_000.0;

/// Whether the triple patterns and paths of `rest` only say more of what its part `one` names. Those that
/// point to it may be many, as all who live in one of a few cities.
fn says_more(rest: &GraphPattern, one: &GraphPattern) -> bool {
    let named = pushdown::certain(one);
    let of = |s: &TermPattern| matches!(s, TermPattern::Variable(v) if named.contains(v));
    !rest.find(&mut |node| match node {
        Node::Pattern(GraphPattern::Bgp { patterns }) => !patterns.iter().all(|t| of(&t.subject)),
        Node::Pattern(GraphPattern::Path { subject, .. }) => !of(subject),
        _ => false,
    })
}

/// A FILTER handed to a group, and whether the searches above the group find each node of its rows,
/// however many of the rows are left out ([`Context::finds_each`]).
pub(super) type Handed<'f> = (&'f Expression, &'f dyn Fn(&Solutions) -> bool);

impl Context<'_> {
    /// Whether it is known ahead that no row of the group of `inputs` passes `filter`
    /// ([`Self::read_under`]); not where the query's memory has no room to ask. Where it has no
    /// call, or its rows are `in_hand` before one is made, this only saves time.
    pub(super) fn none_passes(
        &self,
        inputs: &[GraphPattern],
        filter: &Expression,
        in_hand: bool,
    ) -> NativeResult<bool> {
        let need = !in_hand && inputs.iter().any(calls_endpoint);
        let none = self.asked(|| self.read_under(inputs, filter, need))?;
        Ok(none.unwrap_or(false))
    }

    /// What `ask` tells ahead of the evaluation; `None` where the query's memory has no room to ask.
    pub(super) fn asked<T>(&self, ask: impl Fn() -> NativeResult<T>) -> NativeResult<Option<T>> {
        let point = self.save();
        let told = ask();
        self.restore(point);
        match told {
            Err(refused) if out_of_room(&refused) => Ok(None),
            told => told.map(Some),
        }
    }

    /// What one triple pattern or VALUES of `rest` tells of the `filter` around it: whether a row of it
    /// passes what it decides. `None` if none of no more than [`FEW`] rows decides any, and if one passes but
    /// the group may be large ([`says_more`], [`MANY`]). The index's count, which may hold more than a reader sees,
    /// only chooses the part: it is read alone, to one row past those.
    pub(super) fn few_tell(
        &self,
        rest: &GraphPattern,
        filter: &Expression,
    ) -> NativeResult<Option<bool>> {
        let parts = match rest {
            GraphPattern::Join { inputs } => &inputs[..],
            one => std::slice::from_ref(one),
        };
        let (mut least, mut most): (Option<(f64, GraphPattern)>, f64) = (None, 0.0);
        let mut take = |rows: f64, one: GraphPattern| {
            let less = least.as_ref().is_none_or(|(least, _)| rows < *least);
            if less && decided(filter, std::slice::from_ref(&one)).is_some() {
                least = Some((rows, one));
            }
        };
        for part in parts {
            match part {
                GraphPattern::Values { bindings, .. } if bindings.len() <= FEW => {
                    take(0.0, part.clone());
                }
                GraphPattern::Bgp { patterns } => {
                    for triple in patterns.iter().filter(|t| !self.is_spatial(t)) {
                        self.go_on()?;
                        let rows = self.scan_rows(triple);
                        most = most.max(rows);
                        if rows <= FEW as f64 {
                            let patterns = vec![triple.clone()];
                            take(rows, GraphPattern::Bgp { patterns });
                        }
                    }
                }
                _ => {}
            }
        }
        let Some((_, one)) = least else {
            return Ok(None);
        };
        let mut rows = self.slice(&one, 0, Some(FEW + 1))?;
        let few = rows.table.len() <= FEW;
        let passes = self.some_pass(&mut rows, &one, (filter, &|_| false))?;
        self.consumed(rows);
        let small = || most <= MANY && says_more(rest, &one);
        Ok((few && (!passes || small())).then_some(passes))
    }

    /// Whether one of `rows`, the solutions of `pattern`, passes what of the filter they decide. The
    /// others are left out where every search finds the same without them, or none passes.
    pub(super) fn some_pass(
        &self,
        rows: &mut Solutions,
        pattern: &GraphPattern,
        (filter, each): Handed<'_>,
    ) -> NativeResult<bool> {
        let Some(expr) = decided(filter, std::slice::from_ref(pattern)) else {
            return Ok(true);
        };
        let mask = self.filter_mask(rows, &expr)?;
        let some = mask.contains(&true);
        if !some || each(rows) {
            rows.table.retain_mask(&mask);
        }
        Ok(some)
    }

    /// The group of `inputs` of which no row passes the filter around it: its columns and no rows,
    /// with nothing in it searched and no endpoint asked. Where its other parts ran, with the clauses
    /// before `reached`, these told their own errors.
    pub(super) fn emptied(
        &self,
        inputs: &[GraphPattern],
        reached: Option<usize>,
    ) -> NativeResult<Solutions> {
        let mut vars = Vec::new();
        for (at, input) in inputs.iter().enumerate() {
            let left = |reached| at >= reached && matches!(input, GraphPattern::Service { .. });
            if reached.is_none_or(left) {
                self.refused_in(input)?;
            }
            bound_variables(input, &mut vars);
        }
        Ok(none_over(vars, &[]))
    }

    /// Refuses what is wrong with a call or a search in `pattern` whether or not a row needs it: a
    /// named endpoint nobody may call, without `SILENT`, and options a search doesn't take. Not in a
    /// `GRAPH`, an `EXISTS` or right of a `LATERAL`: these may be evaluated for no row at all.
    fn refused_in(&self, pattern: &GraphPattern) -> NativeResult<()> {
        let mut parts = vec![pattern];
        while let Some(part) = parts.pop() {
            match part {
                GraphPattern::Service { name, inner, .. } if super::vectors::is_search(name) => {
                    super::vectors::parse(inner)?;
                }
                GraphPattern::Service { name, silent, .. } => {
                    self.note_uncalled(name);
                    if let NamedNodePattern::NamedNode(name) = name
                        && !silent
                    {
                        self.may_call(name.as_str())?;
                    }
                }
                GraphPattern::Graph { .. } => {}
                GraphPattern::Lateral { left, .. } => parts.push(left),
                _ => part.each_child(|node| {
                    if let Node::Pattern(inner) = node {
                        parts.push(inner);
                    }
                }),
            }
        }
        Ok(())
    }

    /// [`Self::none_passes`]: `inputs`, without their SERVICE clauses, are read under what they
    /// decide of `filter`, triple patterns until a row passes. Where nothing makes that a `need`, its triple
    /// patterns and VALUES are read, and only where `filter` is estimated to pick few.
    pub(super) fn read_under(
        &self,
        inputs: &[GraphPattern],
        filter: &Expression,
        need: bool,
    ) -> NativeResult<bool> {
        // The copies charged before they are made.
        let held = std::cell::RefCell::new(Reservation::new(Arc::clone(&self.budget)));
        let charge = |bytes: usize| held.borrow_mut().charge_unrecorded(bytes);
        let copied = inputs.iter().map(|p| Node::Pattern(p).held_bytes());
        charge(copied.sum::<usize>() + Node::Expression(filter).held_bytes())
            .map_err(QueryEvaluationError::MemoryLimit)?;
        let asked = |p: &&GraphPattern| {
            need || matches!(p, GraphPattern::Bgp { .. } | GraphPattern::Values { .. })
        };
        let read = tied(inputs.iter().filter(asked));
        let Some(expr) = decided(filter, &read)
            .filter(|expr| need || self.picks_few(expr, &read))
            .filter(|_| !read.iter().any(|p| self.draws_in(p)))
        else {
            return Ok(false);
        };
        let inner = Box::new(GraphPattern::join_all(read));
        let under = GraphPattern::Filter { expr, inner };
        let under = pushdown::push_filters(
            under,
            &|bytes| charge(bytes).is_ok(),
            self.cancellation.as_ref(),
        );
        let found = self.slice(&under, 0, Some(1))?;
        let none = found.table.is_empty();
        self.consumed(found);
        Ok(none)
    }

    /// Whether a part of `filter` is estimated to pick less than a quarter of the rows of
    /// the triple `patterns`: a constant, by what the index holds of it; else by the kind of its
    /// comparison.
    fn picks_few(&self, filter: &Expression, patterns: &[GraphPattern]) -> bool {
        let rare = |v: &Variable, term: Term| {
            let values = [(v.clone(), term)].into();
            let Ok(values) = super::substitute::Values::new(self, &values) else {
                return false;
            };
            let mut binding = patterns.iter().filter(|p| pushdown::certain(p).contains(v));
            binding.any(|p| {
                let picked = self.estimate(&values.pattern(p));
                picked == 0.0 || picked < 0.25 * self.estimate(p)
            })
        };
        let mut parts = Vec::new();
        pushdown::conjuncts_of(filter, &mut parts);
        parts.into_iter().any(|part| match part {
            Expression::Equal(a, b) | Expression::SameTerm(a, b) => match (&**a, &**b) {
                (Expression::Variable(v), Expression::NamedNode(n))
                | (Expression::NamedNode(n), Expression::Variable(v)) => rare(v, n.clone().into()),
                (Expression::Variable(v), Expression::Literal(l))
                | (Expression::Literal(l), Expression::Variable(v)) => rare(v, l.clone().into()),
                _ => true,
            },
            part => pushdown::selectivity(part) < 0.5,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancellationToken, QueryOptions};
    use nrese_rdf::{GraphName, NamedNode, Quad};
    use nrese_sparql_syntax::Query;

    /// The group and the FILTER around it of `{ text }`.
    fn filtered(text: &str) -> (GraphPattern, Expression) {
        let query = nrese_sparql_syntax::SparqlParser::new();
        let query = query.parse_query(&format!("SELECT * {{ {text} }}"));
        let Ok(Query::Select { pattern, .. }) = query else {
            panic!("{text}")
        };
        match pattern {
            GraphPattern::Project { inner, .. } => match *inner {
                GraphPattern::Filter { expr, inner } => (*inner, expr),
                other => panic!("{other}"),
            },
            other => panic!("{other}"),
        }
    }

    /// Spec: SPARQL 1.1 §17.4.1.4, §17.4.2.7 and .9, §17.4.5.1: these give a value for each solution,
    /// so a part of a FILTER that holds one says nothing of the rows before they are the group's.
    /// `NOW()` is one value for the query.
    #[test]
    fn a_filter_that_draws_or_calls_is_not_asked_of_the_patterns() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let iri = |text: &str| NamedNode::new_unchecked(format!("urn:{text}"));
        tx.insert(Quad::new(iri("s"), iri("p"), iri("o"), GraphName::DefaultGraph).as_ref());
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let ctx = Context::new(&snapshot, &QueryOptions::default(), None, None);
        for (part, known) in [
            ("NOW() = NOW()", true),
            ("RAND() < 2", false),
            ("isIRI(UUID())", false),
            ("STRLEN(STRUUID()) > 9", false),
            ("isBlank(BNODE())", false),
            ("EXISTS { ?s <urn:p> ?b }", false),
            ("EXISTS { SERVICE <urn:e> { ?s ?p ?b } }", false),
        ] {
            let filter = format!("FILTER(?o = IF({part}, <urn:none>, <urn:none>))");
            let (group, filter) = filtered(&format!("?s <urn:p> ?o {filter}"));
            let none = ctx.none_passes(&[group], &filter, true);
            let none = none.map_err(QueryEvaluationError::from).unwrap();
            assert_eq!(none, known, "{part}");
        }
    }

    /// Spec: docs/ops/http-api.md, `budgets.query_memory`: what a query holds is charged to it. Of a part
    /// that only its call ties to the others nothing is known ahead, so it isn't multiplied with them only
    /// to ask: 300 rows beside 300 make no 90,000.
    #[test]
    fn a_part_that_only_its_call_ties_to_the_others_is_not_multiplied_with_them() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let iri = |text: String| NamedNode::new_unchecked(format!("urn:{text}"));
        for n in 0..300 {
            let item = Quad::new(
                iri(format!("s{n}")),
                iri("p".into()),
                iri("o".into()),
                GraphName::DefaultGraph,
            );
            tx.insert(item.as_ref());
            for graph in [GraphName::DefaultGraph, iri("g".into()).into()] {
                let code = Quad::new(
                    iri(format!("x{n}")),
                    iri("code".into()),
                    iri(format!("c{n}")),
                    graph,
                );
                tx.insert(code.as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let codes = "?x <urn:code> ?n . SERVICE <urn:e> { ?s <urn:code> ?n }";
        let items = "?s <urn:p> ?o . SERVICE <urn:e> { ?s <urn:q> ?m }";
        for (parts, filter, none) in [
            (
                format!("?s <urn:p> ?o . {{ SELECT ?s ?n {{ {codes} }} }}"),
                "?s != <urn:none>",
                false,
            ),
            (
                format!("?s <urn:p> ?o . GRAPH <urn:g> {{ {codes} }}"),
                "?s != <urn:none>",
                false,
            ),
            (
                format!("?s <urn:p> ?o . {{ SELECT ?s ?n {{ {codes} }} }}"),
                "?s = <urn:none>",
                true,
            ),
            // Two such parts: the first alone tells.
            (
                format!("{{ SELECT ?s ?m {{ {items} }} }} {{ SELECT ?s ?n {{ {codes} }} }}"),
                "?s = <urn:none>",
                true,
            ),
        ] {
            let ctx = Context::new(&snapshot, &QueryOptions::default(), None, None);
            let (group, filter) = filtered(&format!("{parts} FILTER({filter})"));
            let GraphPattern::Join { inputs } = group else {
                panic!("{group}")
            };
            let own = ctx.budget.peak();
            let known = ctx.none_passes(&inputs, &filter, false);
            assert_eq!(
                known.map_err(QueryEvaluationError::from).unwrap(),
                none,
                "{parts}"
            );
            let made = ctx.budget.peak() - own;
            assert!(made < 90_000 * 8, "{parts}: {made} bytes");
        }
    }

    /// Spec: SPARQL 1.1 §18.3: solutions are compatible where a name has no value in one of them, so a name
    /// that only the call would give joins each row read ahead to every row beside it.
    #[test]
    fn a_name_that_only_a_call_gives_is_not_among_those_read_ahead() {
        let called = "?a <urn:is> ?k . SERVICE <urn:e> { ?a <urn:code> ?n }";
        for (part, names) in [
            (format!("{{ SELECT ?a ?n {{ {called} }} }}"), vec!["a"]),
            (
                format!("{{ SELECT ?n ?k {{ {called} }} ORDER BY ?a }}"),
                vec!["k"],
            ),
            (
                format!("{{ {called} }} UNION {{ ?a <urn:no> ?n }}"),
                vec!["a"],
            ),
            (
                format!("{{ {called} }} UNION {{ {called} }}"),
                vec!["a", "k"],
            ),
        ] {
            let (group, _) = filtered(&format!("{part} FILTER(?a = <urn:none>)"));
            let mut found = Vec::new();
            bound_variables(&without_services(&group).unwrap(), &mut found);
            let mut found: Vec<_> = found.iter().map(Variable::as_str).collect();
            found.sort_unstable();
            assert_eq!(found, names, "{part}");
        }
    }

    /// Spec: docs/ops/http-api.md, `budgets.query_memory`: what a query holds is charged to it.
    /// Whether a row passes is asked beside the query's own work: what that reads is charged and let go,
    /// where there is no room for it the query goes on without, and a cancelled query ends in it.
    #[test]
    fn asking_whether_a_row_passes_is_charged_and_costs_no_answer() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let iri = |text: String| NamedNode::new_unchecked(format!("urn:{text}"));
        for n in 0..5_000 {
            for p in ["p", "q"] {
                let (s, o) = (iri(format!("s{n}")), iri(format!("{p}{n}")));
                tx.insert(Quad::new(s, iri(p.into()), o, GraphName::DefaultGraph).as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let within = |memory: Option<usize>, cancellation: Option<CancellationToken>| {
            let memory = nrese_exec::Envelope::new(memory, None);
            let resources = crate::Resources {
                memory,
                cancellation,
                ..Default::default()
            };
            QueryOptions {
                resources,
                ..Default::default()
            }
        };
        let options = within(None, None);
        let ctx = Context::new(&snapshot, &options, None, None);
        let asked = |ctx: &Context<'_>, last: &str| {
            let group = "?s <urn:p> ?a ; <urn:q> ?b";
            let (group, filter) = filtered(&format!(
                "{group} FILTER(CONCAT(STR(?a), STR(?b)) = \"{last}\")"
            ));
            ctx.none_passes(&[group], &filter, true)
                .map_err(QueryEvaluationError::from)
        };
        let own = ctx.budget.used();
        assert!(asked(&ctx, "none").unwrap());
        // Also a term the query brings.
        let (group, filter) = filtered(
            "VALUES ?s { <urn:new> } SERVICE SILENT <urn:e> { ?s ?p ?o } FILTER(?s = <urn:none>)",
        );
        let GraphPattern::Join { inputs } = group else {
            panic!("{group}")
        };
        let none = ctx.none_passes(&inputs, &filter, false);
        assert!(none.map_err(QueryEvaluationError::from).unwrap());
        assert_eq!(ctx.budget.used(), own, "what was read is let go");
        assert!(!asked(&ctx, "urn:p4999urn:q4999").unwrap());
        assert!(asked(&ctx, "none").unwrap());
        let read = ctx.budget.peak() - own;
        assert!(
            read > 5_000 * 8,
            "{read} bytes charged for a column of 5,000 rows"
        );
        let kept = ctx.budget.used();
        asked(&ctx, "none").unwrap();
        assert_eq!(
            ctx.budget.used(),
            kept,
            "asked again, the query holds no more"
        );

        let options = within(Some(own + 8_192), None);
        let ctx = Context::new(&snapshot, &options, None, None);
        let held = ctx.budget.used();
        assert!(!asked(&ctx, "none").unwrap(), "not known");
        assert_eq!(ctx.budget.used(), held);

        let token = CancellationToken::new();
        let options = within(None, Some(token.clone()));
        let ctx = Context::new(&snapshot, &options, None, None);
        let held = ctx.budget.used();
        token.cancel();
        assert!(matches!(
            asked(&ctx, "none"),
            Err(QueryEvaluationError::Cancelled)
        ));
        assert_eq!(ctx.budget.used(), held);
    }

    /// `:up` gives a row for each item it is sent, `:down` fails, `:once` does so from its second request on.
    #[derive(Default)]
    struct Half(std::sync::atomic::AtomicUsize);

    impl crate::ServiceClient for Half {
        fn select(
            &self,
            endpoint: &str,
            query: &str,
            _: crate::ServiceCall<'_>,
        ) -> Result<crate::ServiceResults, QueryEvaluationError> {
            let asked = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if endpoint == "urn:down" || endpoint == "urn:once" && asked > 0 {
                return Err(QueryEvaluationError::Service("down".into()));
            }
            let sent = query
                .split("<urn:s")
                .skip(1)
                .filter_map(|s| s.split('>').next());
            let row = |s: &str| {
                vec![
                    Some(Term::from(NamedNode::new_unchecked(format!("urn:s{s}")))),
                    Some(Term::from(NamedNode::new_unchecked("urn:ok"))),
                ]
            };
            let variables = ["s", "o"].map(Variable::new_unchecked).into();
            Ok(crate::ServiceResults {
                variables,
                rows: sent.map(row).collect(),
            })
        }
    }

    /// Spec: docs/ops/http-api.md, `budgets.query_memory`: what a query holds is charged to it, and no more. The items take two
    /// requests, of which the second fails: what the first gave is let go.
    #[test]
    fn a_call_that_failed_in_part_leaves_no_charge() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let iri = |text: &str| NamedNode::new_unchecked(format!("urn:{text}"));
        for n in 0..201 {
            let vector = nrese_engine::vector::lexical(&[1.0, n as f32]);
            let datatype =
                nrese_rdf::Datatype::new(NamedNode::new_unchecked(nrese_engine::vector::DATATYPE))
                    .unwrap();
            let vector = nrese_rdf::Literal::new_typed_literal(vector, datatype);
            for (p, o) in [("emb", Term::from(vector)), ("is", iri("item").into())] {
                tx.insert(
                    Quad::new(iri(&format!("s{n}")), iri(p), o, GraphName::DefaultGraph).as_ref(),
                );
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let services = Some(crate::Services(Arc::new(Half::default())));
        let ctx = Context::new(
            &snapshot,
            &QueryOptions {
                services,
                ..Default::default()
            },
            None,
            None,
        );
        let search = "SERVICE <urn:nrese:vector:search> { ?v <urn:nrese:vector:near> \"[1.0, 0.0]\"^^<urn:nrese:vector:vector> ; <urn:nrese:vector:k> 201 }";
        let (group, filter) = filtered(&format!(
            "VALUES ?k {{ <urn:item> }} ?s <urn:is> ?k ; <urn:emb> ?v . SERVICE SILENT <urn:once> {{ ?s <urn:q> ?o }} {search} FILTER(?s != <urn:none>)"
        ));
        let point = ctx.save();
        let found = ctx.eval(&GraphPattern::Filter {
            expr: filter,
            inner: Box::new(group),
        });
        let found = found.map_err(QueryEvaluationError::from).unwrap();
        assert_eq!(found.table.len(), 201);
        ctx.consumed(found);
        assert_eq!(
            ctx.table_charges.get(),
            Some(0),
            "a table's charge is held that no table has"
        );
        ctx.restore(point);
    }
}
