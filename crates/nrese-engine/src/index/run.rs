//! Immutable sorted runs.
//!
//! A run stores one sorted key array per [`Permutation`], compressed ([`PackedKeys`]), plus
//! a tombstone bitset (empty for runs without deletes). Runs are built once and never mutated; versions share them via
//! `Arc`, which is what makes snapshots free.
//!
//! Invariant (exact deltas): an insert entry never shadows a visible quad and a tombstone
//! always shadows exactly one visible quad in older runs. Therefore the visibility of a key
//! is the *sum* of its entries across runs (+1 insert, -1 tombstone) and is either 0 or 1,
//! independent of run order. Merges of any adjacent runs just add the signs.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use rayon::prelude::*;

use super::Layout;
use super::derive::Ordered;
use super::keys::{BLOCK, IndexEncoding, PackedKeys, Packer, Sizer};
use crate::quad::{EncodedQuad, Key, Permutation};

/// Deltas at least this large are sorted with all of the layout's permutations in parallel.
const PARALLEL_BUILD_THRESHOLD: usize = 16 * 1024;

/// Commits that delete nothing and insert at least this many statements are built as a load
/// builds ([`Run::from_commit`]). Many graphs decided it: past 256 of them the orders that
/// can't be derived are sorted one after another, which below this costs more time than
/// the delta's orders sorted side by side.
pub(crate) const COMMIT_LOAD_THRESHOLD: usize = 200_000;

#[derive(Debug, Default, Clone)]
pub(crate) struct PermutationRun {
    pub(crate) keys: PackedKeys,
    /// Bitset over `keys` positions; empty when the run has no tombstones.
    pub(crate) tombstones: Box<[u64]>,
}

impl PermutationRun {
    #[inline]
    pub(crate) fn is_tombstone(&self, index: usize) -> bool {
        !self.tombstones.is_empty() && (self.tombstones[index / 64] >> (index % 64)) & 1 == 1
    }

    pub(crate) fn tombstone_count(&self) -> u64 {
        self.tombstones
            .iter()
            .map(|word| u64::from(word.count_ones()))
            .sum()
    }

    /// [`PackedKeys::groups`], each value with its inserts less its tombstones. A run without any has
    /// a loop of its own, which doesn't ask for them at every group.
    pub(crate) fn signed_groups(
        &self,
        start: usize,
        end: usize,
        position: usize,
        mut f: impl FnMut(u64, i64),
    ) {
        let entries = |i: usize, j: usize| (j - i) as i64;
        if self.tombstones.is_empty() {
            (self.keys).groups(start, end, position, |value, i, j| f(value, entries(i, j)));
        } else {
            (self.keys).groups(start, end, position, |value, i, j| {
                f(value, entries(i, j) - 2 * self.tombstones_in(i, j) as i64);
            });
        }
    }

    /// Tombstones among the positions `start..end`. O(1) without tombstones, else
    /// O((end - start) / 64). Inlined in every caller: a walk asks it for each group.
    #[inline(always)]
    pub(crate) fn tombstones_in(&self, start: usize, end: usize) -> u64 {
        if self.tombstones.is_empty() || start >= end {
            return 0;
        }
        let (first, last) = (start / 64, (end - 1) / 64);
        #[cfg(any(test, all(feature = "witness", debug_assertions)))]
        crate::witness::add(
            crate::witness::Site::TombstoneWords,
            (last - first + 1) as u64,
        );
        let mask_from = |bit: usize| u64::MAX << (bit % 64);
        let mask_to = |bit: usize| u64::MAX >> (63 - bit % 64);
        if first == last {
            return u64::from(
                (self.tombstones[first] & mask_from(start) & mask_to(end - 1)).count_ones(),
            );
        }
        let head = u64::from((self.tombstones[first] & mask_from(start)).count_ones());
        let tail = u64::from((self.tombstones[last] & mask_to(end - 1)).count_ones());
        let middle: u64 = self.tombstones[first + 1..last]
            .iter()
            .map(|word| u64::from(word.count_ones()))
            .sum();
        head + middle + tail
    }

