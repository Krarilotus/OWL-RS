//! The saturation's capacity envelope ([`super::Budget::task_memory`]): what it observes
//! and how (docs/design/owl2-dl.md §13).

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// One engine's observations: the capacity the engine itself holds (program, arena,
/// registry, cores, inputs and results) and the latest sum of its contexts' publications,
/// reserved from the request's envelope where there is one.
#[derive(Debug)]
pub(super) struct Observer {
    limit: usize,
    owned: AtomicUsize,
    contexts: AtomicUsize,
    peak: AtomicUsize,
    envelope: Option<nrese_exec::Gauge<nrese_exec::Envelope>>,
}

impl Observer {
    pub fn new(limit: usize, envelope: Option<nrese_exec::Envelope>) -> Self {
        Self {
            limit,
            owned: AtomicUsize::new(0),
            contexts: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            envelope: envelope.map(nrese_exec::Gauge::new),
        }
    }

    pub fn used(&self) -> usize {
        self.owned
            .load(Relaxed)
            .saturating_add(self.contexts.load(Relaxed))
    }

    pub fn peak(&self) -> usize {
        self.peak.load(Relaxed)
    }

    /// Replaces `release` bytes the engine holds with `add`; false past the limit.
    pub fn own(&self, add: usize, release: usize) -> bool {
        self.owned.fetch_add(add, Relaxed);
        self.owned.fetch_sub(release, Relaxed);
        self.record()
    }

    /// The contexts' sum; false past the limit.
    pub fn sample(&self, contexts: usize) -> bool {
        self.contexts.store(contexts, Relaxed);
        self.record()
    }

    fn record(&self) -> bool {
        let used = self.used();
        self.peak.fetch_max(used, Relaxed);
        used <= self.limit
            && self
                .envelope
                .as_ref()
                .is_none_or(|envelope| envelope.follow(used))
    }
}

pub(super) fn vec<T>(v: &Vec<T>) -> usize {
    v.capacity() * size_of::<T>()
}

/// Pushes `value`, adding the list's capacity growth to `bytes`.
pub(super) fn push<T>(list: &mut Vec<T>, value: T, bytes: &mut usize) {
    let before = vec(list);
    list.push(value);
    *bytes += vec(list) - before;
}

pub(super) fn nested<T>(v: &Vec<Vec<T>>) -> usize {
    vec(v) + v.iter().map(vec).sum::<usize>()
}

/// Hash table capacity excludes control bytes and spare buckets. Estimate the backing
/// allocation from its 7/8 load factor, rounding up to a power of two, plus a control group.
pub(super) fn table<K, V>(capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let buckets = capacity.saturating_mul(8).div_ceil(7).next_power_of_two();
    buckets
        .saturating_mul(size_of::<(K, V)>() + 1)
        .saturating_add(16)
}

pub(super) fn map<K, V, S>(m: &hashbrown::HashMap<K, V, S>) -> usize {
    table::<K, V>(m.capacity())
}

pub(super) fn lists<K, V, S>(m: &hashbrown::HashMap<K, Vec<V>, S>) -> usize {
    map(m) + m.values().map(vec).sum::<usize>()
}

pub(super) fn set<K, S>(s: &hashbrown::HashSet<K, S>) -> usize {
    table::<K, ()>(s.capacity())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_capacity_and_context_samples_share_the_envelope() {
        let observer = Observer::new(100, None);
        assert!(observer.own(20, 0));
        assert!(observer.sample(70));
        assert_eq!((observer.used(), observer.peak()), (90, 90));
        assert!(!observer.sample(90));
        assert_eq!((observer.used(), observer.peak()), (110, 110));
        assert!(observer.own(5, 20));
        assert!(observer.sample(0));
        assert_eq!((observer.used(), observer.peak()), (5, 110));
    }
}
