//! A call to another server before a vector search, in a group with a `FILTER` around it.
//!
//! The call takes from the group the rows that the server knows nothing of, and the search ranks the nodes
//! left. So the group's nodes are ranked here, and their rows sent nearest first, [`BIND_CHUNK`] values a
//! request, until the server has known `k` of them. The others aren't sent. A value goes out once, with all its
//! rows, as two answers may tell other things of it: another blank node, another time.
//!
//! The filter only saves requests. Where the rows that pass have few values, these are asked about first: if
//! none is known, the group is empty; if some are, and no search further out ranks the group's rows, nothing
//! past the last of these is asked about. Where many pass, neither is done.

use std::collections::{HashMap, HashSet};

use nrese_engine::{TermId, TermKind};
use nrese_exec::computed_index;

use super::super::federation::ground;
use super::super::passing::{Handed, decided, out_of_room};
use super::super::{NativeError, bound_variables, pushdown};
use super::*;
use crate::service::BIND_CHUNK;

/// A `SERVICE` clause: its endpoint, its block, and whether it is `SILENT`.
pub(in super::super) type Call<'p> = (&'p NamedNodePattern, &'p GraphPattern, bool);

/// Whether one request carries `values`, each counted once.
fn few(mut values: impl Iterator<Item = Vec<u64>>) -> bool {
    let mut seen = HashSet::new();
    values.all(|value| {
        seen.insert(value);
        seen.len() <= BIND_CHUNK
    })
}