    /// [`Self::tombstones_in`], its bitmap read a run of at most `POLL_UNITS` words at a
    /// time, `visit(k)` called before each run of `k` words (the
    /// count lives in the reader). `None` once `visit` returns false, nothing more read.
    /// Without tombstones, nothing is read and nothing visited.
    pub(crate) fn tombstones_in_visiting(
        &self,
        start: usize,
        end: usize,
        visit: crate::visit::Visitor<'_>,
    ) -> Option<u64> {
        if self.tombstones.is_empty() || start >= end {
            return Some(0);
        }
        let (first, last) = (start / 64, (end - 1) / 64);
        let run = nrese_exec::POLL_UNITS as usize;
        let (head, tail) = (u64::MAX << (start % 64), u64::MAX >> (63 - (end - 1) % 64));
        let mut count = 0;
        let mut at = first;
        while at <= last {
            let upto = (at + run).min(last + 1);
            if !visit((upto - at) as u64) {
                return None;
            }
            #[cfg(any(test, all(feature = "witness", debug_assertions)))]
            crate::witness::add(crate::witness::Site::TombstoneWords, (upto - at) as u64);
            for (i, &word) in self.tombstones[at..upto].iter().enumerate() {
                let i = at + i;
                let word = match (i == first, i == last) {
                    (true, true) => word & head & tail,
                    (true, false) => word & head,
                    (false, true) => word & tail,
                    (false, false) => word,
                };
                count += u64::from(word.count_ones());
            }
            at = upto;
        }
        Some(count)
    }

    /// Index range of keys in `[low, high]`. O(log n).
    #[inline]
    pub(crate) fn range(&self, low: &Key, high: &Key) -> (usize, usize) {
        self.keys.range(low, high)
    }

    /// Builds a run from entries sorted by key, each flagged as tombstone or not.
    pub(crate) fn from_sorted(entries: Vec<(Key, bool)>) -> Self {
        Self::from_sorted_within(entries, &mut super::Uncharged, true)
            .unwrap_or_else(|_| unreachable!("nothing is charged"))
    }

    /// Builds a run from at most `entries` entries that arrive sorted by key (a merge's),
    /// each flagged as tombstone or not: the run [`Self::from_sorted`] makes of them all,
    /// without a list of them. The keys are packed as they come ([`Packer`]) in `encoding`.
    /// The tombstone marks stay empty until the first tombstone, then grow a word at a
    /// time, and end one bit a position.
    pub(crate) fn from_signed(
        entries: impl Iterator<Item = (Key, bool)>,
        capacity: usize,
        encoding: IndexEncoding,
    ) -> Self {
        let mut packer = Packer::new(capacity, encoding);
        let mut tombstones: Vec<u64> = Vec::new();
        let mut at = 0;
        for (key, tombstone) in entries {
            if tombstone {
                if tombstones.len() <= at / 64 {
                    tombstones.resize(at / 64 + 1, 0);
                }
                tombstones[at / 64] |= 1 << (at % 64);
            } else if !tombstones.is_empty() && at % 64 == 0 {
                tombstones.push(0);
            }
            packer.push(key);
            at += 1;
        }
        if !tombstones.is_empty() {
            tombstones.resize(at.div_ceil(64), 0);
        }
        Self {
            keys: packer.finish(),
            tombstones: tombstones.into_boxed_slice(),
        }
    }

    /// [`Self::from_signed`] in two passes over the entries `entries` makes, each made when
    /// its pass begins, the first dropped before the second is made: the first sizes the
    /// keys' blocks and counts the tombstones ([`Sizer`]), the second packs the keys into
    /// data of its exact size and marks the tombstones in marks of theirs
    /// ([`super::keys::Filler`]). The same run, byte for byte.
    pub(crate) fn from_signed_twice<I: Iterator<Item = (Key, bool)>>(
        entries: impl Fn() -> I,
        capacity: usize,
        encoding: IndexEncoding,
    ) -> Self {
        let mut sizer = Sizer::new(capacity, encoding);
        let mut tombstones = 0usize;
        for (key, tombstone) in entries() {
            sizer.push(key);
            tombstones += usize::from(tombstone);
        }
        let mut filler = sizer.finish();
        let mut marks = match tombstones {
            0 => Vec::new(),
            _ => vec![0u64; filler.keys().div_ceil(64)],
        };
        for (at, (key, tombstone)) in entries().enumerate() {
            if tombstone {
                marks[at / 64] |= 1 << (at % 64);
            }
            filler.push(key);
        }
        Self {
            keys: filler.finish(),
            tombstones: marks.into_boxed_slice(),
        }
    }

