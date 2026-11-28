use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use nrese_owl::{Statement, Term};

use super::kept::{Heap, tree_bytes};
use super::kernel::Clause;

pub(super) type Endpoints = [Term; 2];
type Entries = BTreeMap<(Endpoints, Statement), Arc<Clause>>;
const SHARDS: usize = 64;

/// Most individuals need one small map. Nearly all of a hub's edge facts can
/// be shared with the preceding publication when a single pair changes.
#[derive(Clone, Default)]
pub(super) struct Facts {
    entries: Entries,
    sharded: Option<Arc<Shards>>,
    bytes: usize,
}

#[derive(Clone)]
struct Shards {
    hash: RandomState,
    entries: [Arc<Entries>; SHARDS],
}

impl Shards {
    fn locate(&self, pair: Endpoints) -> usize {
        self.hash.hash_one(pair) as usize % SHARDS
    }
}

impl Facts {
    pub(super) fn endpoints(stmt: Statement, clause: &Clause) -> Endpoints {
        let [s, _, o] = stmt.triple;
        if matches!(clause, Clause::ObjectAssertion(..)) {
            [s.min(o), s.max(o)]
        } else {
            [0, 0]
        }
    }

    fn entries_mut(&mut self, pair: Endpoints) -> &mut Entries {
        match &mut self.sharded {
            None => &mut self.entries,
            Some(shards) => {
                let index = shards.locate(pair);
                Arc::make_mut(&mut Arc::make_mut(shards).entries[index])
            }
        }
    }

    pub(super) fn insert(&mut self, stmt: Statement, clause: Arc<Clause>) -> bool {
        let pair = Self::endpoints(stmt, &clause);
        let bytes = clause.heap();
        let std::collections::btree_map::Entry::Vacant(slot) =
            self.entries_mut(pair).entry((pair, stmt))
        else {
            return false;
        };
        slot.insert(clause);
        self.bytes += bytes;
        if self.entries.len() > SHARDS {
            let empty = Arc::new(Entries::new());
            let mut shards = Shards {
                hash: RandomState::new(),
                entries: std::array::from_fn(|_| Arc::clone(&empty)),
            };
            for (key, clause) in std::mem::take(&mut self.entries) {
                let index = shards.locate(key.0);
                Arc::make_mut(&mut shards.entries[index]).insert(key, clause);
            }
            self.sharded = Some(Arc::new(shards));
        }
        true
    }

    pub(super) fn remove(&mut self, stmt: Statement, clause: &Clause) -> bool {
        let pair = Self::endpoints(stmt, clause);
        let Some(removed) = self.entries_mut(pair).remove(&(pair, stmt)) else {
            return false;
        };
        self.bytes -= removed.heap();
        true
    }

    pub(super) fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&Statement, &Clause)> {
        self.entries
            .iter()
            .chain(
                self.sharded
                    .iter()
                    .flat_map(|shards| shards.entries.iter().flat_map(|m| m.iter())),
            )
            .map(|((_, stmt), clause)| (stmt, clause.as_ref()))
    }

    pub(super) fn between(&self, pair: Endpoints) -> impl Iterator<Item = &Clause> {
        let entries = self
            .sharded
            .as_ref()
            .map_or(&self.entries, |shards| &shards.entries[shards.locate(pair)]);
        let min = Statement {
            triple: [0; 3],
            graph: 0,
        };
        entries
            .range((pair, min)..)
            .take_while(move |((ids, _), _)| *ids == pair)
            .map(|(_, clause)| clause.as_ref())
    }
}

impl Heap for Facts {
    fn heap(&self) -> usize {
        let storage =
            |entries: &Entries| tree_bytes::<((Endpoints, Statement), Arc<Clause>)>(entries.len());
        self.bytes
            + self.sharded.as_ref().map_or_else(
                || storage(&self.entries),
                |shards| {
                    size_of::<Shards>()
                        + shards
                            .entries
                            .iter()
                            .map(|entries| {
                                2 * size_of::<usize>() + size_of::<Entries>() + storage(entries)
                            })
                            .sum::<usize>()
                },
            )
    }
}
