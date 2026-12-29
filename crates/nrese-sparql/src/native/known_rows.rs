//! A `DISTINCT` and an `EXISTS` started from the few rows they stand beside: whether these reach little
//! of what the pattern reads alone, and the pattern in parts, so that names nobody reads don't multiply.

use std::collections::BTreeMap;

use nrese_engine::TermId;
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::term::TriplePattern;
use nrese_sparql_syntax::visit::Node;

use super::{Context, GraphScope, NativeResult, ScanPattern, Slot, Solutions, pushdown};

/// The most known rows a pattern starts from: the index is asked for each of them what it reaches.
pub(super) const ASKED_ROWS: usize = 128;

impl Context<'_> {
    /// `pattern`, triples or `BIND`s over them, for a consumer that reads only `out` and takes copies
    /// out: the triples of each variable it doesn't read as a `SELECT DISTINCT` of their own, so that no
    /// two such variables multiply the rows. These first, while the rows are the known ones: there each is
    /// looked up. `None` for other patterns, where one triple has two such variables, for a search, whose
    /// triples belong together, and once the request is stopped.
    fn apart(&self, pattern: &GraphPattern, out: &[Variable]) -> Option<GraphPattern> {
        match pattern {
            GraphPattern::Bgp { patterns } if !super::search::may_hold(pattern) => {
                let mut parts: BTreeMap<Vec<Variable>, Vec<TriplePattern>> = BTreeMap::new();
                for t in patterns {
                    let patterns = vec![t.clone()];
                    let mut hidden =
                        super::sets::scope_with_blank_nodes(&GraphPattern::Bgp { patterns });
                    hidden.retain(|v| !out.contains(v));
                    (hidden.len() < 2 && !self.cancelled_now()).then_some(())?;
                    parts.entry(hidden).or_default().push(t.clone());
                }
                if parts.len() < 2 {
                    return Some(pattern.clone());
                }
                let part = |(hidden, patterns): (Vec<Variable>, Vec<TriplePattern>)| {
                    let inner = Box::new(GraphPattern::Bgp { patterns });
                    if hidden.is_empty() {
                        return *inner;
                    }
                    let mut variables = super::sets::scope_with_blank_nodes(&inner);
                    variables.retain(|v| out.contains(v));
                    let inner = Box::new(GraphPattern::Project { inner, variables });
                    GraphPattern::Distinct { inner }
                };
                let inputs = parts.into_iter().rev().map(part).collect();
                Some(GraphPattern::Join { inputs })
            }
            GraphPattern::Extend { inner, bindings }
                if !bindings.iter().any(|(_, e)| pushdown::per_solution(e)) =>
            {
                let read = bindings
                    .iter()
                    .flat_map(|(_, e)| super::expression_variables(e));
                let out: Vec<Variable> = out.iter().cloned().chain(read).collect();
                let (inner, bindings) = (self.apart(inner, &out)?, bindings.clone());
                let inner = Box::new(inner);
                Some(GraphPattern::Extend { inner, bindings })
            }
            GraphPattern::Union { inputs } => {
                let inputs = inputs
                    .iter()
                    .map(|p| self.apart(p, out))
                    .collect::<Option<_>>()?;
                Some(GraphPattern::Union { inputs })
            }
            _ => None,
        }
    }

    /// The distinct rows of `pattern` over `out` for a consumer that joins them with the `known` rows,
    /// a `DISTINCT` or an `EXISTS`: from these rows' values, where they reach little of what the pattern
    /// reads alone ([`Self::reach_little`]). `None` where they don't, or it can't start from them
    /// ([`Self::apart`]). And not over a merge of graphs: there no value can be looked up, and of some
    /// graphs the counts don't tell a reader's statements from the others'.
    pub(super) fn set_from(
        &self,
        known: &Solutions,
        pattern: &GraphPattern,
        out: &[Variable],
    ) -> NativeResult<Option<Solutions>> {
        // Its own triples: what a `BIND` in it gives is compared after them.
        let mut own = pattern;
        while let GraphPattern::Extend { inner, .. } = own {
            own = inner;
        }
        let taken_apart = matches!(own, GraphPattern::Bgp { .. } | GraphPattern::Union { .. });
        let merged = matches!(*self.graph.borrow(), GraphScope::Union);
        if !taken_apart || merged || known.table.len() > ASKED_ROWS {
            return Ok(None);
        }
        let mut shared = pushdown::certain(own);
        shared.retain(|v| known.column(v).is_some() && out.contains(v));
        if !self.reach_little(known, pattern, &shared) {
            return Ok(None);
        }
        // A copy of the pattern in parts, charged before it is made: every node in full. Without room for
        // it the pattern is evaluated alone. The keys are charged too, so they are made last.
        let mut held = super::Reservation::new(&*self.budget);
        let mut bytes = 0usize;
        pattern.find(&mut |node| {
            bytes = bytes.saturating_add(node.own_bytes_in_full());
            false
        });
        if held.charge_unrecorded(bytes).is_err() {
            return Ok(None);
        }
        let Some(parts) = self.apart(pattern, out) else {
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
    /// patterns: they are few beside the statements of each triple, as for a look ([`Self::looked_up`]), and
    /// have less than half of the smallest one's, for a node may have nearly all values of a property. What
    /// is read after that one is the pattern's solutions for these rows, or a check of each, where every
    /// triple brings one name at most that isn't `shared` with them, and of three or more all bring the
    /// same: two would multiply before a third ties them.
    fn reach_little(&self, known: &Solutions, pattern: &GraphPattern, shared: &[Variable]) -> bool {
        let rows = known.table.len();
        let mut much = |node: Node<'_>| {
            let Node::Pattern(GraphPattern::Bgp { patterns }) = node else {
                return false;
            };
            let mut new: Option<Variable> = None;
            let mut first: Option<(u64, ScanPattern)> = None;
            for triple in patterns {
                // A constant nobody knows: nothing to read alone. And a relation that is computed.
                let Some(scan) = self.scan_pattern(triple) else {
                    return true;
                };
                let mut own = scan.vars();
                own.retain(|v| !shared.contains(v));
                let another = |v: &Variable| new.get_or_insert_with(|| v.clone()) != v;
                let multiply = match patterns.len() {
                    1 => false,
                    2 => own.len() > 1,
                    _ => own.len() != 1 || own.iter().any(another),
                };
                let all = self.counted(&scan);
                // A name twice in a triple narrows no read of the index.
                if multiply
                    || scan.repeats_variable()
                    || !self.index_join(rows.saturating_mul(3), all)
                    || self.is_spatial(triple)
                    || self.cancelled_now()
                {
                    return true;
                }
                if first.as_ref().is_none_or(|(least, _)| all < *least) {
                    first = Some((all, scan));
                }
            }
            let Some((least, scan)) = first else {
                return true;
            };
            let of = |row: usize| {
                let mut scan = scan.clone();
                for slot in &mut scan.slots {
                    if let Slot::Var(v) = slot
                        && shared.contains(v)
                        && let Some(column) = known.column(v)
                    {
                        *slot = Slot::Const(TermId::from_raw(known.table.get(row, column)));
                    }
                }
                // Not kept: each row's is another pattern, which nothing asks for again.
                self.snapshot.estimate_in(self.model, &scan.quad_pattern())
            };
            let mut reached = 0u64;
            (0..rows).any(|row| {
                reached = reached.saturating_add(of(row));
                self.cancelled_now() || reached.saturating_mul(2) >= least
            })
        };
        !pattern.find(&mut much)
    }

    /// Whether the request is cancelled or past its time.
    fn cancelled_now(&self) -> bool {
        (self.cancellation.as_ref()).is_some_and(crate::CancellationToken::is_cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QueryOptions;
    use nrese_rdf::{GraphName, NamedNode, Quad};
    use nrese_sparql_syntax::{Query, SparqlParser};

    /// What can't start from the known rows holds nothing for having been asked: here for two names
    /// that nobody reads.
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
        let own = "SELECT ?s { ?s ?u ?v }";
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
            ctx.reach_little(&known, &inner, &variables[..1]),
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
