//! Plan parts answered from the result cache ([`crate::cache`]): every operator the
//! executor evaluates goes through [`Context::eval_cached`], which looks its part up,
//! waits for a query computing the same part, or computes it and offers the result.
//!
//! A part's key is the context's ([`CacheScope`]: everything a result depends on besides
//! the part: the snapshot, the read model, the dataset as resolved for the user's access,
//! the base IRI and the executor's options), the active graph, then the part's algebra
//! ([`super::cache_key`]). Its result is kept with its variables by number and its
//! computed terms by position, so a hit in another query is renamed and renumbered into
//! that query's own.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest, Sha256};

use nrese_engine::SnapshotIdentity;
use nrese_exec::{IdTable, computed_index};
use nrese_rdf::Variable;
use nrese_sparql_syntax::algebra::{Expression, GraphPattern};
use nrese_sparql_syntax::term::TriplePattern;
use nrese_sparql_syntax::visit::{Node, triple_bytes};

use super::cache_key::Encoder;
use super::{Context, GraphScope, NativeResult, RangedScan, ScanPattern, Solutions};
use crate::cache::{Claim, Key, Part, PinRequest, ResultCache};
use crate::dataset::GraphSet;
use crate::results::{CancellationToken, QueryEvaluationError};

/// The computed terms a result's table holds, as a part numbers them: computed ids are the
/// query's own, renumbered from 0 in the order the table first holds them.
#[derive(Default)]
struct Held {
    /// Each one's position in the query's computed terms, in the part's order.
    order: Vec<usize>,
    /// Each held id's id in the part.
    local: nrese_exec::IdMap<u64>,
}

/// The cache and what every key of a context starts with.
pub(super) struct CacheScope {
    /// The cache the context's snapshot admits into: the store's for a published snapshot,
    /// its version's own for an unpublished one ([`ResultCache::for_admission`]).
    cache: Arc<ResultCache>,
    /// The store's, for the contexts this one makes ([`Context::child_cache`]).
    shared: Arc<ResultCache>,
    snapshot: SnapshotIdentity,
    /// What doesn't change between a context and the ones it makes (the base IRI, the
    /// user's access), for [`Context::child_cache`].
    fixed: Arc<[u8]>,
    /// `fixed` and the context's options.
    context: Vec<u8>,
}

impl Context<'_> {
    /// The cache scope of this context: `fixed` (the base IRI, the access) and the
    /// options that decide its results, in the cache the context's own snapshot admits into
    /// beside the store's `shared` one: the store's for a
    /// published snapshot, its version's own for an unpublished one.
    pub(super) fn cache_scope(
        &self,
        shared: Arc<ResultCache>,
        fixed: Arc<[u8]>,
    ) -> Arc<CacheScope> {
        let admission = self.snapshot.admission();
        let cache = ResultCache::for_admission(&shared, admission, &self.memory);
        let listed = |set: &GraphSet| match set {
            GraphSet::Only(graphs) | GraphSet::AllBut(graphs) | GraphSet::Scoped(graphs) => {
                graphs.len()
            }
        };
        let graphs =
            self.merge_set.as_ref().map_or(0, listed) + self.named.as_ref().map_or(0, Vec::len);
        let mut encoder = Encoder::default();
        // What follows takes 8 bytes for each graph listed, and less than 64 besides.
        encoder.bytes.reserve_exact(fixed.len() + 64 + 8 * graphs);
        encoder.bytes.extend_from_slice(&fixed);
        encoder.tag(self.model as u8);
        // Every graph, the listed ones, or every graph but the listed ones: each told apart
        // (a list's length is never u64::MAX - 1).
        let (merged, left_out) = match &self.merge_set {
            None => (None, false),
            Some(crate::dataset::GraphSet::Only(graphs)) => (Some(graphs), false),
            Some(crate::dataset::GraphSet::Scoped(graphs)) => {
                encoder.number(u64::MAX - 2);
                (Some(graphs), false)
            }
            Some(crate::dataset::GraphSet::AllBut(graphs)) => (Some(graphs), true),
        };
        if left_out {
            encoder.number(u64::MAX - 1);
        }
        for graphs in [merged, self.named.as_ref()] {
            match graphs {
                Some(graphs) => {
                    encoder.number(graphs.len() as u64);
                    for graph in graphs {
                        encoder.number(graph.raw());
                    }
                }
                None => encoder.number(u64::MAX),
            }
        }
        for flag in [
            self.as_written,
            self.spatial_rewrite,
            self.equality_closed,
            self.late.is_some(),
            self.service_denied,
        ] {
            encoder.tag(u8::from(flag));
        }
        encoder.number(self.cross_chunk_rows as u64);
        encoder.number(self.stream_rows.map_or(u64::MAX, |rows| rows as u64));
        // A reader's searches rank and select differently: their results are their own. A
        // global context's bytes stay as they were; a reader's have one more, a tag no key
        // continues a global context's with (the active graph's tags, `key_start`), so the
        // two never share a key.
        if self.search_scope == crate::SearchScope::Reader {
            encoder.tag(b'R');
        }
        Arc::new(CacheScope {
            cache,
            shared,
            snapshot: self.snapshot.identity(),
            fixed,
            context: encoder.bytes,
        })
    }

    /// The cache scope of a context made from this one (with its own snapshot, whose
    /// admission decides its cache, and options).
    pub(super) fn child_cache(&self, child: &Context<'_>) -> Option<Arc<CacheScope>> {
        let scope = self.cache.as_ref()?;
        Some(child.cache_scope(Arc::clone(&scope.shared), Arc::clone(&scope.fixed)))
    }

    /// The cache scope with the admission of the snapshot it was made for: what an
    /// admission takes. `None` without a cache.
    fn admission(&self) -> Option<(&CacheScope, nrese_engine::Admission<'_>)> {
        Some((self.cache.as_deref()?, self.snapshot.admission()))
    }

    /// An encoder holding the start of every key of this context: its options and the
    /// active graph. Its room is reserved once, `weight` bytes, no more than its key was charged.
    fn key_start(&self, scope: &CacheScope, weight: usize) -> Encoder {
        let mut encoder = Encoder::default();
        encoder.bytes.reserve_exact(weight);
        encoder.bytes.extend_from_slice(&scope.context);
        match &*self.graph.borrow() {
            GraphScope::Default => encoder.tag(b'd'),
            GraphScope::Union => encoder.tag(b'u'),
            GraphScope::Named(graph) => {
                encoder.tag(b'n');
                encoder.number(graph.raw());
            }
            GraphScope::Variable(variable) => {
                encoder.tag(b'v');
                encoder.var(variable);
            }
            GraphScope::Missing => encoder.tag(b'm'),
        }
        encoder
    }

    /// `pattern`'s key bytes and its variables by number, or those of a `Slice` of it that is
    /// its `first` solution alone, a part of its own; `None` if it isn't cached. Not
    /// yet a [`Key`]: a claim makes its own (under its admission), and a key is hashed when
    /// it is made.
    fn cache_key(
        &self,
        scope: &CacheScope,
        pattern: &GraphPattern,
        weight: usize,
        first: bool,
    ) -> Option<(Arc<[u8]>, Vec<Variable>)> {
        let mut encoder = self.key_start(scope, weight);
        if first {
            encoder.tag(b'S');
        }
        encoder.pattern(pattern).ok()?;
        if first {
            encoder.number(0);
            encoder.number(1);
        }
        Some((encoder.bytes.into(), encoder.vars))
    }

    fn cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    /// Evaluates `pattern` through the result cache, if the context has one; `step` is its
    /// step in EXPLAIN's trace, marked when the result came from the cache.
    pub(super) fn eval_cached(
        &self,
        pattern: &GraphPattern,
        step: Option<usize>,
    ) -> NativeResult<Solutions> {
        let pin = self.pin.borrow_mut().take();
        let first = self.first.take();
        // Where the first solution is enough, it is on every way out of the cache.
        let evaluate = || match first {
            true => self.check().and_then(|()| self.slice(pattern, 0, Some(1))),
            false => self.eval_operator(pattern),
        };
        let Some((scope, token)) = self.admission() else {
            return evaluate();
        };
        // Given rows: nothing to save. A basic graph pattern's joins are parts of their
        // own, the whole pattern's among them ([`Joins`]).
        let trivial = matches!(
            pattern,
            GraphPattern::Values { .. } | GraphPattern::Bgp { .. }
        );
        if trivial && !first && pin.is_none() {
            return evaluate();
        }
        // The key writes the pattern out, and is held while the part is evaluated: weighed
        // and charged before it is written, twice over for its growth. Without room for it,
        // the part is evaluated without the cache, as a whole answer is; a pin is refused.
        // Where no key is needed any more, it goes before the part is evaluated.
        let weight = nrese_sparql_syntax::visit::Node::Pattern(pattern).held_bytes();
        let budget = match pin {
            Some(_) => Arc::clone(&self.budget),
            None => scope.cache.key_budget(weight, &self.memory),
        };
        let mut key_held = nrese_exec::Reservation::new(budget);
        if let Err(refused) = key_held.charge(weight.saturating_mul(2)) {
            return match pin {
                Some(_) => Err(QueryEvaluationError::from(refused).into()),
                None => evaluate(),
            };
        }
        let Some((key, vars)) = self.cache_key(scope, pattern, weight, first) else {
            if pin.is_some() {
                return Err(QueryEvaluationError::Argument(
                    "the query can't be pinned: it calls RAND, NOW, UUID, STRUUID or BNODE, \
                     or reads a SERVICE"
                        .to_owned(),
                )
                .into());
            }
            drop(key_held);
            return evaluate();
        };
        // A LIMIT for a basic graph pattern: its rows are some of the part's, so they
        // aren't kept; the whole part's rows will do.
        if self.limit.get().is_some() {
            let found = scope.cache.lookup(&Key::new(scope.snapshot, key));
            drop(key_held);
            return match found {
                Some(part) => self.solutions_of(&part, &vars, step, "hit"),
                None => evaluate(),
            };
        }
        match scope.cache.claim(token, &key, pin.as_ref()) {
            Claim::Hit(part) => {
                drop((key, key_held));
                self.solutions_of(&part, &vars, step, "hit")
            }
            Claim::Wait(flight) => match flight.wait(|| self.cancelled()) {
                Err(()) => Err(QueryEvaluationError::Cancelled.into()),
                Ok(Some(part)) => {
                    scope.cache.note_shared();
                    self.solutions_of(&part, &vars, step, "shared")
                }
                Ok(None) => {
                    drop((key, key_held));
                    evaluate()
                }
            },
            Claim::Bypass if pin.is_some() => Err(QueryEvaluationError::Argument(
                "the store changed while the result was pinned; pin it again".to_owned(),
            )
            .into()),
            Claim::Bypass => {
                drop((key, key_held));
                evaluate()
            }
            Claim::Compute(computing) => {
                let start = Instant::now();
                // On an error the claim is dropped: whoever waits computes it. A request
                // refused for something past a limit publishes nothing: the part may
                // lack its value or its row.
                let solutions = evaluate()?;
                self.built_within()?;
                let cost = start.elapsed();
                // Weighed whole, its computed terms too, before any of them is copied; by its
                // id table first, which no terms make lighter. A pin request always makes its
                // part; a pin the cache can't hold is refused by `finish`.
                #[cfg(test)]
                around_weighing(&scope.cache, token, &key, true);
                // One that may lack a row isn't kept: the part alone would have it.
                let whole = !self.too_deep.get();
                let wants = |bytes| pin.is_some() || whole && computing.wants(bytes, cost);
                let held = wants(solutions.table.memory_bytes()).then(|| self.held(&solutions));
                let held = held.filter(|held| wants(self.part_bytes(&solutions, held)));
                #[cfg(test)]
                around_weighing(&scope.cache, token, &key, false);
                let wanted = held.is_some();
                let part = held.and_then(|held| self.to_part(&solutions, &vars, &held));
                if pin.is_some() && wanted && part.is_none() {
                    return Err(QueryEvaluationError::Unexpected(
                        "the result has a column its key doesn't name; not pinned".to_owned(),
                    )
                    .into());
                }
                computing
                    .finish(part, cost)
                    .map_err(QueryEvaluationError::Argument)?;
                Ok(solutions)
            }
        }
    }

    /// The computed terms `solutions` holds ([`Held`]), found without copying any.
    fn held(&self, solutions: &Solutions) -> Held {
        let mut held = Held::default();
        if self.computed.borrow().is_empty() {
            return held;
        }
        for column in solutions.table.columns() {
            for &id in column {
                if let Some(index) = computed_index(id) {
                    held.local.entry(id).or_insert_with(|| {
                        held.order.push(index as usize);
                        nrese_exec::computed_id(held.order.len() as u64 - 1)
                    });
                }
            }
        }
        held
    }

    /// What `solutions` takes as a part, the computed terms it holds (`held`) included.
    fn part_bytes(&self, solutions: &Solutions, held: &Held) -> usize {
        let computed = self.computed.borrow();
        let terms = held.order.iter().map(|&index| &computed[index]);
        Part::bytes_of(&solutions.table, solutions.vars.len(), terms)
    }

    /// `solutions` as a part with variables by number (`vars`) and the computed terms it
    /// holds (`held`) by position; `None` if it has a column the key doesn't number.
    fn to_part(&self, solutions: &Solutions, vars: &[Variable], held: &Held) -> Option<Part> {
        let numbers = solutions
            .vars
            .iter()
            .map(|v| vars.iter().position(|w| w == v).map(|n| n as u32))
            .collect::<Option<Vec<u32>>>()?;
        if held.order.is_empty() {
            return Some(Part {
                vars: numbers,
                table: solutions.table.clone(),
                ordered: solutions.ordered,
                computed: Vec::new(),
            });
        }
        let computed = self.computed.borrow();
        let terms: Vec<_> = held.order.iter().map(|&i| computed[i].clone()).collect();
        let columns = solutions
            .table
            .columns()
            .iter()
            .map(|column| {
                column
                    .iter()
                    .map(|&id| match computed_index(id) {
                        Some(_) => held.local[&id],
                        None => id,
                    })
                    .collect()
            })
            .collect();
        #[cfg(test)]
        LARGEST_PART_COPY.with(|largest| {
            let copied = terms.iter().map(crate::cache::term_heap).sum::<usize>();
            largest.set(largest.get().max(copied));
        });
        Some(Part {
            vars: numbers,
            table: IdTable::from_columns(columns),
            ordered: solutions.ordered,
            computed: terms,
        })
    }

    /// The solutions of a cached part in this query: its variables by `vars`, its
    /// computed terms as this query's ids. Marks EXPLAIN's `step` with `how`.
    fn solutions_of(
        &self,
        part: &Part,
        vars: &[Variable],
        step: Option<usize>,
        how: &'static str,
    ) -> NativeResult<Solutions> {
        let names = part
            .vars
            .iter()
            .map(|&n| vars.get(n as usize).cloned())
            .collect::<Option<Vec<Variable>>>()
            .ok_or_else(|| {
                QueryEvaluationError::Unexpected(
                    "a cached part numbers another key's variables".into(),
                )
            })?;
        let table = match part.computed.is_empty() {
            true => part.table.clone(),
            false => {
                let mut ids = Vec::with_capacity(part.computed.len());
                for term in &part.computed {
                    ids.push(self.id(term)?);
                }
                IdTable::from_columns(
                    part.table
                        .columns()
                        .iter()
                        .map(|column| {
                            column
                                .iter()
                                .map(|&id| computed_index(id).map_or(id, |i| ids[i as usize]))
                                .collect()
                        })
                        .collect(),
                )
            }
        };
        if let (Some(trace), Some(step)) = (&self.trace, step) {
            trace.borrow_mut()[step].cache = Some(how);
        }
        self.produced(Solutions {
            vars: names,
            table,
            ordered: part.ordered,
        })
    }

    /// Evaluates the query's whole pattern, pinning its result under `pin`'s name.
    pub(super) fn eval_root(
        &self,
        pattern: &GraphPattern,
        pin: Option<&PinRequest>,
    ) -> NativeResult<Solutions> {
        if let Some(pin) = pin {
            // Pins live in the store's cache alone: unpublished state can't pin, as a
            // transaction view, whose cache is off, can't.
            let unpublished = matches!(self.snapshot.admission(), nrese_engine::Admission::Own(_));
            if self.cache.is_none() || unpublished {
                return Err(QueryEvaluationError::Argument(
                    "the result cache is off: nothing can be pinned".to_owned(),
                )
                .into());
            }
            *self.pin.borrow_mut() = Some(pin.clone());
        }
        let solutions = self.eval(pattern);
        debug_assert!(!self.first.get(), "the root takes the mark");
        solutions
    }
}

