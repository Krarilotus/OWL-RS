//! Permutations derived from a sorted one by a stable partition instead of a sort.
//!
//! Keys sorted in order X, partitioned stably by one component c, are sorted in the order
//! T = c followed by X without c: among keys with the same c, X's order over the other
//! components is T's. With few distinct values of c (predicates, graphs), that is a
//! counting partition: one pass to count, one to scatter, instead of an O(n log n)
//! comparison sort of 32-byte keys. PSOG comes from SPOG and POSG from OSPG by
//! predicate; each graph-first permutation comes from its graph-last one by graph.
//!
//! What is partitioned are the keys' positions (4 bytes each), not the keys (32): the
//! packer gathers each block's keys through them ([`PackedKeys::from_sorted_gathered`]),
//! so a derived permutation holds an eighth of a copy of the keys, and positions
//! partition again for a permutation derived from a derived one.

use rayon::prelude::*;

use super::keys::PackedKeys;
use crate::quad::{Key, Permutation};

/// Distinct values of the partitioning component beyond which the caller sorts instead.
/// Each part keeps a count and a start per value and searches the values for every key,
/// so the partition slows with them: past 256 values, loads of 1.2 to 19.2 million quads
/// with the lower of two caps (256 or 1,024, 1,024 or 8,192) were as fast or faster
/// (docs/design/performance.md, 11 Nov). An attempt on a component with more values (most
/// objects) also gives up early: a part stops once it has seen more than this many.
const MAX_BUCKETS: usize = 1 << 8;

/// Keys per parallel part, at least.
const PART: usize = 1 << 15;

/// The position in `from`'s keys of the component `to` starts with, if `to` is that
/// component followed by `from`'s order without it (and differs from `from`).
pub(crate) fn derivable(from: Permutation, to: Permutation) -> Option<usize> {
    let (f, t) = (from.order(), to.order());
    if f == t {
        return None;
    }
    let at = f.iter().position(|&c| c == t[0])?;
    f.iter()
        .copied()
        .filter(|&c| c != t[0])
        .eq(t[1..].iter().copied())
        .then_some(at)
}

/// Keys stored in one permutation (`base`), visited in the order of another through their
/// positions, which sort them in that order.
pub(crate) struct Ordered<'k> {
    pub keys: &'k [Key],
    pub base: Permutation,
    /// The order the positions sort the keys in.
    pub order: Permutation,
    /// `None`: the keys' own order (`order == base`).
    pub positions: Option<&'k [u32]>,
}