    /// [`Self::from_sorted`], each array reserved on `charge` before it is made, the keys
    /// packed on one thread unless `parallel`.
    pub(super) fn from_sorted_within<C: super::Charge>(
        entries: Vec<(Key, bool)>,
        charge: &mut C,
        parallel: bool,
    ) -> Result<Self, nrese_exec::BudgetExceeded> {
        let has_tombstones = entries.iter().any(|(_, tomb)| *tomb);
        let words = if has_tombstones {
            entries.len().div_ceil(64)
        } else {
            0
        };
        charge.reserve(words * std::mem::size_of::<u64>())?;
        let mut tombstones = vec![0u64; words];
        let keys_bytes = entries.len() * std::mem::size_of::<Key>();
        charge.reserve(keys_bytes)?;
        let mut mark = |i: usize, tomb: bool| {
            if tomb {
                tombstones[i / 64] |= 1 << (i % 64);
            }
        };
        let keys: Vec<Key> = match C::COUNTED {
            // A collect in place keeps the entries' allocation and, its size not a multiple
            // of the keys', shrinks it by a reallocation that holds both blocks at once: a
            // charged build makes the keys beside the entries instead, in the room reserved.
            true => {
                let mut keys = Vec::with_capacity(entries.len());
                for (i, &(key, tomb)) in entries.iter().enumerate() {
                    mark(i, tomb);
                    keys.push(key);
                }
                drop(entries);
                keys
            }
            false => entries
                .into_iter()
                .enumerate()
                .map(|(i, (key, tomb))| {
                    mark(i, tomb);
                    key
                })
                .collect(),
        };
        let packed = match parallel {
            true => PackedKeys::from_sorted(&keys),
            false => PackedKeys::from_sorted_within(&keys, charge)?,
        };
        drop(keys);
        charge.release(keys_bytes);
        Ok(Self {
            keys: packed,
            tombstones: tombstones.into_boxed_slice(),
        })
    }
}