impl Context<'_> {
    /// `rows`, the solutions of `pattern`, joined to a call and then to a search: all of the `k` nearest
    /// nodes that the call leaves, or of those only what the filter around may let pass. `Err` gives the rows
    /// back: no such two, no room to rank them, or nothing is saved, as one request has them all or none can
    /// have their values.
    pub(in super::super) fn nearest_known(
        &self,
        rows: Solutions,
        pattern: &GraphPattern,
        (call, (name, block, _)): (Call<'_>, Call<'_>),
        (filter, above): Handed<'_>,
    ) -> NativeResult<Result<Solutions, Solutions>> {
        // Rows that name their endpoints would go to each of them, a piece at a time.
        let one = !is_search(call.0) && matches!(call.0, NamedNodePattern::NamedNode(_));
        if rows.table.len() <= BIND_CHUNK || !one || !is_search(name) || self.draws_in(call.1) {
            return Ok(Err(rows));
        }
        let search = parse(block)?;
        let mut shared = Vec::new();
        bound_variables(call.1, &mut shared);
        shared.retain(|v| rows.column(v).is_some());
        // A name the block may leave open joins each value sent, and vectors make a long request.
        let certain = pushdown::certain(call.1);
        let bounded = |v: &Variable| certain.contains(v) && *v != search.matched;
        let bounded = matches!(search.near, Near::Vector(_))
            && search.rank.is_none()
            && shared.iter().all(bounded);
        let shared: Vec<usize> = shared.iter().filter_map(|v| rows.column(v)).collect();
        let values = |row: usize| -> Vec<u64> {
            let value = |&column: &usize| rows.table.get(row, column);
            shared.iter().map(value).collect()
        };
        let sent = |&id: &u64| match computed_index(id) {
            Some(_) => ground(self, id).is_some(),
            None => {
                let kind = TermId::from_raw(id).kind();
                id != UNDEF && !matches!(kind, TermKind::BlankNode | TermKind::Triple)
            }
        };
        let len = rows.table.len();
        let nodes = rows.column(&search.matched).map(|at| rows.table.column(at));
        let Some(nodes) = nodes.filter(|nodes| {
            let all_sent = |&at: &usize| rows.table.column(at).iter().all(sent);
            let whole = few((0..len).map(values)) || nodes.contains(&UNDEF);
            bounded && !whole && shared.iter().all(all_sent)
        }) else {
            return Ok(Err(rows));
        };
        self.check()?;

        // Each row at the place of its value, which is the nearest of the value's rows, and the ranks by node.
        let held = self.charge_hash_table(8 * len);
        let ranked = held.and_then(|held| Ok((held, self.ranked(&search, nodes)?)));
        let (_held, hits) = match ranked {
            Err(error) if out_of_room(&error) => return Ok(Err(rows)),
            ranked => ranked?,
        };
        let ranks = hits
            .iter()
            .enumerate()
            .map(|(rank, (id, _))| (id.raw(), rank));
        let ranks: HashMap<u64, usize> = ranks.collect();
        self.check()?;
        let ranked = |row: usize| Some((*ranks.get(&nodes[row])?, row));
        let mut order: Vec<(usize, usize)> = (0..len).filter_map(ranked).collect();
        order.sort_unstable();
        let mut places: HashMap<Vec<u64>, (usize, usize)> = HashMap::new();
        let place = |at: (usize, usize)| (*places.entry(values(at.1)).or_insert(at), at.1);
        let mut order: Vec<((usize, usize), usize)> = order.into_iter().map(place).collect();
        order.sort_unstable();

        let known_nodes = |known: &Solutions| -> HashSet<u64> {
            let column = known.column(&search.matched).expect("the node's column");
            known.table.column(column).iter().copied().collect()
        };
        let passes = decided(filter, std::slice::from_ref(pattern));
        let passes = passes.map(|expr| self.filter_mask(&rows, &expr));
        if let Some(mask) = passes.transpose()?
            && few((0..len).filter(|&row| mask[row]).map(values))
        {
            let some = (0..len).filter(|&row| mask[row]);
            let Some(known) = self.answered(call, &rows, some)? else {
                return self.vector_given(rows, block).map(Ok);
            };
            if known.table.is_empty() {
                self.consumed(rows);
                return self.vector_given(known, block).map(Ok);
            }
            if above(&rows) {
                // Up to the last node known; of those known only the rows that pass.
                let there = known_nodes(&known);
                let last = there.iter().filter_map(|id| ranks.get(id)).max();
                let asked = |row: usize| mask[row] || !there.contains(&nodes[row]);
                order.retain(|((rank, _), row)| Some(rank) <= last && asked(*row));
            }
            self.consumed(known);
        }

        let (mut at, mut next, mut there) = (0, 0, HashSet::new());
        let (mut nearest, mut joined): (Vec<(TermId, f32)>, Option<Solutions>) = (Vec::new(), None);
        loop {
            self.check()?;
            let (from, mut seen) = (at, HashSet::new());
            while let Some(value) = order.get(at).map(|&(_, row)| values(row))
                && (seen.len() < BIND_CHUNK || seen.contains(&value))
            {
                seen.insert(value);
                at += 1;
            }
            let some = order[from..at].iter().map(|&(_, row)| row);
            let Some(known) = self.answered(call, &rows, some)? else {
                joined
                    .into_iter()
                    .for_each(|earlier| self.consumed(earlier));
                return self.vector_given(rows, block).map(Ok);
            };
            there.extend(known_nodes(&known));
            // A node is known by any of its rows, and kept with all: decided once all of them were sent, as are
            // those before the place of the next.
            let end = order.get(at).map_or(hits.len(), |((rank, _), _)| *rank);
            for &(id, distance) in &hits[next..end] {
                if nearest.len() < search.k && there.contains(&id.raw()) && self.used_as_object(id)
                {
                    nearest.push((id, distance));
                }
            }
            joined = Some(match joined {
                Some(earlier) if known.table.is_empty() => {
                    self.consumed(known);
                    earlier
                }
                Some(earlier) => self.union(earlier, known)?,
                None => known,
            });
            if nearest.len() == search.k || at == order.len() {
                break;
            }
            next = end;
        }
        self.consumed(rows);
        let mut found = Rows::new(&search);
        found.push(self, &search, nearest, None)?;
        let found = self.produced(found.into_solutions())?;
        self.join(joined.expect("one piece"), found).map(Ok)
    }

    /// The vectors among `nodes`, each of them, nearest to the vector of `search` first, as it orders them.
    fn ranked(
        &self,
        search: &Search,
        nodes: &[u64],
    ) -> NativeResult<ChargedVec<(TermId, f32), &Budget>> {
        let Near::Vector(vector) = &search.near else {
            unreachable!("a search for one vector")
        };
        let nodes: HashSet<u64> = nodes.iter().copied().collect();
        let query = VectorQuery {
            metric: search.metric,
            strategy: VectorStrategy::Exact,
            ..VectorQuery::new(vector.clone(), nodes.len())
        };
        let within = self.search_in()?;
        let found = self.vector_fetch(&within, &query, &|id| nodes.contains(&id.raw()))?;
        Ok(found.0)
    }

    /// The rows `some` of `rows` joined to the answer for them; `None` where a `SILENT` call failed: then each row
    /// stays, without values.
    fn answered(
        &self,
        (name, inner, silent): Call<'_>,
        rows: &Solutions,
        some: impl Iterator<Item = usize>,
    ) -> NativeResult<Option<Solutions>> {
        let mut table = IdTable::new(rows.table.width());
        some.for_each(|row| table.push_row(&rows.table.row(row)));
        let vars = rows.vars.clone();
        let piece = self.produced(Solutions {
            vars,
            table,
            ordered: false,
        })?;
        match self.service_found(name, inner, false, Some(&piece)) {
            Ok((found, _)) => self.join(piece, found).map(Some),
            Err(NativeError::Evaluation(error)) if silent && error.is_service_failure() => {
                self.consumed(piece);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}
