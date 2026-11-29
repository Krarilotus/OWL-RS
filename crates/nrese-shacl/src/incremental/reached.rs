//! Sorted node sets held by the affected walk. The charge follows the storage.

use nrese_engine::TermId;
use nrese_exec::{Budget, BudgetExceeded, ChargedVec, POLL_UNITS};

pub(super) struct Reached<'a>(ChargedVec<TermId, &'a Budget>);

impl<'a> Reached<'a> {
    pub(super) fn new(budget: &'a Budget) -> Self {
        Self(ChargedVec::new(budget))
    }

    pub(super) fn from_sorted(
        budget: &'a Budget,
        nodes: &[TermId],
    ) -> Result<Self, BudgetExceeded> {
        Ok(Self(ChargedVec::collect(
            budget,
            nodes.len(),
            nodes.iter().copied(),
        )?))
    }

    pub(super) fn from_unsorted(
        mut items: ChargedVec<TermId, &'a Budget>,
        keep_storage: bool,
    ) -> Result<Self, BudgetExceeded> {
        let raw_len = items.len();
        items.sort_unstable();
        let mut previous = None;
        items.retain(|&node| previous.replace(node) != Some(node));
        // The first batch's storage survives while later batches grow. Shrinking
        // when fewer than half the keys survive avoids holding two raw buffers.
        if keep_storage && raw_len - items.len() > items.len() {
            items.shrink_to_fit()?;
        }
        Ok(Self(items))
    }

    /// Take over the sorted output of the path producer and charge its capacity now.
    pub(super) fn adopt(budget: &'a Budget, nodes: Vec<TermId>) -> Result<Self, BudgetExceeded> {
        Ok(Self(ChargedVec::new(budget).adopt_vec(nodes)?))
    }

    pub(super) fn as_slice(&self) -> &[TermId] {
        &self.0
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn contains(&self, node: &TermId) -> bool {
        self.0.binary_search(node).is_ok()
    }

    pub(super) fn reserve_exact(&mut self, additional: usize) -> Result<(), BudgetExceeded> {
        self.0.reserve_exact(additional)
    }

    pub(super) fn union(&mut self, other: Self) -> Result<(), BudgetExceeded> {
        if self.is_empty() {
            *self = other;
            return Ok(());
        }
        self.union_sorted(other.as_slice())
    }

    /// Adds `other`, which must be sorted and free of duplicates (as every set here is),
    /// growing the storage by exactly the nodes it doesn't hold yet.
    pub(super) fn union_sorted(&mut self, other: &[TermId]) -> Result<(), BudgetExceeded> {
        debug_assert!(
            other.windows(2).all(|pair| pair[0] < pair[1]),
            "union_sorted: the added nodes must be sorted and unique"
        );
        self.union_sorted_terms(other.iter().copied(), usize::MAX, || Ok(()), || Ok(()))
            .map(|_| ())
    }

    /// Merge a sorted, unique batch, or return false if its union would exceed `limit`.
    /// Count growth before allocating so a cutoff keeps the existing storage.
    pub(super) fn union_sorted_terms<E: From<BudgetExceeded>>(
        &mut self,
        mut other: impl DoubleEndedIterator<Item = TermId> + ExactSizeIterator + Clone,
        limit: usize,
        tick: impl Fn() -> Result<(), E>,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<bool, E> {
        if other.len() > limit {
            return Ok(false);
        }
        if self.is_empty() {
            check()?;
            self.0.reserve_exact(other.len())?;
            check()?;
            while other.len() != 0 {
                let count = other.len().min(POLL_UNITS as usize);
                self.0.extend_bounded(count, other.by_ref().take(count))?;
                check()?;
            }
            return Ok(true);
        }
        // Count new nodes first so an overlapping set is only charged for actual growth.
        let room = limit - self.len();
        let mut left = self.0.iter().copied().peekable();
        let mut added = 0;
        for node in other.clone() {
            tick()?;
            while left.next_if(|&earlier| earlier < node).is_some() {
                tick()?;
            }
            if left.peek() != Some(&node) {
                if added == room {
                    return Ok(false);
                }
                added += 1;
            }
        }
        if added == 0 {
            return Ok(true);
        }

        // Merge from the tail into the reserved space. The prefix that remains when
        // the right side is exhausted is already in place.
        let mut left = self.len();
        let mut end = left + added;
        // Exactly the new nodes: a doubling would hold, and charge, up to twice the set.
        check()?;
        self.0.reserve_exact(added)?;
        let fill = other.clone().next().expect("the batch has new nodes");
        for start in (left..end).step_by(POLL_UNITS as usize) {
            check()?;
            self.0
                .resize(start + (end - start).min(POLL_UNITS as usize), fill)?;
        }
        check()?;
        for node in other.rev() {
            tick()?;
            while left > 0 && self.0[left - 1] > node {
                tick()?;
                left -= 1;
                end -= 1;
                self.0[end] = self.0[left];
            }
            if left == 0 || self.0[left - 1] != node {
                end -= 1;
                self.0[end] = node;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn ids(raw: &[u64]) -> Vec<TermId> {
        raw.iter().copied().map(TermId::from_raw).collect()
    }

    /// The merge of two sorted, duplicate-free sets is their union, sorted and free of
    /// duplicates, and the storage after a merge into a nonempty set holds no more than it.
    #[test]
    fn a_merge_is_the_sorted_union_in_storage_of_its_size() {
        let cases: [(&[u64], &[u64]); 8] = [
            (&[], &[]),
            (&[], &[1, 4]),
            (&[2, 5], &[]),
            (&[1, 2, 3], &[1, 2, 3]),
            (&[1, 3, 5], &[2, 4, 6]),
            (&[1, 2], &[7, 8, 9]),
            (&[7, 8, 9], &[1, 2]),
            (&[1, 4, 9], &[0, 4, 5, 9, 10]),
        ];
        let budget = Budget::unlimited();
        for (left, right) in cases {
            let expected: Vec<TermId> = ids(left)
                .into_iter()
                .chain(ids(right))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let mut set = Reached::from_sorted(&budget, &ids(left)).expect("unlimited");
            set.union_sorted(&ids(right)).expect("unlimited");
            assert_eq!(set.as_slice(), expected, "{left:?} with {right:?}");
            if !left.is_empty() {
                assert_eq!(set.0.capacity(), expected.len(), "{left:?} with {right:?}");
            }
        }
    }
}
