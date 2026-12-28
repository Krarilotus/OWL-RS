//! A `DISTINCT` and an `EXISTS` started from the few rows they stand beside: whether these reach little
//! of what the pattern reads alone, and the pattern in parts, so that names nobody reads don't multiply.

use std::collections::{BTreeMap, HashSet};

use nrese_engine::TermId;
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::GraphPattern;
use nrese_sparql_syntax::term::TriplePattern;
use nrese_sparql_syntax::visit::Node;

use super::{Context, NativeResult, PROBE_FACTOR, ScanPattern, Slot, Solutions, pushdown};

/// The most known rows of which each is looked up in the index: to see how much they reach
/// ([`Context::reach_little`]), or to answer an `EXISTS` ([`Context::looked_up`]). Evaluated, a pattern
/// is often a group walk: over few groups that costs less than reading more rows' values.
pub(super) const ASKED_ROWS: usize = 128;

impl Context<'_> {
    /// `pattern`, triples or `BIND`s over them, for a consumer that reads only `out` and takes copies
    /// out: the triples of each variable it doesn't read as a `SELECT DISTINCT` of their own, so that no
    /// two such variables multiply the rows, and each other triple by itself. In this order: what adds no
    /// name to the `keys` and the parts before it, for it can only reject a row before others multiply
    /// it; then the smallest; what nothing ties last. `None` for other patterns, where one triple has two
    /// such variables or a part hands out no name, so that nothing ties it, for a search, whose triples
    /// belong together, and once the request is stopped.
    fn apart(
        &self,
        pattern: &GraphPattern,
        out: &[Variable],
        keys: &[Variable],
    ) -> Option<GraphPattern> {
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
                    let inner = GraphPattern::Bgp { patterns };
                    let mut variables = super::sets::scope_with_blank_nodes(&inner);
                    variables.retain(|v| out.contains(v));
                    if hidden.is_empty() {
                        return (variables, inner);
                    }
                    let (inner, names) = (Box::new(inner), variables.clone());
                    let inner = Box::new(GraphPattern::Project { inner, variables });
                    (names, GraphPattern::Distinct { inner })
                };
                let free = parts.remove(&Vec::new()).unwrap_or_default();
                let free = free.into_iter().map(|t| (Vec::new(), vec![t]));
                let mut waiting: Vec<_> = free.chain(parts).map(part).collect();
                let named = |(names, _): &(Vec<Variable>, _)| !names.is_empty();
                waiting.iter().all(named).then_some(())?;
                waiting.sort_by(|a, b| self.estimate(&a.1).total_cmp(&self.estimate(&b.1)));
                let mut bound: HashSet<Variable> = keys.iter().cloned().collect();
                let mut inputs = Vec::with_capacity(waiting.len());
                while !waiting.is_empty() {
                    let order = |i: &usize| {
                        let names = &waiting[*i].0;
                        let new = names.iter().filter(|v| !bound.contains(v)).count();
                        (new == names.len(), new > 0)
                    };
                    let left = (0..waiting.len()).filter(|_| !self.cancelled_now());
                    let next = left.min_by_key(order)?;
                    let (names, part) = waiting.remove(next);
                    bound.extend(names);
                    inputs.push(part);
                }
                Some(GraphPattern::Join { inputs })
            }
            GraphPattern::Extend { inner, bindings }
                if !bindings.iter().any(|(_, e)| pushdown::per_solution(e)) =>
            {
                let read = bindings
                    .iter()
                    .flat_map(|(_, e)| super::expression_variables(e));
                let out: Vec<Variable> = out.iter().cloned().chain(read).collect();
                let (inner, bindings) = (self.apart(inner, &out, keys)?, bindings.clone());
                let inner = Box::new(inner);
                Some(GraphPattern::Extend { inner, bindings })
            }
            GraphPattern::Union { inputs } => {
                let inputs = inputs
                    .iter()
                    .map(|p| self.apart(p, out, keys))
                    .collect::<Option<_>>()?;
                Some(GraphPattern::Union { inputs })
            }
            _ => None,
        }
    }

    /// The distinct rows of `pattern` over `out` for a consumer that joins them with the `known` rows,
    /// a `DISTINCT` or an `EXISTS`: from these rows' values, where they reach little of what the pattern
    /// reads alone ([`Self::reach_little`]). `None` where they don't, or it can't start from them
    /// ([`Self::apart`]). And not over a merge of some graphs, whose statements the counts don't tell from the
    /// others': what a reader can't see would choose the order of the rows.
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
        if !taken_apart || self.merge_set.is_some() || !self.reach_little(known, pattern, out) {
            return Ok(None);
        }
        let mut shared = pushdown::certain(own);
        shared.retain(|v| out.contains(v) && known.column(v).is_some());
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
        let Some(parts) = self.apart(pattern, out, &shared) else {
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
    /// isn't among `out` is the pattern's own, though the rows may have one of that name. Only the first
    /// step from the rows is seen: beyond it a node may have thousands of values, so where a triple they
    /// don't touch is the smallest of three or more, the pattern starts there.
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
                // A constant nobody knows: nothing to read alone. And a relation that is computed.
                let Some(scan) = self.scan_pattern(triple) else {
                    return true;
                };
                if self.cancelled_now() || self.is_spatial(triple) {
                    return true;
                }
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
            // No triple touches the rows: there is nothing to start from.
            let Some((all, key, scan)) = first else {
                return true;
            };
            if all > least && patterns.len() > 2 {
                return true;
            }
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
            groups() && few >= self.distinct(&scan, &key, all)
                || rows <= ASKED_ROWS && reached().sum::<u64>().saturating_mul(2) >= least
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