/// The heap bytes of the quad-layout forms of default-graph runs alive in one engine
/// ([`Run::quads_layout_shared`], DUR-6): counted in its index memory from when a form is
/// made until it is freed, published by a commit or not.
#[derive(Debug, Clone, Default)]
pub(crate) struct Forms(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl Forms {
    pub(crate) fn bytes(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A form's bytes in its engine's [`Forms`], given back when the form is freed.
#[derive(Debug)]
struct Accounted {
    bytes: u64,
    forms: Forms,
}

#[derive(Debug)]
struct TripleSummary {
    counts: Vec<(u64, i64)>,
    _held: nrese_exec::Reservation,
    compactions: AtomicUsize,
}

impl Drop for Accounted {
    fn drop(&mut self) {
        (self.forms.0).fetch_sub(self.bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Invariant: exactly the permutations of `layout` are populated; the others are empty.
#[derive(Debug, Default)]
pub(crate) struct Run {
    layout: Layout,
    perms: [PermutationRun; Permutation::COUNT],
    inserts: u64,
    deletes: u64,
    /// This run's quad-layout form while a holder keeps it (a default-graph run's, made by
    /// [`Self::quads_layout_shared`]): one form, shared by every holder.
    quads_form: parking_lot::Mutex<std::sync::Weak<Run>>,
    /// On a quad-layout form: its bytes in its engine's [`Forms`] while it lives.
    account: Option<Accounted>,
    /// The signed predicate summary and the charge owned by a derived triple run.
    triples: Option<TripleSummary>,
}

impl Run {
    /// Builds a run from an exact delta. `inserts` and `deletes` must be disjoint and free of
    /// duplicates (the transaction guarantees this). O(d log d).
    pub(crate) fn from_delta(
        layout: Layout,
        inserts: &[EncodedQuad],
        deletes: &[EncodedQuad],
    ) -> Self {
        let build = |permutation: Permutation| {
            let mut entries: Vec<(Key, bool)> = Vec::with_capacity(inserts.len() + deletes.len());
            entries.extend(inserts.iter().map(|q| (permutation.to_key(q), false)));
            entries.extend(deletes.iter().map(|q| (permutation.to_key(q), true)));
            entries.sort_unstable_by_key(|entry| entry.0);
            PermutationRun::from_sorted(entries)
        };
        Self::from_permutations(
            layout,
            build_all(layout, inserts.len() + deletes.len(), build),
        )
    }

    /// A commit's run: [`Self::from_delta`], or, where it deletes nothing and inserts at
    /// least [`COMMIT_LOAD_THRESHOLD`] statements, [`Self::from_quads`], as a load builds: one
    /// sort, the other orders derived where they can be, rather than one list of entries for
    /// each order at once.
    pub(crate) fn from_commit(
        layout: Layout,
        inserts: &[EncodedQuad],
        deletes: &[EncodedQuad],
    ) -> Self {
        match deletes.is_empty() && inserts.len() >= COMMIT_LOAD_THRESHOLD {
            true => Self::from_quads(layout, inserts.to_vec()),
            false => Self::from_delta(layout, inserts, deletes),
        }
    }

    /// Whether [`super::IndexVersion::with_change_within`] builds a delta of `n` entries
    /// charged array by array ([`Self::from_delta_within_parallel`]: at or above the parallel
    /// threshold, where those charges are noise against the build and a bound's slack would
    /// be large) rather than as [`Self::from_delta`] within [`Self::delta_bound`], charged
    /// before it builds (DUR-6 slice 2: one reservation per pending snapshot).
    pub(crate) fn charged_exactly(n: usize) -> bool {
        n >= PARALLEL_BUILD_THRESHOLD
    }

    /// At most what [`Self::from_delta`] allocates at once for `n` entries in `layout` below
    /// the parallel threshold, where it builds one permutation after another: what every
    /// permutation keeps (its tombstone words and packed keys, [`PackedKeys::bound`]), plus
    /// what one holds while it builds (its entries, then their keys collected in place, whose
    /// shrinking reallocation may hold both blocks at once, and the packing's own).
    pub(crate) fn delta_bound(layout: Layout, n: usize) -> usize {
        use std::mem::size_of;
        debug_assert!(
            !Self::charged_exactly(n),
            "built in parallel above the threshold"
        );
        let (packed, packing) = PackedKeys::bound(n);
        let kept = n.div_ceil(64) * size_of::<u64>() + packed;
        let building = n * (size_of::<(Key, bool)>() + size_of::<Key>()) + packing;
        layout.permutations().len() * kept + building
    }

    /// [`Self::from_delta`], on one thread, every array reserved on `held` before it is
    /// made; what the run keeps stays reserved there, for its maker to hold while the run
    /// lives (`engine::equality::View`). A refusal leaves nothing made.
    pub(crate) fn from_delta_within(
        layout: Layout,
        inserts: &[EncodedQuad],
        deletes: &[EncodedQuad],
        held: &mut nrese_exec::Reservation,
    ) -> Result<Self, nrese_exec::BudgetExceeded> {
        let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
        for &permutation in layout.permutations() {
            perms[permutation as usize] = permutation_within(permutation, inserts, deletes, held)?;
        }
        Ok(Self::from_permutations(layout, perms))
    }

    /// [`Self::from_delta_within`] with its permutations built in parallel on the caller's
    /// pool once the delta makes it worthwhile ([`build_all`]'s threshold), each on a
    /// reservation of its own of `budget`, charged before its arrays are made. The run, and
    /// one reservation holding what it keeps, for its maker to hold while the run lives. A
    /// refusal leaves nothing made: the permutations built are freed before their charges go.
    pub(crate) fn from_delta_within_parallel(
        layout: Layout,
        inserts: &[EncodedQuad],
        deletes: &[EncodedQuad],
        budget: &std::sync::Arc<nrese_exec::Budget>,
    ) -> Result<(Self, nrese_exec::Reservation), nrese_exec::BudgetExceeded> {
        type Built = Result<(PermutationRun, nrese_exec::Reservation), nrese_exec::BudgetExceeded>;
        let wanted = layout.permutations();
        // One slot per permutation, on the stack: the parallel build allocates nothing beside
        // what its reservations cover (a collected list would be uncharged).
        let mut slots: [Option<Built>; Permutation::COUNT] = std::array::from_fn(|_| None);
        let fill = |(i, slot): (usize, &mut Option<Built>)| {
            let permutation = Permutation::ALL[i];
            if wanted.contains(&permutation) {
                let mut held = nrese_exec::Reservation::new(std::sync::Arc::clone(budget));
                // The run before its charge in the tuple: dropped first on a refusal elsewhere.
                *slot = Some(
                    permutation_within(permutation, inserts, deletes, &mut held)
                        .map(|run| (run, held)),
                );
            }
        };
        if inserts.len() + deletes.len() >= PARALLEL_BUILD_THRESHOLD {
            slots.par_iter_mut().enumerate().for_each(fill);
        } else {
            slots.iter_mut().enumerate().for_each(fill);
        }
        if let Some(Err(refused)) = slots.iter().flatten().find(|built| built.is_err()) {
            return Err(*refused);
        }
        let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
        let mut bytes = 0;
        for (i, slot) in slots.into_iter().enumerate() {
            if let Some(Ok((run, held))) = slot {
                perms[i] = run;
                bytes += held.transfer();
            }
        }
        let held = nrese_exec::Reservation::adopt(std::sync::Arc::clone(budget), bytes);
        Ok((Self::from_permutations(layout, perms), held))
    }

    /// Builds a tombstone-free run from arbitrary quads, removing duplicates. Used for bulk
    /// replacement, checkpoint loading and large commits that delete nothing
    /// ([`Self::from_commit`]). O(n log n), parallel over permutations and within
    /// each sort.
    pub(crate) fn from_quads(layout: Layout, quads: Vec<EncodedQuad>) -> Self {
        let mut builder = PermutationBuilder::planned(quads, layout.permutations());
        let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
        for &permutation in layout.permutations() {
            perms[permutation as usize] = PermutationRun {
                keys: builder.packed(permutation),
                tombstones: Box::default(),
            };
        }
        Self::from_permutations(layout, perms)
    }

    /// Assembles a run from the permutation runs of `layout`, which hold the same entries.
    /// The counts are derived from SPOG (part of every layout), so they can't disagree with
    /// the data.
    pub(crate) fn from_permutations(
        layout: Layout,
        perms: [PermutationRun; Permutation::COUNT],
    ) -> Self {
        let spog = &perms[Permutation::Spog as usize];
        let deletes = spog.tombstone_count();
        let inserts = spog.keys.len() as u64 - deletes;
        Self {
            layout,
            perms,
            inserts,
            deletes,
            quads_form: Default::default(),
            account: None,
            triples: None,
        }
    }

    pub(super) fn keep_triples(
        &mut self,
        budget: &std::sync::Arc<nrese_exec::Budget>,
        held: &mut nrese_exec::Reservation,
    ) -> Result<(), nrese_exec::BudgetExceeded> {
        let mut counts = nrese_exec::ChargedVec::new(std::sync::Arc::clone(budget));
        let pos = self.permutation(Permutation::Posg);
        let len = pos.keys.len();
        {
            // The summary only needs the predicate column, one block at a time.
            let capacity = len.min(BLOCK);
            let mut scratch = nrese_exec::Reservation::new(Arc::clone(budget));
            scratch.charge(capacity * size_of::<u64>())?;
            let mut predicates = [Vec::with_capacity(capacity)];
            for start in (0..len).step_by(BLOCK) {
                pos.keys
                    .decode_columns(start, (start + BLOCK).min(len), &[0], &mut predicates);
                for (i, predicate) in predicates[0].drain(..).enumerate() {
                    let sign = if pos.is_tombstone(start + i) { -1 } else { 1 };
                    match counts.last_mut() {
                        Some((p, count)) if *p == predicate => *count += sign,
                        _ => counts.push((predicate, sign))?,
                    }
                }
            }
        }
        let (counts, charge) = counts.into_parts();
        held.absorb(charge);
        self.triples = Some(TripleSummary {
            counts,
            _held: std::mem::replace(held, nrese_exec::Reservation::new(Arc::clone(budget))),
            compactions: AtomicUsize::new(0),
        });
        Ok(())
    }

    pub(super) fn predicate_delta(&self, predicate: u64) -> i64 {
        let counts = &self.triples.as_ref().expect("derived triple run").counts;
        counts
            .binary_search_by_key(&predicate, |&(p, _)| p)
            .map_or(0, |i| counts[i].1)
    }

    pub(super) fn compactions(&self) -> &AtomicUsize {
        &self
            .triples
            .as_ref()
            .expect("derived triple run")
            .compactions
    }

    #[cfg(test)]
    pub(super) fn triple_overhead(&self) -> usize {
        let counts = &self.triples.as_ref().unwrap().counts;
        counts.capacity() * size_of::<(u64, i64)>() + crate::term::ChargedArc::<Self>::COST
    }

    pub(crate) fn layout(&self) -> Layout {
        self.layout
    }

    #[inline]
    pub(crate) fn permutation(&self, permutation: Permutation) -> &PermutationRun {
        &self.perms[permutation as usize]
    }

    #[cfg(test)]
    pub(crate) fn inserts(&self) -> u64 {
        self.inserts
    }

    #[cfg(test)]
    pub(crate) fn deletes(&self) -> u64 {
        self.deletes
    }

    /// Number of entries (inserts + tombstones); the size used by the compaction policy.
    pub(crate) fn entries(&self) -> u64 {
        self.inserts + self.deletes
    }

    /// Every entry, inserts and tombstones alike, as `[subject, predicate, object, graph]`
    /// (raw ids), in SPOG order: every layout keeps that permutation.
    pub(crate) fn statements(&self) -> impl Iterator<Item = Key> + '_ {
        self.permutation(Permutation::Spog).keys.iter()
    }

    /// This run (of the default-graph layout) in the quad layout: SPOG, POSG and OSPG
    /// shared or copied, the graph-first permutations from the graph-last ones with each
    /// key's graph moved to the front, the same order since every graph is the default
    /// one. Tombstones stay where they are.
    pub(crate) fn with_quads_layout(&self) -> Self {
        debug_assert_eq!(self.layout, Layout::DefaultGraph);
        let built: Vec<(Permutation, PermutationRun)> = Layout::Quads
            .permutations()
            .par_iter()
            .map(|&permutation| {
                let run = match permutation.graph_last() {
                    None => self.perms[permutation as usize].clone(),
                    Some(last) => {
                        let source = &self.perms[last as usize];
                        PermutationRun {
                            keys: PackedKeys::from_sorted_iter(
                                source.keys.iter().map(|[a, b, c, g]| [g, a, b, c]),
                            ),
                            tombstones: source.tombstones.clone(),
                        }
                    }
                };
                (permutation, run)
            })
            .collect();
        let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
        for (permutation, run) in built {
            perms[permutation as usize] = run;
        }
        Self::from_permutations(Layout::Quads, perms)
    }

    /// This run in the quad layout ([`Self::with_quads_layout`]), made once and shared by
    /// every holder while any keeps it (DUR-6): N pending versions over one base hold one form
    /// of each of its runs, not N. A run of the quad layout is itself. Made without the slot's
    /// lock (the build is parallel on the caller's pool; no lock is held across pool work), so
    /// K callers that miss the slot at once make K conversions: the peak while they build grows
    /// with concurrent misses, it isn't bounded at one or two forms. Each
    /// that installs second takes the installed one and frees its own before returning, so
    /// once they return, all share one form. A form counts in `forms` from when it is made
    /// (its arrays exist a moment before) until it is freed. The slot's `Weak` keeps the
    /// form's `Arc` allocation, not its arrays, after the last holder lets it go, until the
    /// slot is filled again or the run is dropped: bounded metadata per source run.
    pub(crate) fn quads_layout_shared(self: &Arc<Self>, forms: &Forms) -> Arc<Self> {
        if self.layout == Layout::Quads {
            return Arc::clone(self);
        }
        if let Some(form) = self.quads_form.lock().upgrade() {
            return form;
        }
        let mut form = self.with_quads_layout();
        let bytes = form.memory_bytes();
        (forms.0).fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        form.account = Some(Accounted {
            bytes,
            forms: forms.clone(),
        });
        let form = Arc::new(form);
        let mut slot = self.quads_form.lock();
        if let Some(installed) = slot.upgrade() {
            return installed;
        }
        *slot = Arc::downgrade(&form);
        form
    }

    /// Whether this run is a shared quad-layout form, counted in its engine's [`Forms`].
    pub(crate) fn is_form(&self) -> bool {
        self.account.is_some()
    }

    /// Net contribution to the visible quad count.
    pub(crate) fn net(&self) -> i64 {
        self.inserts as i64 - self.deletes as i64
    }

    /// Heap bytes held.
    pub(crate) fn memory_bytes(&self) -> u64 {
        self.perms
            .iter()
            .map(|p| (p.keys.memory_bytes() + p.tombstones.len() * 8) as u64)
            .sum()
    }

    /// Bytes used in place from a mapped checkpoint.
    pub(crate) fn mapped_bytes(&self) -> u64 {
        self.perms
            .iter()
            .map(|p| p.keys.mapped_bytes() as u64)
            .sum()
    }

    /// Sign of `quad` in this run: +1 insert, -1 tombstone, 0 absent. O(log n).
    pub(crate) fn sign_of(&self, quad: &EncodedQuad) -> i64 {
        self.sign_of_counted(quad, &mut crate::visit::Free)
            .expect("nothing is counted")
    }

    /// [`Self::sign_of`], its searches counted on `account` before they are made: `None`
    /// once the account has stopped.
    pub(crate) fn sign_of_counted(
        &self,
        quad: &EncodedQuad,
        account: &mut impl crate::visit::Account,
    ) -> Option<i64> {
        let perm = self.permutation(Permutation::Spog);
        let key = Permutation::Spog.to_key(quad);
        Some(match perm.keys.range_counted(&key, &key, account)? {
            (start, end) if start == end => 0,
            (start, _) if perm.is_tombstone(start) => -1,
            _ => 1,
        })
    }

    pub(super) fn triple_sign_counted(
        &self,
        quad: &EncodedQuad,
        account: &mut impl crate::visit::Account,
    ) -> Option<i64> {
        let perm = self.permutation(Permutation::Spog);
        let key = Permutation::Spog.to_key(quad);
        let at = perm.keys.bound_counted(&key, account)?;
        if at == perm.keys.len() {
            return Some(0);
        }
        if !account.take(3) {
            return None;
        }
        Some(if perm.keys.get(at) != key {
            0
        } else if perm.is_tombstone(at) {
            -1
        } else {
            1
        })
    }
}

/// The packed permutations of a set of quads, one after another, from one array of keys,
/// 32 bytes per quad, in the quads' place (the same size). A permutation that is another's
/// partitioned by a leading component with few values (PSOG from SPOG, POSG from OSPG,
/// graph-first from graph-last) is derived by a stable counting partition of the keys'
/// positions, 4 bytes each ([`super::derive`]); the others reorder the keys in place and
/// sort them. Knowing
/// the permutations it will be asked for ([`Self::planned`]), it sorts the ones the others
/// derive from and derives those as soon as it can, keeping them packed until asked:
/// default-graph quads take two sorts instead of four, quads in named graphs three
/// instead of seven.
pub(crate) struct PermutationBuilder {
    keys: Vec<Key>,
    /// The order the keys are in.
    order: Permutation,
    /// The permutations still to be asked for and not built yet.
    wanted: Vec<Permutation>,
    /// Permutations built ahead of being asked for.
    ready: Vec<(Permutation, PackedKeys)>,
    /// Full sorts of the keys so far (the first one included): what deriving saves, and
    /// what a guard test counts.
    sorts: usize,
}

impl PermutationBuilder {
    /// For `quads`, in any order and with duplicates, nothing planned: every permutation
    /// asked for in the layout's order is sorted (the tests' oracle).
    #[cfg(test)]
    pub(crate) fn new(quads: Vec<EncodedQuad>) -> Self {
        Self::planned(quads, &[])
    }

    /// For `quads`, to be asked for the permutations in `wanted`, in any order.
    pub(crate) fn planned(mut quads: Vec<EncodedQuad>, wanted: &[Permutation]) -> Self {
        quads.par_sort_unstable();
        quads.dedup();
        Self {
            keys: quads.into_iter().map(EncodedQuad::components).collect(),
            order: Permutation::Spog,
            wanted: wanted.to_vec(),
            ready: Vec::new(),
            sorts: 1,
        }
    }

    /// Full sorts of the keys so far.
    #[cfg(test)]
    pub(crate) fn sorts(&self) -> usize {
        self.sorts
    }

    /// The quads' keys in `permutation`, packed.
    pub(crate) fn packed(&mut self, permutation: Permutation) -> PackedKeys {
        self.wanted.retain(|&p| p != permutation);
        if let Some(at) = self.ready.iter().position(|(p, _)| *p == permutation) {
            return self.ready.swap_remove(at).1;
        }
        if permutation == self.order {
            let packed = PackedKeys::from_sorted(&self.keys);
            self.derive_ahead();
            return packed;
        }
        let own = Ordered {
            keys: &self.keys,
            base: self.order,
            order: self.order,
            positions: None,
        };
        if let Some(positions) = own.partitioned(permutation) {
            let packed = self.ordered(permutation, &positions).packed();
            self.derive_ahead_from(permutation, Some(&positions));
            return packed;
        }
        // Sorted: a wanted permutation this one derives from, built ahead, else this one.
        let source = self
            .wanted
            .iter()
            .copied()
            .find(|&source| super::derive::derivable(source, permutation).is_some())
            .unwrap_or(permutation);
        self.sort_into(source);
        if source == permutation {
            let packed = PackedKeys::from_sorted(&self.keys);
            self.derive_ahead();
            return packed;
        }
        self.wanted.retain(|&p| p != source);
        self.ready
            .push((source, PackedKeys::from_sorted(&self.keys)));
        self.derive_ahead();
        self.packed(permutation)
    }

    /// The keys visited in `order` through `positions`.
    fn ordered<'k>(&'k self, order: Permutation, positions: &'k [u32]) -> Ordered<'k> {
        Ordered {
            keys: &self.keys,
            base: self.order,
            order,
            positions: Some(positions),
        }
    }

    /// Reorders the keys into `permutation` and sorts them.
    fn sort_into(&mut self, permutation: Permutation) {
        let order = self.order;
        self.keys.par_iter_mut().for_each(|key| {
            *key = permutation.to_key(&order.key_to_quad(key));
        });
        nrese_exec::sort::sort_keys(&mut self.keys);
        self.order = permutation;
        self.sorts += 1;
    }

    /// Builds the wanted permutations derivable from the keys as they are.
    fn derive_ahead(&mut self) {
        self.derive_ahead_from(self.order, None);
    }

    /// Builds the wanted permutations derivable from the keys visited in `order` through
    /// `positions` (`None`: as they are), and those derivable from them in turn.
    fn derive_ahead_from(&mut self, order: Permutation, positions: Option<&[u32]>) {
        let derivable: Vec<Permutation> = self
            .wanted
            .iter()
            .copied()
            .filter(|&p| super::derive::derivable(order, p).is_some())
            .collect();
        for permutation in derivable {
            let from = Ordered {
                keys: &self.keys,
                base: self.order,
                order,
                positions,
            };
            if let Some(derived) = from.partitioned(permutation) {
                let packed = self.ordered(permutation, &derived).packed();
                self.wanted.retain(|&p| p != permutation);
                self.ready.push((permutation, packed));
                self.derive_ahead_from(permutation, Some(&derived));
            }
        }
    }
}

/// One permutation of an exact delta, on one thread, every array reserved on `held` before
/// it is made; the entries' sort buffer released once the run is packed, what the run keeps
/// still reserved there.
fn permutation_within(
    permutation: Permutation,
    inserts: &[EncodedQuad],
    deletes: &[EncodedQuad],
    held: &mut nrese_exec::Reservation,
) -> Result<PermutationRun, nrese_exec::BudgetExceeded> {
    let entries_bytes = (inserts.len() + deletes.len()) * std::mem::size_of::<(Key, bool)>();
    held.charge(entries_bytes)?;
    let mut entries: Vec<(Key, bool)> = Vec::with_capacity(inserts.len() + deletes.len());
    entries.extend(inserts.iter().map(|q| (permutation.to_key(q), false)));
    entries.extend(deletes.iter().map(|q| (permutation.to_key(q), true)));
    entries.sort_unstable_by_key(|entry| entry.0);
    let built = PermutationRun::from_sorted_within(entries, held, false);
    held.release(entries_bytes);
    built
}

/// Builds the permutations of `layout` (the others stay empty), in parallel once `size`
/// makes it worthwhile.
pub(crate) fn build_all(
    layout: Layout,
    size: usize,
    build: impl Fn(Permutation) -> PermutationRun + Sync,
) -> [PermutationRun; Permutation::COUNT] {
    let wanted = layout.permutations();
    let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
    if size >= PARALLEL_BUILD_THRESHOLD {
        let built: Vec<PermutationRun> = wanted.par_iter().map(|&p| build(p)).collect();
        for (&permutation, run) in wanted.iter().zip(built) {
            perms[permutation as usize] = run;
        }
    } else {
        for &permutation in wanted {
            perms[permutation as usize] = build(permutation);
        }
    }
    perms
}

/// [`build_all`], at most `at_once` permutations built at once: in batches of that many,
/// each batch's permutations in the result before the next batch begins.
pub(crate) fn build_bounded(
    layout: Layout,
    size: usize,
    at_once: usize,
    build: impl Fn(Permutation) -> PermutationRun + Sync,
) -> [PermutationRun; Permutation::COUNT] {
    let mut perms: [PermutationRun; Permutation::COUNT] = Default::default();
    for batch in layout.permutations().chunks(at_once.max(1)) {
        if size >= PARALLEL_BUILD_THRESHOLD && batch.len() > 1 {
            let built: Vec<PermutationRun> = batch.par_iter().map(|&p| build(p)).collect();
            for (&permutation, run) in batch.iter().zip(built) {
                perms[permutation as usize] = run;
            }
        } else {
            for &permutation in batch {
                perms[permutation as usize] = build(permutation);
            }
        }
    }
    perms
}