/// The key of `query`'s whole answer written in `format` (the media type with its
/// parameters) on `snapshot`, for a caller whose answer depends on `context` too: its
/// context, the format, the caller's context, the QL rewriting, the query form with a CONSTRUCT's
/// template, and its pattern as parsed (the answer is the query's, however it is planned);
/// for a SELECT, the names its answer shows, in order: the pattern numbers its variables
/// (parts of renamed queries share answers), but these bytes hold the names in their header.
/// `None` if the query isn't cached (no cache, a volatile query, pre-bound variables). These
/// are its part bytes: the cache keys them by the admission's snapshot. The mode the query is
/// evaluated in ([`Context::for_query`]) is not among them: it follows from them. `weight` is
/// what the caller charged for them.
pub(crate) fn output_key(
    snapshot: &nrese_engine::Snapshot,
    query: &nrese_sparql_syntax::Query,
    options: &crate::QueryOptions,
    format: &str,
    context: &[u8],
    weight: usize,
) -> Option<Arc<[u8]>> {
    use nrese_sparql_syntax::Query;
    if options.pre_bound.is_some() {
        return None;
    }
    let ctx = Context::in_mode(
        snapshot,
        options,
        super::query_dataset(query),
        super::query_base(query),
        options.as_written,
        (false, false, true),
    );
    // A canonical view the budgets refused: the answer is that refusal, never a cached one
    // (the context reads the snapshot as given meanwhile).
    if ctx.canonical_refused.is_some() {
        return None;
    }
    let scope = ctx.cache.as_ref()?;
    let mut encoder = ctx.key_start(scope, weight);
    encoder.tag(b'S');
    // The answer is the context's reading of `snapshot`, which the cache keys it by: where
    // the context reads another view of it (canonical answers read a view with an identity
    // of its own), that view's equality and canonical modes are part of these bytes too.
    // One presence byte first, in the same place in every key, so a key
    // with them and one without never meet.
    let read = ctx.snapshot.identity();
    if read == snapshot.identity() {
        encoder.tag(b'-');
    } else {
        encoder.tag(b'r');
        encoder.number(read.equality.map_or(u64::MAX, nrese_engine::TermId::raw));
        encoder.tag(u8::from(read.canonical));
    }
    encoder.text(format);
    encoder.number(context.len() as u64);
    encoder.bytes.extend_from_slice(context);
    // The QL rewriting changes the answer of the query as parsed (parts see it in the
    // algebra they evaluate): its closure and bounds; its TBox is the snapshot's.
    match super::ql_rewriting(query, options) {
        Some(ql) => {
            encoder.tag(b'q');
            for value in ql.fingerprint() {
                encoder.number(value);
            }
        }
        None => encoder.tag(b'-'),
    }
    let pattern = match query {
        Query::Select { pattern, .. } => {
            encoder.tag(b's');
            pattern
        }
        Query::Ask { pattern, .. } => {
            encoder.tag(b'a');
            pattern
        }
        Query::Describe { pattern, .. } => {
            encoder.tag(b'd');
            pattern
        }
        Query::Construct {
            template, pattern, ..
        } => {
            encoder.tag(b'c');
            encoder.number(template.len() as u64);
            for triple in template {
                encoder.triple(triple).ok()?;
            }
            pattern
        }
    };
    encoder.pattern(pattern).ok()?;
    if let Query::Select { pattern, .. } = query {
        // The projection under the solution modifiers; else every variable, in the
        // pattern's numbering.
        let mut top = pattern;
        let names = loop {
            match top {
                GraphPattern::Slice { inner, .. }
                | GraphPattern::Distinct { inner }
                | GraphPattern::Reduced { inner }
                | GraphPattern::OrderBy { inner, .. } => top = inner,
                GraphPattern::Project { variables, .. } => break variables.clone(),
                _ => break encoder.vars.clone(),
            }
        };
        encoder.tag(b'N');
        encoder.number(names.len() as u64);
        for name in &names {
            encoder.text(name.as_str());
        }
    }
    Some(encoder.bytes.into())
}