impl Ordered<'_> {
    fn len(&self) -> usize {
        self.positions.map_or(self.keys.len(), <[u32]>::len)
    }

    fn position(&self, i: usize) -> usize {
        self.positions.map_or(i, |p| p[i] as usize)
    }

    /// The keys in `to` (derivable from this order), as positions: a stable partition on
    /// `to`'s first component. `None` if `to` isn't derivable, the keys don't fit `u32`
    /// positions, or that component has more than [`MAX_BUCKETS`] values (the caller
    /// sorts).
    pub(crate) fn partitioned(&self, to: Permutation) -> Option<Vec<u32>> {
        derivable(self.order, to)?;
        u32::try_from(self.keys.len()).ok()?;
        let n = self.len();
        // The component's place in the stored keys.
        let at = self.base.order().iter().position(|&c| c == to.order()[0])?;
        let value = |i: usize| self.keys[self.position(i)][at];
        let part = (n / (rayon::current_num_threads() * 4)).max(PART);
        let parts: Vec<std::ops::Range<usize>> =
            (0..n).step_by(part).map(|s| s..(s + part).min(n)).collect();
        // The distinct values, sorted: a key's bucket is its value's rank.
        let mut values: Vec<u64> = parts
            .par_iter()
            .map(|range| {
                let mut seen = hashbrown::HashSet::new();
                for i in range.clone() {
                    seen.insert(value(i));
                    if seen.len() > MAX_BUCKETS {
                        return None;
                    }
                }
                Some(seen.into_iter().collect::<Vec<u64>>())
            })
            .collect::<Option<Vec<_>>>()?
            .concat();
        values.par_sort_unstable();
        values.dedup();
        if values.len() > MAX_BUCKETS {
            return None;
        }
        let bucket = |i: usize| values.binary_search(&value(i)).expect("a seen value");
        // Each part's count per bucket, then each part's first output per bucket: buckets
        // in order, and within a bucket the parts in order, which keeps it stable.
        let counts: Vec<Vec<usize>> = parts
            .par_iter()
            .map(|range| {
                let mut count = vec![0usize; values.len()];
                for i in range.clone() {
                    count[bucket(i)] += 1;
                }
                count
            })
            .collect();
        let mut starts: Vec<Vec<usize>> = vec![vec![0; values.len()]; parts.len()];
        let mut next = 0;
        for b in 0..values.len() {
            for (p, count) in counts.iter().enumerate() {
                starts[p][b] = next;
                next += count[b];
            }
        }
        debug_assert_eq!(next, n);
        let mut out: Vec<u32> = Vec::with_capacity(n);
        let target = Target(out.as_mut_ptr());
        parts
            .par_iter()
            .zip(starts.into_par_iter())
            .for_each(|(range, mut cursor)| {
                let target = &target;
                for i in range.clone() {
                    let b = bucket(i);
                    // SAFETY: the parts' cursors cover disjoint ranges of `0..n` (counted
                    // above), each written once, within `out`'s capacity; positions fit
                    // `u32` (checked above).
                    unsafe { target.0.add(cursor[b]).write(self.position(i) as u32) };
                    cursor[b] += 1;
                }
            });
        // SAFETY: every position below `n` was written once by the scatter above.
        unsafe { out.set_len(n) };
        Some(out)
    }

    /// The keys in `order`, packed.
    pub(crate) fn packed(&self) -> PackedKeys {
        let (keys, base, to) = (self.keys, self.base, self.order);
        match self.positions {
            None => PackedKeys::from_sorted(keys),
            Some(positions) => PackedKeys::from_sorted_gathered(positions.len(), |range, out| {
                out.extend(
                    positions[range]
                        .iter()
                        .map(|&p| to.to_key(&base.key_to_quad(&keys[p as usize]))),
                );
            }),
        }
    }
}

/// The scatter's destination, shared by the parts, which write disjoint positions.
struct Target(*mut u32);

// SAFETY: the parts write disjoint positions of one allocation that outlives them.
unsafe impl Sync for Target {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quad::EncodedQuad;

