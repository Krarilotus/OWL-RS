use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

const FANOUT: usize = 64;
type Bucket<T> = Arc<BTreeMap<String, Arc<T>>>;
type Page<T> = Arc<[Bucket<T>; FANOUT]>;

/// Copy one page and one small bucket on a change. Readers keep their old roots.
pub(super) struct Sources<T> {
    pages: Arc<[Page<T>; FANOUT]>,
    hash: RandomState,
}

impl<T> Default for Sources<T> {
    fn default() -> Self {
        let empty = Arc::new(BTreeMap::new());
        let page = Arc::new(std::array::from_fn(|_| Arc::clone(&empty)));
        Self {
            pages: Arc::new(std::array::from_fn(|_| Arc::clone(&page))),
            hash: RandomState::new(),
        }
    }
}

impl<T> Clone for Sources<T> {
    fn clone(&self) -> Self {
        Self {
            pages: Arc::clone(&self.pages),
            hash: self.hash.clone(),
        }
    }
}

impl<T> Sources<T> {
    fn locate(&self, key: &str) -> (usize, usize) {
        let hash = self.hash.hash_one(key) as usize;
        (hash % FANOUT, (hash / FANOUT) % FANOUT)
    }

    pub(super) fn get(&self, key: &str) -> Option<&T> {
        let (page, bucket) = self.locate(key);
        self.pages[page][bucket].get(key).map(Arc::as_ref)
    }

    pub(super) fn put(&mut self, key: String, value: Option<T>) {
        let (page, bucket) = self.locate(&key);
        let pages = Arc::make_mut(&mut self.pages);
        let page = Arc::make_mut(&mut pages[page]);
        let bucket = Arc::make_mut(&mut page[bucket]);
        if let Some(value) = value {
            bucket.insert(key, Arc::new(value));
        } else {
            bucket.remove(&key);
        }
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &T> {
        self.pages
            .iter()
            .flat_map(|page| page.iter())
            .flat_map(|bucket| bucket.values().map(Arc::as_ref))
    }
}