/// A basic graph pattern as [`Context::bgp`] joins it: its triples, their scans and range
/// hints, the join order, and the filter conjuncts it was given. A prefix of the order is
/// a part too (QLever caches every join of its plan): its rows are the prefix's triples
/// joined, with the conjuncts applied that read only their variables.
pub(super) struct Joins<'p, 'e> {
    pub(super) triples: &'p [TriplePattern],
    pub(super) scans: &'p [ScanPattern],
    pub(super) ranged: &'p [Option<RangedScan<'p>>],
    pub(super) order: &'p [usize],
    /// The conjuncts as given, before the joins applied any.
    pub(super) filters: &'p [(&'e Expression, Vec<Variable>)],
    /// The prefixes' keys, made when the cache is first asked ([`PrefixKeys`]).
    pub(super) keys: OnceCell<Option<PrefixKeys>>,
}

/// The keys of a basic graph pattern's prefixes, chained: prefix k's key holds the digest
/// of prefix k − 1's, the k-th triple with its range hint, and the conjuncts that apply
/// from k on. Each key is a few dozen bytes and all of them O(n) to make, where each
/// spelled out its whole prefix: a pattern of n triples took O(n²) bytes and O(n³) time to
/// key, before and after every join (a path of 1,000 steps, 12 October 2026). Equal
/// prefixes still share an entry: the chain is a function of the prefix, its variables
/// numbered as they first occur; a SHA-256 link keeps distinct prefixes apart.
pub(super) struct PrefixKeys {
    /// Prefix k's key at k − 1; none from a triple or conjunct that can't be keyed on.
    keys: Vec<Option<Key>>,
    /// The variables by number, in the order they are first written.
    vars: Vec<Variable>,
    /// How many of them prefix k's key has numbered, at k − 1.
    numbered: Vec<usize>,
    /// The prefix length from which each variable is bound.
    bound_at: HashMap<Variable, usize>,
    /// The keys' charge ([`ResultCache::key_budget`]).
    held: nrese_exec::Reservation,
}

impl PrefixKeys {
    /// Prefix `length`'s key and its variables by number.
    fn key(&self, length: usize) -> Option<(&Key, &[Variable])> {
        let key = self.keys.get(length.checked_sub(1)?)?.as_ref()?;
        Some((key, &self.vars[..self.numbered[length - 1]]))
    }

    /// The prefix length from which a conjunct reading `read` applies; `None` if no
    /// prefix binds them all.
    fn applies_from(&self, read: &[Variable]) -> Option<usize> {
        read.iter()
            .try_fold(1, |from: usize, v| Some(from.max(*self.bound_at.get(v)?)))
    }
}

impl Context<'_> {
    /// [`PrefixKeys`] for `joins`, made once, in one pass over its order: O(n + the
    /// conjuncts).
    fn prefix_keys<'j>(&self, joins: &'j Joins<'_, '_>) -> Option<&'j PrefixKeys> {
        joins
            .keys
            .get_or_init(|| {
                let scope = self.cache.as_ref()?;
                // Only prefixes of two patterns or more are cached ([`Self::cached_prefix`]).
                if joins.order.len() < 2 {
                    return None;
                }
                let mut bound_at = HashMap::new();
                for (step, &i) in joins.order.iter().enumerate() {
                    for v in joins.scans[i].vars() {
                        bound_at.entry(v).or_insert(step + 1);
                    }
                }
                let mut encoder = self.key_start(scope, 0);
                encoder.tag(b'Q');
                let start = encoder.bytes.len();
                // One budget for the chain, by the weight of all of it: the sum of its keys'.
                let conjuncts =
                    (joins.filters.iter()).map(|(c, _)| Node::Expression(c).held_bytes());
                let ranges = joins.ranged.iter().flatten().map(|(_, r)| 16 * r.len());
                let weights = joins.triples.iter().map(triple_bytes).chain(conjuncts);
                let weight =
                    weights.chain(ranges).sum::<usize>() + joins.order.len() * (start + 64);
                let budget = scope.cache.key_budget(weight, &self.memory);
                let mut keys = PrefixKeys {
                    keys: Vec::with_capacity(joins.order.len()),
                    vars: Vec::new(),
                    numbered: Vec::with_capacity(joins.order.len()),
                    bound_at,
                    held: nrese_exec::Reservation::new(budget),
                };
                let applies: Vec<Option<usize>> = joins
                    .filters
                    .iter()
                    .map(|(_, read)| keys.applies_from(read))
                    .collect();
                let mut link = [0u8; 32];
                let mut keyed = true;
                for (step, &i) in joins.order.iter().enumerate() {
                    let length = step + 1;
                    // Weighed and charged before it is written, twice over
                    // (the encoder's bytes and the key's): without room, no longer prefix is.
                    let applied = joins.filters.iter().zip(&applies);
                    let conjuncts = applied.filter(|(_, from)| **from == Some(length));
                    let conjuncts = conjuncts.map(|((c, _), _)| Node::Expression(c).held_bytes());
                    let ranges = joins.ranged[i].as_ref().map_or(0, |(_, r)| 16 * r.len());
                    let triple = triple_bytes(&joins.triples[i]) + start + 64 + ranges;
                    let weight = triple + conjuncts.sum::<usize>();
                    keyed = keyed && keys.held.charge(weight.saturating_mul(2)).is_ok();
                    encoder.bytes.truncate(start);
                    encoder.number(length as u64);
                    encoder.bytes.extend_from_slice(&link);
                    keyed = keyed && encoder.triple(&joins.triples[i]).is_ok();
                    match joins.ranged[i] {
                        Some((_, ranges)) => {
                            encoder.number(ranges.len() as u64);
                            for (low, high) in ranges {
                                encoder.number(low.raw());
                                encoder.number(high.raw());
                            }
                        }
                        None => encoder.number(u64::MAX),
                    }
                    for ((conjunct, _), from) in joins.filters.iter().zip(&applies) {
                        if keyed && *from == Some(length) {
                            encoder.tag(b'F');
                            keyed = encoder.expression(conjunct).is_ok();
                        }
                    }
                    keys.keys.push(keyed.then(|| {
                        #[cfg(test)]
                        KEY_BYTES.with(|bytes| bytes.set(bytes.get() + encoder.bytes.len()));
                        link = Sha256::digest(&encoder.bytes).into();
                        Key::new(scope.snapshot, encoder.bytes.as_slice().into())
                    }));
                    keys.numbered.push(encoder.vars.len());
                }
                keys.vars = encoder.vars;
                Some(keys)
            })
            .as_ref()
    }

    /// The longest prefix of `joins`' order (of at least two patterns) that the result
    /// cache holds, and its length; the conjuncts it applied are removed from `filters`.
    /// Under a LIMIT (`whole`) only the whole pattern's rows will do: a prefix's would
    /// be cut by the joins after it. On a hit, `hit` is told its length before its rows are
    /// made, so what the prefix replaces is released first.
    pub(super) fn cached_prefix(
        &self,
        joins: &Joins<'_, '_>,
        filters: &mut Vec<(&Expression, Vec<Variable>)>,
        whole: bool,
        hit: impl FnOnce(usize),
    ) -> NativeResult<Option<(Solutions, usize)>> {
        let (Some(scope), Some(keys)) = (&self.cache, self.prefix_keys(joins)) else {
            return Ok(None);
        };
        let shortest = match whole {
            true => joins.order.len().max(2),
            false => 2,
        };
        for length in (shortest..=joins.order.len()).rev() {
            let Some((key, vars)) = keys.key(length) else {
                continue;
            };
            let Some(part) = scope.cache.lookup(key) else {
                continue;
            };
            hit(length);
            let start = Instant::now();
            let solutions = self.solutions_of(&part, vars, None, "hit")?;
            filters.retain(|(_, read)| keys.applies_from(read).is_none_or(|from| from > length));
            if let Some(trace) = &self.trace {
                let detail = joins.order[..length]
                    .iter()
                    .map(|&i| joins.triples[i].to_string())
                    .collect::<Vec<_>>()
                    .join(" . ");
                trace.borrow_mut().push(crate::query::PlanStep {
                    depth: self.depth.get(),
                    operator: "joins".to_owned(),
                    detail,
                    estimated_rows: None,
                    rows: solutions.table.len() as u64,
                    micros: start.elapsed().as_micros() as u64,
                    cache: Some("hit"),
                });
            }
            return Ok(Some((solutions, length)));
        }
        Ok(None)
    }

    /// Offers the rows of the first `length` patterns of `joins`' order, joined in `cost`,
    /// to the result cache.
    pub(super) fn offer_prefix(
        &self,
        joins: &Joins<'_, '_>,
        length: usize,
        solutions: &Solutions,
        cost: std::time::Duration,
    ) {
        let (Some((scope, token)), Some(keys)) = (self.admission(), self.prefix_keys(joins)) else {
            return;
        };
        // A request refused for a triple term past the ceiling publishes nothing: the rows
        // may lack the ones its filters dropped.
        if length < 2 || self.built_within().is_err() {
            return;
        }
        let Some((key, vars)) = keys.key(length) else {
            return;
        };
        // Weighed by its id table first, then whole, its computed terms too, before any of
        // them is copied.
        let table = solutions.table.memory_bytes();
        scope.cache.offer(token, &key.part, table, cost, || {
            let held = self.held(solutions);
            let bytes = self.part_bytes(solutions, &held);
            (bytes, move || {
                let part = self.to_part(solutions, vars, &held)?;
                Some(crate::cache::Payload::Part(Arc::new(part)))
            })
        });
    }
}