    /// Quads whose subjects, predicates and objects all have few values (within
    /// [`MAX_BUCKETS`]), so every derivable pair partitions: the pair-and-chain coverage.
    fn quads(n: usize, graphs: u64) -> Vec<EncodedQuad> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = |m: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % m
        };
        (0..n)
            .map(|_| EncodedQuad::from_components([next(200), next(7), next(250), next(graphs)]))
            .collect()
    }

    /// The permutations of each layout cost the sorts the design says (P1-F7, docs/design/
    /// performance.md §0): default-graph quads two instead of four, quads in named graphs
    /// three instead of seven. A planner change that falls back to sorting fails here.
    #[test]
    fn planned_layouts_sort_as_few_times_as_designed() {
        // Subjects and objects past the partition's bucket limit, as in real data (with few
        // objects, even OSPG derives and one sort does).
        let wide = |n: u64, graphs: u64| -> Vec<EncodedQuad> {
            (0..n)
                .map(|i| {
                    let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    EncodedQuad::from_components([
                        x % 1_000_003,
                        i % 7,
                        (x >> 20) % 2_000_003,
                        i % graphs,
                    ])
                })
                .collect()
        };
        for (layout, graphs, expected) in [
            (crate::index::Layout::DefaultGraph, 1, 2),
            (crate::index::Layout::Quads, 5, 3),
        ] {
            let quads = wide(200_000, graphs);
            let mut builder = crate::index::run::PermutationBuilder::planned(
                quads.clone(),
                layout.permutations(),
            );
            for &permutation in layout.permutations() {
                let keys = builder.packed(permutation);
                assert_eq!(
                    keys.len(),
                    sorted(&quads, permutation).len(),
                    "{permutation:?}"
                );
            }
            assert_eq!(builder.sorts(), expected, "{layout:?}");
        }
    }

    fn sorted(quads: &[EncodedQuad], permutation: Permutation) -> Vec<Key> {
        let mut keys: Vec<Key> = quads.iter().map(|q| permutation.to_key(q)).collect();
        keys.sort_unstable();
        keys.dedup();
        keys
    }

    #[test]
    fn the_derivable_pairs_are_the_partitions_by_a_leading_component() {
        use Permutation::*;
        assert_eq!(derivable(Spog, Psog), Some(1));
        assert_eq!(derivable(Ospg, Posg), Some(2));
        assert_eq!(derivable(Spog, Gspo), Some(3));
        assert_eq!(derivable(Posg, Gpos), Some(3));
        assert_eq!(derivable(Ospg, Gosp), Some(3));
        assert_eq!(derivable(Psog, Gpso), Some(3));
        // OSPG is SPOG partitioned by object; with many objects that falls back to a sort.
        assert_eq!(derivable(Spog, Ospg), Some(2));
        assert_eq!(derivable(Spog, Posg), None);
        assert_eq!(derivable(Posg, Psog), None);
        assert_eq!(derivable(Spog, Spog), None);
    }

    /// By default, this test partitions 40,000 quads across multiple chunks. With `NRESE_CHECK_TIER=nightly`, it uses 100,000.
    #[test]
    fn a_partition_equals_a_sort_for_every_derivable_pair_and_chain() {
        let mut derived_pairs = 0;
        let cases = if crate::check_tier::nightly() {
            100_000
        } else {
            40_000
        };
        for graphs in [1, 3, 50] {
            let quads = quads(cases, graphs);
            for base in Permutation::ALL {
                let keys = sorted(&quads, base);
                let own = Ordered {
                    keys: &keys,
                    base,
                    order: base,
                    positions: None,
                };
                for to in Permutation::ALL {
                    let Some(positions) = own.partitioned(to) else {
                        continue;
                    };
                    derived_pairs += 1;
                    let derived = Ordered {
                        keys: &keys,
                        base,
                        order: to,
                        positions: Some(&positions),
                    };
                    let packed: Vec<Key> = derived.packed().iter().collect();
                    assert_eq!(packed, sorted(&quads, to), "{base:?} -> {to:?}");
                    // And one step further, from the derived positions.
                    for next in Permutation::ALL {
                        if let Some(further) = derived.partitioned(next) {
                            let again = Ordered {
                                keys: &keys,
                                base,
                                order: next,
                                positions: Some(&further),
                            };
                            let packed: Vec<Key> = again.packed().iter().collect();
                            assert_eq!(
                                packed,
                                sorted(&quads, next),
                                "{base:?} -> {to:?} -> {next:?}"
                            );
                        }
                    }
                }
                assert!(
                    keys.len() > PART,
                    "{graphs} graphs: {} distinct keys",
                    keys.len()
                );
            }
        }
        assert!(derived_pairs > 20, "{derived_pairs}");
    }

    #[test]
    fn many_distinct_values_leave_it_to_a_sort() {
        let quads = quads(200_000, 1 << 20);
        let keys = sorted(&quads, Permutation::Spog);
        let own = Ordered {
            keys: &keys,
            base: Permutation::Spog,
            order: Permutation::Spog,
            positions: None,
        };
        assert!(own.partitioned(Permutation::Gspo).is_none());
    }

    /// Only a component with at most 256 values (predicates, a few graphs) is partitioned;
    /// past that its permutation is sorted, which loads as fast or faster (the partition's
    /// count tables and searches grow with the values). Dense data with thousands of
    /// objects sorts OSPG and still derives PSOG and POSG by predicate; thousands of
    /// predicates or graphs sort theirs too. Every permutation holds what a plain sort gives
    /// either way.
    #[test]
    fn many_valued_components_are_sorted_few_valued_ones_derived() {
        use crate::index::Layout;
        // (layout, objects, predicates, graphs, full sorts)
        for (layout, objects, predicates, graphs, sorts) in [
            // 256 objects: OSPG derived; 257: sorted.
            (Layout::DefaultGraph, 256, 7, 1, 1),
            (Layout::DefaultGraph, 257, 7, 1, 2),
            (Layout::DefaultGraph, 4_000, 7, 1, 2),
            (Layout::DefaultGraph, 4_000, 2_000, 1, 4),
            // Few graphs derive the graph-first permutations, many sort them.
            (Layout::Quads, 4_000, 7, 5, 3),
            (Layout::Quads, 4_000, 7, 2_000, 6),
        ] {
            let quads: Vec<EncodedQuad> = (0..100_000u64)
                .map(|i| {
                    let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    EncodedQuad::from_components([
                        x % 20_011,
                        (x >> 16) % predicates,
                        (x >> 32) % objects,
                        (x >> 48) % graphs,
                    ])
                })
                .collect();
            let case =
                format!("{layout:?}, {objects} objects, {predicates} predicates, {graphs} graphs");
            let mut builder = crate::index::run::PermutationBuilder::planned(
                quads.clone(),
                layout.permutations(),
            );
            for &permutation in layout.permutations() {
                let keys: Vec<Key> = builder.packed(permutation).iter().collect();
                assert_eq!(keys, sorted(&quads, permutation), "{case}: {permutation:?}");
            }
            assert_eq!(builder.sorts(), sorts, "{case}");
        }
    }

    /// Spec: a commit of as many inserts as from which it is built as a load builds holds in
    /// every permutation what its delta's own build holds: both layouts, few and many
    /// predicates; with no delete, no tombstone, and with one delete beside them, that delete
    /// as one tombstone in every permutation.
    #[test]
    fn a_commit_built_as_a_load_holds_what_its_delta_holds() {
        use crate::index::Layout;
        use crate::index::run::{COMMIT_LOAD_THRESHOLD, PermutationRun, Run};
        let n = COMMIT_LOAD_THRESHOLD as u64;
        for (layout, graphs) in [(Layout::DefaultGraph, 1), (Layout::Quads, 5)] {
            for predicates in [3, 5_000] {
                let inserts: Vec<EncodedQuad> = (0..n)
                    .map(|i| {
                        let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                        EncodedQuad::from_components([i, x % predicates, x >> 40, i % graphs])
                    })
                    .collect();
                let deleted = EncodedQuad::from_components([n, 0, 0, 0]);
                for deletes in [&[][..], &[deleted][..]] {
                    let (built, delta) = (
                        Run::from_commit(layout, &inserts, deletes),
                        Run::from_delta(layout, &inserts, deletes),
                    );
                    let case = format!("{layout:?}, {predicates} predicates, {deletes:?} deleted");
                    assert_eq!(built.inserts(), delta.inserts(), "{case}");
                    assert_eq!(built.deletes(), deletes.len() as u64, "{case}");
                    for &permutation in layout.permutations() {
                        let (a, b) = (
                            built.permutation(permutation),
                            delta.permutation(permutation),
                        );
                        let keys = |run: &PermutationRun| run.keys.iter().collect::<Vec<Key>>();
                        assert_eq!(keys(a), keys(b), "{case}: {permutation:?}");
                        let tombstones = |run: &PermutationRun| {
                            let keys = keys(run);
                            let at = (0..keys.len()).filter(|&i| run.is_tombstone(i));
                            at.map(|i| keys[i]).collect::<Vec<Key>>()
                        };
                        let expected: Vec<Key> =
                            deletes.iter().map(|q| permutation.to_key(q)).collect();
                        assert_eq!(tombstones(a), expected, "{case}: {permutation:?}");
                    }
                }
            }
        }
    }
}