#[cfg(test)]
thread_local! {
    /// The bytes of the prefix keys made ([`PrefixKeys`]): the guard that they are linear in
    /// a pattern's length.
    static KEY_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The most heap bytes of computed terms one part has copied ([`Context::to_part`]).
    static LARGEST_PART_COPY: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// A test's hook around a claimed part's weighing ([`around_weighing`]).
    static AROUND_WEIGHING: std::cell::Cell<Option<WeighingHook>> =
        const { std::cell::Cell::new(None) };
}

/// Called with the cache, the admission and the part's key, and `true` right before the
/// computing query weighs its part, `false` right after: what other queries do meanwhile.
#[cfg(test)]
type WeighingHook = fn(&ResultCache, nrese_engine::Admission<'_>, &Arc<[u8]>, bool);

/// Runs the hook a test set in [`AROUND_WEIGHING`], if any.
#[cfg(test)]
fn around_weighing(
    cache: &ResultCache,
    token: nrese_engine::Admission<'_>,
    part: &Arc<[u8]>,
    before: bool,
) {
    if let Some(hook) = AROUND_WEIGHING.with(std::cell::Cell::get) {
        hook(cache, token, part, before);
    }
}

#[cfg(test)]
mod tests {
    use nrese_rdf::{GraphName, NamedNode, Quad};
    use nrese_sparql_syntax::SparqlParser;

    use crate::results::QueryEvaluationError;
    use crate::{QueryOptions, QueryResults, ResultCache, evaluate_query};

    /// Spec: an ASK's root, evaluated without the `LIMIT 1` that EXPLAIN shows around it, is kept
    /// under the same key, byte for byte, with its variables numbered the same; and never under
    /// the key of the whole pattern, whose rows it lacks.
    #[test]
    fn an_ask_is_keyed_as_the_limit_of_one_it_stands_for() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let snapshot = engine.snapshot();
        let plain = QueryOptions {
            result_cache: Some(std::sync::Arc::new(ResultCache::new(1 << 20))),
            ..QueryOptions::default()
        };
        let given = [(
            nrese_rdf::Variable::new_unchecked("o"),
            nrese_rdf::Literal::from(7).into(),
        )];
        let put_in = QueryOptions {
            pre_bound: Some(std::sync::Arc::new(given.into())),
            ..plain.clone()
        };
        for body in [
            "?s <urn:p> ?o",
            "?s <urn:p> ?o . ?o <urn:q> _:b",
            "{ ?s <urn:p> ?o } UNION { ?s <urn:q> ?o BIND(STR(?o) AS ?t) }",
            "{ SELECT ?o { ?s <urn:p> ?o } }",
            "{ SELECT DISTINCT ?s { ?s <urn:p> ?o } ORDER BY ?s LIMIT 3 }",
            "?s <urn:p> ?o OPTIONAL { ?s <urn:q> ?z } FILTER(?s != 8)",
            "GRAPH ?g { ?s <urn:p>/<urn:q>* ?o }",
        ] {
            let text = format!("ASK {{ {body} }}");
            let query = SparqlParser::new().parse_query(&text).unwrap();
            for options in [&plain, &put_in] {
                // The key of the root as it is evaluated, and of the same pattern whole.
                let keys = |shown: bool| {
                    let ctx = crate::native::Context::for_query(&snapshot, &query, options);
                    let prepared = crate::native::native_pattern(&query, options, &ctx, shown);
                    let (pattern, ..) = prepared.unwrap();
                    let first = ctx.first.take();
                    assert_eq!(first, !shown, "{text}");
                    let (scope, _) = ctx.admission().unwrap();
                    let key = |first| ctx.cache_key(scope, &pattern, 0, first).expect("a key");
                    (key(first), key(false))
                };
                let ((alone, whole), (limited, _)) = (keys(false), keys(true));
                assert_eq!(alone, limited, "{text}");
                assert_ne!(alone.0, whole.0, "{text}");
            }
        }
    }

    /// Spec: over one cache an ASK, the SELECT of its pattern, that SELECT pinned, and a SELECT of
    /// a subquery with `LIMIT 1` answer as each does alone, in every order; also with the ASK
    /// pinned, where the query draws a value and so has no key, and without a cache.
    #[test]
    fn an_ask_and_the_selects_of_its_pattern_answer_in_every_order() {
        const ROWS: usize = 300;
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let node = |name: String| NamedNode::new_unchecked(format!("urn:{name}"));
        for i in 0..ROWS {
            for (p, o) in [("p", format!("o{i}")), ("q", "x".to_owned())] {
                let (s, p) = (node(format!("s{i}")), node(p.to_owned()));
                tx.insert(Quad::new(s, p, node(o), GraphName::DefaultGraph).as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let run = |text: &str, options: &QueryOptions| {
            let query = SparqlParser::new().parse_query(text).unwrap();
            match evaluate_query(&snapshot, &query, options).unwrap() {
                QueryResults::Boolean(found) => usize::from(found),
                QueryResults::Solutions(solutions) => solutions.count(),
                QueryResults::Graph(_) => unreachable!("no CONSTRUCT"),
            }
        };
        let cached = || QueryOptions {
            result_cache: Some(std::sync::Arc::new(
                ResultCache::new(1 << 20).admitting_all(),
            )),
            ..QueryOptions::default()
        };
        // Not triple patterns alone, whose rows the cache isn't asked for as a whole.
        for (body, rows, drawn) in [
            ("{ SELECT ?s { ?s <urn:p> ?o } }", ROWS, false),
            ("VALUES ?x { <urn:x> } ?s <urn:q> ?x", ROWS, false),
            ("{ ?s <urn:p> ?o } UNION { ?s <urn:q> ?o }", 2 * ROWS, false),
            ("?s <urn:p> ?o OPTIONAL { ?o <urn:q> ?x }", ROWS, false),
            ("?s <urn:p> ?o FILTER(?o != <urn:o0>)", ROWS - 1, false),
            ("?s <urn:p> ?o BIND(STR(?o) AS ?t)", ROWS, false),
            ("?s <urn:p> ?o BIND(RAND() AS ?t)", ROWS, true),
        ] {
            let select = format!("SELECT * {{ {body} }}");
            // Each with whether it is pinned, and the rows it gives.
            let queries = [
                (format!("ASK {{ {body} }}"), false, 1),
                (select.clone(), false, rows),
                (select.clone(), !drawn, rows),
                (
                    format!("SELECT * {{ {{ SELECT * {{ {body} }} LIMIT 1 }} }}"),
                    false,
                    1,
                ),
            ];
            for order in 0..256usize {
                // Four digits to the base of four: the orders that use each query once.
                let order = [0, 1, 2, 3].map(|place| order >> (2 * place) & 3);
                if (0..4).any(|query| !order.contains(&query)) {
                    continue;
                }
                let options = cached();
                // Twice, so that the second round finds what the first kept.
                for at in order.into_iter().chain(order) {
                    let (text, pinned, rows) = &queries[at];
                    let pin = pinned.then(|| crate::PinRequest {
                        name: "one".into(),
                        query: text.as_str().into(),
                    });
                    let options = QueryOptions {
                        pin,
                        ..options.clone()
                    };
                    assert_eq!(run(text, &options), *rows, "{order:?}: {text}");
                }
            }
            for (text, _, rows) in &queries {
                assert_eq!(
                    run(text, &QueryOptions::default()),
                    *rows,
                    "no cache: {text}"
                );
            }
            if !drawn {
                // The ASK pinned holds its one solution, and the SELECT after it all rows.
                let cache = std::sync::Arc::new(ResultCache::new(1 << 20));
                let options = |pin| QueryOptions {
                    result_cache: Some(std::sync::Arc::clone(&cache)),
                    pin,
                    ..QueryOptions::default()
                };
                let pin = crate::PinRequest {
                    name: "ask".into(),
                    query: queries[0].0.clone(),
                };
                assert_eq!(run(&queries[0].0, &options(Some(pin))), 1);
                let pins: Vec<_> = cache.pins().into_iter().map(|pin| pin.rows).collect();
                assert_eq!(pins, [1], "pinned: {body}");
                assert_eq!(run(&select, &options(None)), rows, "after the pin: {body}");
            }
        }
    }

    /// Spec: an ASK's root gives its first solution alone, whatever the cache does: none there,
    /// the part computed, then found; no key, as the query draws a value; a key the memory has no
    /// room for; a snapshot the store has moved on from; another query's claim that comes to
    /// nothing.
    #[test]
    fn an_ask_evaluates_one_solution_whatever_the_cache_does() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let add = |from: usize| {
            let mut tx = engine.transaction();
            for i in from..from + 300 {
                let [s, p, o] = ["s", "p", "o"].map(|name| match name {
                    "p" => NamedNode::new_unchecked("urn:p"),
                    name => NamedNode::new_unchecked(format!("urn:{name}{i}")),
                });
                tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
            }
            tx.commit().unwrap();
        };
        add(0);
        let outdated = engine.snapshot();
        add(300);
        let snapshot = engine.snapshot();
        let cache = std::sync::Arc::new(ResultCache::new(1 << 20).admitting_all());
        let cached = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        let mut little = cached.clone();
        little.resources.memory = nrese_exec::Envelope::new(Some(3 << 19), None);
        let plain = "?s <urn:p> ?o BIND(STR(?o) AS ?t)";
        let draws = "?s <urn:p> ?o BIND(RAND() AS ?t)";
        // Its key is weighed twice over, more than this cache carries, and than `little` has.
        let long = format!("?s <urn:p> ?o FILTER(?o != \"{}\")", "x".repeat(1 << 20));
        let ask = |body: &str| {
            let text = format!("ASK {{ {body} }}");
            SparqlParser::new().parse_query(&text).unwrap()
        };
        let rows = |body: &str, snapshot: &nrese_engine::Snapshot, options: &QueryOptions| {
            let query = ask(body);
            let ctx = crate::native::Context::for_query(snapshot, &query, options);
            let prepared = crate::native::native_pattern(&query, options, &ctx, false);
            let (pattern, ..) = prepared.unwrap();
            let solutions = ctx.eval_root(&pattern, None);
            let solutions = solutions.map_err(QueryEvaluationError::from).unwrap();
            assert!(!ctx.first.get(), "the mark is taken");
            solutions.table.len()
        };
        for (way, body, snapshot, options) in [
            ("no cache", plain, &snapshot, &QueryOptions::default()),
            ("computed", plain, &snapshot, &cached),
            ("found", plain, &snapshot, &cached),
            ("no key", draws, &snapshot, &cached),
            ("no room for the key", long.as_str(), &snapshot, &little),
            ("outdated", plain, &outdated, &cached),
        ] {
            let hits = cache.stats().hits;
            assert_eq!(rows(body, snapshot, options), 1, "{way}");
            let found = cache.stats().hits - hits;
            assert_eq!(found, u64::from(way == "found"), "{way}: hits");
        }
        // Another thread claims the part, and gives it up while this one waits for it.
        let joined = "?s <urn:p> ?o . ?o <urn:none>? ?s2";
        let (claimed, wait) = std::sync::mpsc::channel();
        let (snapshot, cached) = (&snapshot, &cached);
        std::thread::scope(|threads| {
            // It owns the sender: should it fail first, nobody waits for its word.
            threads.spawn(move || {
                let query = ask(joined);
                let ctx = crate::native::Context::for_query(snapshot, &query, cached);
                let prepared = crate::native::native_pattern(&query, cached, &ctx, false);
                let (pattern, ..) = prepared.unwrap();
                let (scope, token) = ctx.admission().unwrap();
                let (key, _) = ctx.cache_key(scope, &pattern, 0, true).expect("a key");
                let crate::cache::Claim::Compute(computing) = scope.cache.claim(token, &key, None)
                else {
                    panic!("a part nobody has or computes")
                };
                claimed.send(()).unwrap();
                // A part larger than the cache is wanted only by another query that waits for it.
                let waited = (0..2_000).any(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    computing.wants(1 << 21, std::time::Duration::ZERO)
                });
                drop(computing);
                assert!(waited, "within ten seconds the other query waits");
            });
            wait.recv().expect("the part is claimed");
            assert_eq!(rows(joined, snapshot, cached), 1, "a claim given up");
        });
    }

    /// Spec: one solution is enough of an ASK's root alone. What stands in it is evaluated whole:
    /// an EXISTS whose one match is not its pattern's first, and a count of 300 rows in a subquery,
    /// in a LATERAL and in an EXISTS; so the answer is true, and with another count false.
    #[test]
    fn what_stands_in_an_ask_is_evaluated_whole() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let node = |name: String| NamedNode::new_unchecked(format!("urn:{name}"));
        for i in 0..300 {
            for p in ["p", "q"] {
                let (s, p, o) = (
                    node(format!("s{i}")),
                    node(p.to_owned()),
                    node("o".to_owned()),
                );
                tx.insert(Quad::new(s, p, o, GraphName::DefaultGraph).as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let count = "{ SELECT (COUNT(*) AS ?n) { ?a <urn:p> ?b } }";
        let last = "VALUES ?s { <urn:s299> }";
        for (body, answer) in [
            (format!("{last} FILTER EXISTS {{ ?s <urn:q> ?x }}"), true),
            (
                format!("{last} FILTER NOT EXISTS {{ ?s <urn:q> ?x }}"),
                false,
            ),
            (
                "?s <urn:p> ?o FILTER(?s = <urn:s299> && EXISTS { ?s <urn:q> ?x })".to_owned(),
                true,
            ),
            (format!("{last} {{ ?s <urn:q> ?x }}"), true),
            (format!("{count} FILTER(?n = 300)"), true),
            (format!("{count} FILTER(?n = 1)"), false),
            (format!("{last} LATERAL {count} FILTER(?n = 300)"), true),
            (
                format!("{last} LATERAL {{ ?s <urn:q> ?x }} FILTER(?x = <urn:o>)"),
                true,
            ),
            (
                format!("{last} FILTER EXISTS {{ {count} FILTER(?n = 300) }}"),
                true,
            ),
            (format!("{last} MINUS {{ ?s <urn:q> ?x }}"), false),
        ] {
            let query = SparqlParser::new()
                .parse_query(&format!("ASK {{ {body} }}"))
                .unwrap();
            let cache = ResultCache::new(1 << 20).admitting_all();
            for result_cache in [None, Some(std::sync::Arc::new(cache))] {
                let options = QueryOptions {
                    result_cache,
                    ..QueryOptions::default()
                };
                // Again, from what the first left in the cache.
                for _ in 0..2 {
                    match evaluate_query(&snapshot, &query, &options).unwrap() {
                        QueryResults::Boolean(found) => assert_eq!(found, answer, "{body}"),
                        _ => unreachable!("an ASK"),
                    }
                }
            }
        }
    }

    /// Spec: what the cache carries of a query's keys is given back whichever way the query goes:
    /// a part computed, found, without a key, refused for its rows' memory, cancelled, and ended
    /// by a panic; a join's chain of keys; a whole answer's, found, offered or not; and an
    /// unpublished version's, which take the store's room too.
    #[test]
    fn the_bytes_of_a_key_are_given_back_on_every_way_out() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let node = |name: String| NamedNode::new_unchecked(format!("urn:{name}"));
        let quad = |i: usize, p: &str| {
            let (s, o) = (node(format!("s{i}")), node(format!("o{}", i % 7)));
            Quad::new(s, node(p.to_owned()), o, GraphName::DefaultGraph)
        };
        for i in 0..2_000 {
            for p in ["p", "q", "r"] {
                tx.insert(quad(i, p).as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let cache = std::sync::Arc::new(ResultCache::new(1 << 24).admitting_all());
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        // The 2,000 rows' two columns fit, 32,000 bytes, and the BIND's 16,000 more don't.
        let mut little = options.clone();
        little.resources.memory = nrese_exec::Envelope::new(Some(40 << 10), None);
        let mut cancelled = options.clone();
        let token = crate::CancellationToken::new();
        token.cancel();
        cancelled.resources.cancellation = Some(token);
        let parsed = |text: &str| SparqlParser::new().parse_query(text).unwrap();
        // Whether it answered, after which nothing is held; and what was held at the most before.
        let run = |text: &str, options: &QueryOptions| {
            let answered = match evaluate_query(&snapshot, &parsed(text), options) {
                Ok(QueryResults::Solutions(solutions)) => solutions.count() > 0,
                Ok(_) => true,
                Err(_) => false,
            };
            assert_eq!(cache.keys.used(), 0, "{text}");
            answered
        };
        let part = "SELECT * { ?s <urn:p> ?o BIND(STR(?o) AS ?t) }";
        let other = "SELECT * { ?s <urn:q> ?o BIND(STR(?o) AS ?t) }";
        let drawn = "SELECT * { ?s <urn:p> ?o BIND(RAND() AS ?t) }";
        let joined = "SELECT * { ?s <urn:p> ?o . ?s <urn:q> ?o . ?s <urn:r> ?o }";
        assert_eq!(cache.keys.peak(), 0);
        for (text, options, answered) in [
            (part, &options, true),
            (part, &options, true),
            (drawn, &options, true),
            (joined, &options, true),
            (joined, &options, true),
            (other, &little, false),
            (other, &cancelled, false),
        ] {
            assert_eq!(run(text, options), answered, "{text}");
        }
        assert!(cache.keys.peak() > 0, "a key was carried");
        // A panic while the claimed part is weighed.
        super::AROUND_WEIGHING.with(|hook| hook.set(Some(|_, _, _, _| panic!("on purpose"))));
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(other, &options)));
        super::AROUND_WEIGHING.with(|hook| hook.set(None));
        assert!(ended.is_err(), "the hook panics");
        assert_eq!(cache.keys.used(), 0, "after a panic");
        assert!(run(other, &options), "the claim went too");
        // Whole answers: a slot holds its key until it is offered or dropped.
        let query = parsed(part);
        let output = || crate::cached_output(&snapshot, &query, &options, "text/csv", b"");
        for offered in [false, true] {
            let crate::CachedOutput::Miss(slot) = output() else {
                panic!("not offered yet")
            };
            assert!(cache.keys.used() > 0, "the slot's key");
            match offered {
                true => slot.offer(b"s".to_vec(), None, std::time::Duration::from_millis(9)),
                false => drop(slot),
            }
            assert_eq!(cache.keys.used(), 0, "offered: {offered}");
        }
        assert!(matches!(output(), crate::CachedOutput::Hit(..)));
        assert_eq!(cache.keys.used(), 0, "a whole answer found");
        // An unpublished version's cache is its own, its keys are carried with the store's.
        let peak = cache.keys.peak();
        let mut tx = engine.transaction();
        tx.insert(quad(2_000, "p").as_ref());
        let pending = tx.pending_snapshot();
        let long = format!(
            "SELECT * {{ ?s <urn:p> ?o FILTER(STR(?o) != \"{}\") }}",
            "x".repeat(1 << 18)
        );
        let answer = evaluate_query(&pending, &parsed(&long), &options).unwrap();
        let QueryResults::Solutions(solutions) = answer else {
            unreachable!("a SELECT")
        };
        assert_eq!(solutions.count(), 2_001);
        assert!(
            cache.keys.peak() > peak + (1 << 19),
            "carried by the store's cache"
        );
        assert_eq!(cache.keys.used(), 0, "and given back");
    }

    /// Spec: the keys a cache carries take an eighth of its budget more, at least 1 MiB and at
    /// most 64 MiB.
    #[test]
    fn the_room_for_keys_follows_the_cache_s_size_within_bounds() {
        for (capacity, room) in [(0, 1), (1, 1), (8, 1), (64, 8), (512, 64), (8 << 10, 64)] {
            let cache = ResultCache::new(capacity << 20);
            assert_eq!(cache.keys.limit(), room << 20, "{capacity} MiB");
        }
    }

    /// Spec: a query that waits for a part another one computes holds a key of its own meanwhile,
    /// and gives its room back once it is answered with that part.
    #[test]
    fn a_query_answered_by_another_s_computation_gives_its_key_back() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let node = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
        tx.insert(Quad::new(node("a"), node("p"), node("b"), GraphName::DefaultGraph).as_ref());
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let cache = std::sync::Arc::new(ResultCache::new(1 << 20).admitting_all());
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        let text = "SELECT ?t { ?s <urn:p> ?o BIND(STR(?o) AS ?t) }";
        let query = SparqlParser::new().parse_query(text).unwrap();
        // The first query says that it holds its keys, and stops there until the second one
        // waits for its root: then both hold some.
        use std::sync::mpsc::{Receiver, Sender, channel};
        static STOP: std::sync::Mutex<Option<(Sender<()>, Receiver<()>)>> =
            std::sync::Mutex::new(None);
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(10);
        let (go, stop) = channel();
        let (reached, at_stop) = channel();
        *STOP.lock().unwrap() = Some((reached, stop));
        let (cache, options, query, snapshot) = (&cache, &options, &query, &snapshot);
        let rows = move || match evaluate_query(snapshot, query, options).unwrap() {
            QueryResults::Solutions(solutions) => solutions.count(),
            _ => unreachable!("a SELECT"),
        };
        std::thread::scope(|threads| {
            let first = threads.spawn(move || {
                super::AROUND_WEIGHING.with(|hook| {
                    hook.set(Some(|_, _, _, before| {
                        if before && let Some((reached, stop)) = &*STOP.lock().unwrap() {
                            let _ = reached.send(());
                            let _ = stop.recv_timeout(PATIENCE);
                        }
                    }));
                });
                rows()
            });
            at_stop
                .recv_timeout(PATIENCE)
                .expect("the first query computes");
            let one = cache.keys.used();
            assert!(one > 0, "the first query's keys");
            let second = threads.spawn(rows);
            until(|| cache.waiting() == 1);
            let both = cache.keys.used();
            assert!(
                both > one,
                "the second query holds a key too: {one}, {both}"
            );
            // A third one waits as well, and is cancelled: its key goes, the others' stay.
            let token = crate::CancellationToken::new();
            let mut third = options.clone();
            third.resources.cancellation = Some(token.clone());
            let third = threads.spawn(move || evaluate_query(snapshot, query, &third).map(|_| ()));
            until(|| cache.waiting() == 2);
            assert!(cache.keys.used() > both, "the third query's key");
            token.cancel();
            let cancelled = third.join().unwrap();
            assert!(matches!(cancelled, Err(QueryEvaluationError::Cancelled)));
            assert_eq!(cache.keys.used(), both, "the third query's key given back");
            drop(go);
            assert_eq!((first.join().unwrap(), second.join().unwrap()), (1, 1));
        });
        *STOP.lock().unwrap() = None;
        assert!(cache.stats().shared > 0, "the second took the first's part");
        assert_eq!(cache.keys.used(), 0, "both keys given back");
    }

    /// Waits until `reached`, ten seconds at most.
    fn until(reached: impl Fn() -> bool) {
        for _ in 0..2_000 {
            if reached() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("not reached within ten seconds");
    }

    /// Spec: a query that can't be cached, as it reads a SERVICE, holds nothing of the room for
    /// keys while it is evaluated, however long that takes: here, while its endpoint answers.
    #[test]
    fn a_query_without_a_key_holds_no_room_for_one_while_it_runs() {
        use crate::{ServiceCall, ServiceClient, ServiceResults, Services};
        /// An endpoint that notes the room taken when it is asked.
        struct Asked(std::sync::Arc<ResultCache>, std::sync::Mutex<Vec<usize>>);
        impl ServiceClient for Asked {
            fn select(
                &self,
                _endpoint: &str,
                _query: &str,
                _call: ServiceCall<'_>,
            ) -> Result<ServiceResults, QueryEvaluationError> {
                self.1.lock().unwrap().push(self.0.keys.used());
                Ok(ServiceResults {
                    variables: vec![nrese_rdf::Variable::new_unchecked("x")],
                    rows: vec![vec![Some(NamedNode::new_unchecked("urn:a").into())]],
                })
            }
        }
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let snapshot = engine.snapshot();
        let cache = std::sync::Arc::new(ResultCache::new(1 << 20).admitting_all());
        let asked = std::sync::Arc::new(Asked(std::sync::Arc::clone(&cache), Default::default()));
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            services: Some(Services(asked.clone())),
            ..QueryOptions::default()
        };
        let text = "SELECT * { { SELECT ?x ?t { SERVICE <urn:e> { ?x ?y ?z } BIND(STR(?x) AS ?t) } } \
                    FILTER(?t != \"b\") }";
        let query = SparqlParser::new().parse_query(text).unwrap();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &query, &options).unwrap()
        else {
            unreachable!("a SELECT")
        };
        assert_eq!(solutions.count(), 1);
        assert_eq!(
            *asked.1.lock().unwrap(),
            [0],
            "room taken while it is asked"
        );
        assert!(cache.keys.peak() > 0, "a key was weighed");
    }

    /// Spec: after many queries at once, some answered, some refused for their memory, some
    /// cancelled and some without room for their key, the cache carries no key.
    #[test]
    fn after_a_burst_of_queries_the_cache_carries_no_key() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let node = |name: String| NamedNode::new_unchecked(format!("urn:{name}"));
        for i in 0..2_000 {
            for p in ["p", "q"] {
                let (s, o) = (node(format!("s{i}")), node(format!("o{}", i % 7)));
                tx.insert(Quad::new(s, node(p.to_owned()), o, GraphName::DefaultGraph).as_ref());
            }
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let cache = std::sync::Arc::new(ResultCache::new(1 << 20).admitting_all());
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        let mut cancelled = options.clone();
        let token = crate::CancellationToken::new();
        token.cancel();
        cancelled.resources.cancellation = Some(token);
        let long = "x".repeat(300_000);
        let run = |thread: usize| {
            let mut ended = [0usize; 2];
            for i in 0..40 {
                let text = match (thread + i) % 5 {
                    // Two of these at once have no room for both keys.
                    0 => format!("SELECT * {{ ?s <urn:p> ?o FILTER(STR(?o) != \"{long}{i}\") }}"),
                    1 => format!("ASK {{ ?s <urn:p> <urn:o{}> . ?s <urn:q> ?o }}", i % 9),
                    2 => "SELECT * { ?s <urn:p> ?o . ?s <urn:q> ?o }".to_owned(),
                    _ => {
                        format!("SELECT * {{ ?s <urn:p> ?o BIND(CONCAT(STR(?o), \"{i}\") AS ?t) }}")
                    }
                };
                let query = SparqlParser::new().parse_query(&text).unwrap();
                let mut own = match (thread + i) % 7 {
                    0 => cancelled.clone(),
                    _ => options.clone(),
                };
                // A request's envelope is its own: every third has little.
                let limit = (thread + i).is_multiple_of(3).then_some(80 << 10);
                own.resources.memory = nrese_exec::Envelope::new(limit, None);
                ended[usize::from(evaluate_query(&snapshot, &query, &own).is_ok())] += 1;
            }
            ended
        };
        let ended = std::thread::scope(|threads| {
            let runs: Vec<_> = (0..8).map(|t| threads.spawn(move || run(t))).collect();
            let runs = runs.into_iter().map(|run| run.join().unwrap());
            runs.fold([0, 0], |all, one| [all[0] + one[0], all[1] + one[1]])
        });
        assert!(
            ended[0] > 0 && ended[1] > 0,
            "refused and answered: {ended:?}"
        );
        assert!(cache.keys.peak() > 0, "keys were carried");
        assert_eq!(cache.keys.used(), 0, "none is left");
    }

    /// Spec: while other queries' keys fill the room for them, a query's own memory takes its key,
    /// so it still finds what the cache has and keeps what it computes; without room there either
    /// it is evaluated without the cache. It gives back nothing of the others', and the request
    /// isn't marked as refused.
    #[test]
    fn while_the_room_for_keys_is_full_a_query_holds_its_own() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        for name in ["a", "b", "c"] {
            let node = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
            tx.insert(
                Quad::new(node(name), node("p"), node(name), GraphName::DefaultGraph).as_ref(),
            );
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let cache = std::sync::Arc::new(ResultCache::new(1 << 20).admitting_all());
        let mut options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        options.resources.memory = nrese_exec::Envelope::new(Some(1 << 24), None);
        let text = "SELECT * { ?s <urn:p> ?o . ?s <urn:p> ?q BIND(STR(?o) AS ?t) }";
        let query = SparqlParser::new().parse_query(text).unwrap();
        // Other queries' keys, up to the last byte.
        let others = cache.keys.remaining();
        cache.keys.charge(others).unwrap();
        let rows = |query, options: &QueryOptions| {
            let answer = evaluate_query(&snapshot, query, options).unwrap();
            let QueryResults::Solutions(solutions) = answer else {
                unreachable!("a SELECT")
            };
            let rows = solutions.count();
            assert_eq!(
                cache.keys.used(),
                others,
                "nothing of the others' given back"
            );
            assert!(
                !options.resources.memory.refused(),
                "the request isn't marked"
            );
            rows
        };
        assert_eq!(rows(&query, &options), 3);
        let (stored, hits) = (cache.stats().stored, cache.stats().hits);
        assert!(stored > 0, "kept, with keys of the request's");
        assert_eq!(rows(&query, &options), 3);
        assert!(cache.stats().hits > hits, "and found");
        let output = crate::cached_output(&snapshot, &query, &options, "text/csv", b"");
        assert!(matches!(output, crate::CachedOutput::Miss(_)), "a slot too");
        drop(output);
        // A key of over 128 KiB in a request of 120 KiB, which has room for its rows.
        options.resources.memory = nrese_exec::Envelope::new(Some(120 << 10), None);
        let long = format!(
            "SELECT * {{ ?s <urn:p> ?o FILTER(?o != \"{}\") }}",
            "x".repeat(1 << 16)
        );
        let long = SparqlParser::new().parse_query(&long).unwrap();
        let stored = cache.stats().stored;
        assert_eq!(rows(&long, &options), 3);
        assert_eq!(cache.stats().stored, stored, "nothing is kept");
        let output = crate::cached_output(&snapshot, &long, &options, "text/csv", b"");
        assert!(matches!(output, crate::CachedOutput::Off), "no slot");
    }

    #[test]
    fn output_keys_preserve_blank_pattern_kind() {
        // Spec: Whole-output caching preserves the term kinds that operator
        // recognition can distinguish, while blank node renaming shares a key.
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let snapshot = engine.snapshot();
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::new(ResultCache::new(1 << 20))),
            ..QueryOptions::default()
        };
        let key = |object| {
            let query = SparqlParser::new()
                .parse_query(&format!("SELECT ?s WHERE {{ ?s <urn:ex:p> {object} }}"))
                .unwrap();
            super::output_key(&snapshot, &query, &options, "text/csv", b"", 0).unwrap()
        };
        assert_ne!(key("?term"), key("_:term"));
        assert_eq!(key("_:term"), key("_:renamed"));
    }

    #[test]
    fn scoped_and_plain_merges_have_distinct_keys_on_the_same_snapshot() {
        // Spec: With the same snapshot, query and FROM graphs, adding the inferred
        // layer changes the cache key of the default graph merge.
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let iri = |name: &str| NamedNode::new_unchecked(format!("urn:{name}"));
        let mut tx = engine.transaction();
        let graphs = [GraphName::from(iri("g1")), GraphName::from(iri("g2"))];
        for graph in &graphs {
            tx.insert(Quad::new(iri("a"), iri("p"), iri("b"), graph.clone()).as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let query = SparqlParser::new()
            .parse_query("SELECT ?s WHERE { ?s <urn:p> <urn:b> }")
            .unwrap();
        let mut dataset = crate::QueryDatasetSpecification::new();
        dataset.set_default_graph(graphs.to_vec());
        let mut options = QueryOptions {
            dataset: Some(dataset),
            result_cache: Some(std::sync::Arc::new(ResultCache::new(1 << 20))),
            ..QueryOptions::default()
        };
        let plain = super::output_key(&snapshot, &query, &options, "text/csv", b"", 0).unwrap();
        options.dataset.as_mut().unwrap().include_scoped_inference();
        let scoped = super::output_key(&snapshot, &query, &options, "text/csv", b"", 0).unwrap();
        assert_ne!(plain, scoped);
    }

    /// The key's bytes, which write the reading only where it differs: an answer read
    /// canonically, which reads a view of the snapshot with an identity of its own, and the
    /// same answer read as given never share a key, though the cache keys both by the same
    /// snapshot.
    ///
    /// - Input: `Alias owl:sameAs Rep` inferred and `Rep p o`, the store reading equality
    ///   classes; `?x p o` with early expansion, its output key read canonically and as given.
    /// - Expected: both keys exist; the canonical one carries the reading (it is longer) and
    ///   the two differ.
    #[test]
    fn a_canonical_answers_key_is_never_the_published_readings() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let iri = |name: &str| NamedNode::new_unchecked(format!("http://e/{name}"));
        let mut tx = engine.transaction();
        let rep = tx.intern(iri("Rep").as_ref().into());
        let alias = tx.intern(iri("Alias").as_ref().into());
        let same_as = NamedNode::new_unchecked("http://www.w3.org/2002/07/owl#sameAs");
        let same_as = tx.intern(same_as.as_ref().into());
        let quad = Quad::new(iri("Rep"), iri("p"), iri("o"), GraphName::DefaultGraph);
        tx.insert(quad.as_ref());
        tx.insert_inferred(nrese_engine::EncodedTriple::new(alias, same_as, rep));
        tx.commit().unwrap();
        engine.transaction().install(Some(same_as), None);
        let snapshot = engine.snapshot();
        let query = SparqlParser::new()
            .parse_query("SELECT ?x WHERE { ?x <http://e/p> <http://e/o> }")
            .unwrap();
        let options = |canonical: bool| QueryOptions {
            equality_early_expansion: true,
            equality_canonical: canonical,
            result_cache: Some(std::sync::Arc::new(ResultCache::new(1 << 20))),
            ..QueryOptions::default()
        };
        let key = |canonical: bool| {
            super::output_key(&snapshot, &query, &options(canonical), "text/csv", b"", 0)
                .expect("an answer that is cached")
        };
        let (canonical, given) = (key(true), key(false));
        assert!(
            canonical.len() > given.len(),
            "the canonical reading is written"
        );
        assert_ne!(canonical, given);
    }

    /// The QL rewriting decides an answer by its closure and every one of its bounds: two
    /// requests that differ in one of them never share an answer's key, nor does a request
    /// without the rewriting (the key wrote the rewriting's debug text before; its numbers
    /// must tell requests apart as that text did).
    ///
    /// - Input: one query and snapshot; a rewriting built field by field, then that base with
    ///   one field changed, for each field of its closure and its bounds; no rewriting.
    /// - Expected: the base's key twice the same; every other key unseen before it.
    #[test]
    fn every_field_of_the_ql_rewriting_changes_the_output_key() {
        use crate::ql::{Closure, Limits, QlRewriting};
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let snapshot = engine.snapshot();
        let query = SparqlParser::new()
            .parse_query("SELECT ?x WHERE { ?x a <http://e/C> }")
            .unwrap();
        let key = |ql: Option<(Closure, Limits)>| {
            let options = QueryOptions {
                result_cache: Some(std::sync::Arc::new(ResultCache::new(1 << 20))),
                ql: ql.map(|(c, l)| std::sync::Arc::new(QlRewriting::new(c).with_limits(l))),
                ..QueryOptions::default()
            };
            super::output_key(&snapshot, &query, &options, "text/csv", b"", 0)
                .expect("an answer that is cached")
        };
        let base = (
            Closure { lists: false },
            Limits {
                existential_vars: 1,
                candidates: 2,
                witnesses: 3,
                branches: 4,
                size: 5,
                work: 6,
                query_work: 7,
                checks: 8,
                check_rows: 9,
            },
        );
        let changed: [fn(&mut (Closure, Limits)); 10] = [
            |(c, _)| c.lists = true,
            |(_, l)| l.existential_vars += 10,
            |(_, l)| l.candidates += 10,
            |(_, l)| l.witnesses += 10,
            |(_, l)| l.branches += 10,
            |(_, l)| l.size += 10,
            |(_, l)| l.work += 10,
            |(_, l)| l.query_work += 10,
            |(_, l)| l.checks += 10,
            |(_, l)| l.check_rows += 10,
        ];
        assert_eq!(key(Some(base)), key(Some(base)));
        let mut seen = vec![key(Some(base)), key(None)];
        assert_ne!(seen[0], seen[1], "no rewriting gives the base's key");
        for (i, change) in changed.into_iter().enumerate() {
            let mut ql = base;
            change(&mut ql);
            let bytes = key(Some(ql));
            assert!(
                !seen.contains(&bytes),
                "change {i} gives a key already seen"
            );
            seen.push(bytes);
        }
    }

    /// A path of n steps is a basic graph pattern of n triples, and each prefix of its join
    /// order a part: their keys are linear in n (each spelled out its whole prefix, O(n²)
    /// bytes and O(n³) time: 12 October 2026).
    #[test]
    fn prefix_keys_grow_linearly_with_the_pattern() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let node = |name: String| NamedNode::new_unchecked(format!("http://e/{name}"));
        let mut tx = engine.transaction();
        for s in 0..5 {
            for p in 0..7 {
                let quad = Quad::new(
                    node(format!("s{s}")),
                    node(format!("p{p}")),
                    node(format!("s{}", (s + p) % 5)),
                    GraphName::DefaultGraph,
                );
                tx.insert(quad.as_ref());
            }
        }
        tx.commit().unwrap();
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::new(
                ResultCache::new(1 << 24).admitting_all(),
            )),
            ..QueryOptions::default()
        };
        let bytes = |n: usize| {
            let steps: Vec<String> = (0..n).map(|i| format!("<http://e/p{}>", i % 7)).collect();
            let text = format!("SELECT * WHERE {{ ?s {} ?o }}", steps.join("/"));
            let query = SparqlParser::new().parse_query(&text).unwrap();
            super::KEY_BYTES.with(|bytes| bytes.set(0));
            let snapshot = engine.snapshot();
            let QueryResults::Solutions(solutions) =
                evaluate_query(&snapshot, &query, &options).unwrap()
            else {
                unreachable!("a SELECT")
            };
            assert_eq!(solutions.count(), 5);
            super::KEY_BYTES.with(|bytes| bytes.get())
        };
        let (short, long) = (bytes(100), bytes(400));
        assert!(short > 0, "the prefixes were keyed");
        assert!(long < 5 * short, "100 steps: {short} bytes, 400: {long}");
    }

    /// Spec: what every key of a query starts with is held uncharged until the query ends, so it
    /// takes no more room than it fills, however many graphs the request lists: 5,000 as the
    /// default graph and 5,000 by name, within 64 bytes.
    #[test]
    fn a_long_list_of_graphs_leaves_no_room_unused_in_a_key() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let node = NamedNode::new_unchecked("urn:s");
        let graphs = (0..5000).map(|i| NamedNode::new_unchecked(format!("urn:g{i}")));
        let graphs: Vec<NamedNode> = graphs.collect();
        let mut tx = engine.transaction();
        for graph in &graphs {
            tx.insert(Quad::new(node.clone(), node.clone(), node.clone(), graph.clone()).as_ref());
        }
        tx.commit().unwrap();
        let mut dataset = crate::QueryDatasetSpecification::new();
        dataset.set_default_graph(graphs.iter().cloned().map(GraphName::from).collect());
        dataset.set_available_named_graphs(graphs.into_iter().map(Into::into).collect());
        let options = QueryOptions {
            dataset: Some(dataset),
            result_cache: Some(std::sync::Arc::new(ResultCache::new(1 << 20))),
            ..QueryOptions::default()
        };
        let snapshot = engine.snapshot();
        let context = super::Context::new(&snapshot, &options, None, None);
        let start = &context.cache.as_ref().expect("a cache").context;
        assert!(start.len() > 80_000, "{} bytes: the graphs", start.len());
        let unused = start.capacity() - start.len();
        assert!(
            unused <= 64,
            "{unused} bytes unused of {}",
            start.capacity()
        );
    }

    /// The cache keeps no part larger than a quarter of its budget (`crate::cache`): it weighs
    /// a part whole, its computed terms too, before it copies them, so it copies no part it
    /// won't keep.
    ///
    /// - Input: a 64 KiB cache admitting all; `SELECT ?b100` over 100 chained binds, each a
    ///   string 100 characters longer than the one before, so the last parts hold about
    ///   0.5 MB of computed terms in a one-row table.
    /// - Expected: one row, the 10,001-character string; a part rejected; no part's copied
    ///   terms more than a quarter of the cache.
    #[test]
    fn the_cache_copies_no_part_larger_than_it_keeps() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let cache = std::sync::Arc::new(ResultCache::new(64 << 10).admitting_all());
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            ..QueryOptions::default()
        };
        let piece = "x".repeat(100);
        let mut binds = String::from("BIND(\"x\" AS ?b0)");
        for i in 1..=100 {
            binds += &format!(" BIND(CONCAT(?b{}, \"{piece}\") AS ?b{i})", i - 1);
        }
        let text = format!("SELECT ?b100 WHERE {{ {binds} }}");
        let query = SparqlParser::new().parse_query(&text).unwrap();
        super::LARGEST_PART_COPY.with(|largest| largest.set(0));
        let snapshot = engine.snapshot();
        let QueryResults::Solutions(solutions) =
            evaluate_query(&snapshot, &query, &options).unwrap()
        else {
            unreachable!("a SELECT")
        };
        let rows: Vec<String> = solutions
            .map(|row| match row.unwrap().get("b100") {
                Some(nrese_rdf::Term::Literal(l)) => l.value().to_owned(),
                other => format!("{other:?}"),
            })
            .collect();
        let largest = super::LARGEST_PART_COPY.with(|largest| largest.get());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 10_001, "the chain's last string");
        assert!(cache.stats().rejected > 0, "a part too large was not kept");
        assert!(
            largest <= cache.capacity() / 4,
            "a part copied {largest} bytes of terms; the cache keeps at most {}",
            cache.capacity() / 4
        );
    }

    /// A request refused for a triple term past the limit it would build leaves no part of
    /// its evaluation in the cache: the same request again is refused too, never answered
    /// from a part that lacks the value or the row.
    ///
    /// - Input: a cache admitting all; a store holding `:r :p` with a term 128 levels deep,
    ///   and `:r :q :p`; `TRIPLE()` one level above it, in a `BIND`, in a filter over a
    ///   `LIMIT` subquery, and in a filter over two patterns (the joins' prefix); each query
    ///   run twice.
    /// - Expected: every run refused, naming the term 129 levels deep and the limit of 128.
    #[test]
    fn a_request_refused_for_a_term_too_deep_leaves_no_part_cached() {
        let node = |name: &str| NamedNode::new_unchecked(format!("http://e/{name}"));
        let mut term = nrese_rdf::Term::from(node("leaf"));
        for _ in 0..nrese_rdf::MAX_TRIPLE_TERM_DEPTH {
            term = nrese_rdf::Triple::new(node("s"), node("p"), term).into();
        }
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        let quad = Quad::new(node("r"), node("p"), term, GraphName::DefaultGraph);
        assert!(tx.insert(quad.as_ref()));
        let quad = Quad::new(node("r"), node("q"), node("p"), GraphName::DefaultGraph);
        assert!(tx.insert(quad.as_ref()));
        tx.commit().unwrap();
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::new(
                ResultCache::new(1 << 24).admitting_all(),
            )),
            ..QueryOptions::default()
        };
        let one_more = "TRIPLE(<http://e/s>, <http://e/p>, ?t)";
        let read = "<http://e/r> <http://e/p> ?t";
        let queries = [
            format!("SELECT ?u WHERE {{ {read} BIND({one_more} AS ?u) }}"),
            format!(
                "SELECT ?t WHERE {{ {{ SELECT ?t WHERE {{ {read} }} LIMIT 1 }} \
                 FILTER(isTRIPLE({one_more})) }}"
            ),
            format!(
                "SELECT ?t WHERE {{ {read} . <http://e/r> <http://e/q> ?p \
                 FILTER(isTRIPLE(TRIPLE(<http://e/s>, ?p, ?t))) }}"
            ),
        ];
        let refused = nrese_rdf::TermTooDeep {
            depth: nrese_rdf::MAX_TRIPLE_TERM_DEPTH + 1,
            limit: nrese_rdf::MAX_TRIPLE_TERM_DEPTH,
        };
        for text in &queries {
            let query = SparqlParser::new().parse_query(text).unwrap();
            for run in ["first", "second"] {
                let snapshot = engine.snapshot();
                let answer = evaluate_query(&snapshot, &query, &options).map(|_| ());
                assert!(
                    matches!(answer, Err(QueryEvaluationError::TermTooDeep(r)) if r == refused),
                    "{run} run of {text}: {answer:?}"
                );
            }
        }
    }

    /// Before the weighing: the pin request's own pin is unpinned.
    /// After it: another pin of the same part registers, as a claim of another query.
    fn unpin_then_pin_again(
        cache: &ResultCache,
        token: nrese_engine::Admission<'_>,
        part: &std::sync::Arc<[u8]>,
        before: bool,
    ) {
        if before {
            assert!(cache.unpin("first"), "the request's own pin");
            return;
        }
        let second = crate::PinRequest {
            name: "second".into(),
            query: "SELECT …".into(),
        };
        let claim = cache.claim(token, part, Some(&second));
        assert!(
            matches!(claim, crate::cache::Claim::Bypass),
            "the part is in flight"
        );
    }

    /// A pin request makes its part whatever the cache's registry says when the part is
    /// weighed: its own pin dropped before the weighing and another registered after it, the
    /// part is made, and the cache keeps it under the other pin.
    ///
    /// - Input: a 16 KiB cache; 700 triples `<urn:sN> <urn:p> <urn:o>`; `SELECT ?s WHERE
    ///   { ?s <urn:p> ?o }` pinned as `first` (700 rows, past the quarter an unpinned part
    ///   may take); around its weighing, `first` unpinned before and `second` pinned after.
    /// - Expected: 700 rows; `second` holds them at the snapshot's revision, the only pin.
    #[test]
    fn a_pin_request_makes_its_part_whatever_the_registry_says() {
        let engine = nrese_engine::Engine::new(Default::default()).unwrap();
        let mut tx = engine.transaction();
        for i in 0..700 {
            let quad = Quad::new(
                NamedNode::new_unchecked(format!("urn:s{i}")),
                NamedNode::new_unchecked("urn:p"),
                NamedNode::new_unchecked("urn:o"),
                GraphName::DefaultGraph,
            );
            tx.insert(quad.as_ref());
        }
        tx.commit().unwrap();
        let snapshot = engine.snapshot();
        let text = "SELECT ?s WHERE { ?s <urn:p> ?o }";
        let query = SparqlParser::new().parse_query(text).unwrap();
        let cache = std::sync::Arc::new(ResultCache::new(16 << 10));
        let options = QueryOptions {
            result_cache: Some(std::sync::Arc::clone(&cache)),
            pin: Some(crate::PinRequest {
                name: "first".into(),
                query: text.into(),
            }),
            ..QueryOptions::default()
        };
        super::AROUND_WEIGHING.with(|hook| hook.set(Some(unpin_then_pin_again)));
        let answer = evaluate_query(&snapshot, &query, &options);
        super::AROUND_WEIGHING.with(|hook| hook.set(None));
        let rows = match answer.unwrap() {
            QueryResults::Solutions(solutions) => solutions.count(),
            _ => unreachable!("a SELECT"),
        };
        let pins: Vec<_> = cache
            .pins()
            .into_iter()
            .map(|pin| (pin.name, pin.revision, pin.rows))
            .collect();
        assert_eq!(
            pins,
            [("second".to_owned(), Some(snapshot.revision()), 700)],
            "the part kept under the later pin"
        );
        assert_eq!(rows, 700);
    }
}
