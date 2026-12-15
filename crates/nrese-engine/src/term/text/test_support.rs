//! Test-only observation probes and full-postings snapshot helpers for dictionary index builds.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::TextIndex;

pub(crate) type ShardPostings = BTreeMap<Box<str>, Vec<(u64, u16)>>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TextIndexSnapshot {
    pub(crate) covered: u64,
    pub(crate) documents: u64,
    pub(crate) total_words: u64,
    pub(crate) word_count: usize,
    pub(crate) lengths: Vec<u16>,
    pub(crate) postings: Vec<ShardPostings>,
}

impl TextIndex {
    pub(crate) fn snapshot_for_test(&self) -> TextIndexSnapshot {
        TextIndexSnapshot {
            covered: self.covered,
            documents: self.documents,
            total_words: self.total_words,
            word_count: self.word_count,
            lengths: self.lengths.clone(),
            postings: self
                .shards
                .iter()
                .map(|shard| {
                    shard
                        .iter()
                        .map(|(word, postings)| (word.clone(), postings.decode()))
                        .collect()
                })
                .collect(),
        }
    }
}

/// The three parallel build sites in dictionary index construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Site {
    IriNames = 0,
    TextParts = 1,
    TextShards = 2,
}

/// The lock holder's thread id and the interval its guards were held.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GuardWindow {
    pub(crate) holder: ThreadId,
    pub(crate) taken_at: Instant,
    pub(crate) released_at: Option<Instant>,
}

impl GuardWindow {
    pub(crate) fn contains(&self, at: Instant) -> bool {
        at >= self.taken_at && self.released_at.is_none_or(|end| at <= end)
    }
}

/// Per-dictionary build probe bound to one dictionary under test.
pub(crate) struct BuildProbe {
    batch_size: Option<u64>,
    park_site: Option<Site>,
    check_pool: Option<Arc<rayon::ThreadPool>>,
    window: Mutex<Option<GuardWindow>>,
    parked_once: AtomicBool,
    park_state: Mutex<(bool, bool)>,
    park_cv: Condvar,
    released: Mutex<bool>,
    released_cv: Condvar,
    non_holder_ran: [AtomicBool; 3],
    non_holder_on_rayon: [AtomicBool; 3],
    any_on_rayon: [AtomicBool; 3],
}

impl BuildProbe {
    pub(crate) fn new(
        park_site: Option<Site>,
        check_pool: Option<Arc<rayon::ThreadPool>>,
        batch_size: Option<u64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            batch_size,
            park_site,
            check_pool,
            window: Mutex::new(None),
            parked_once: AtomicBool::new(false),
            park_state: Mutex::new((false, false)),
            park_cv: Condvar::new(),
            released: Mutex::new(false),
            released_cv: Condvar::new(),
            non_holder_ran: [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ],
            non_holder_on_rayon: [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ],
            any_on_rayon: [
                AtomicBool::new(false),
                AtomicBool::new(false),
                AtomicBool::new(false),
            ],
        })
    }

    pub(crate) fn batch_size(&self) -> Option<u64> {
        self.batch_size
    }

    pub(crate) fn enter_guards(self: &Arc<Self>) -> Option<GuardSpan> {
        let mut slot = self.window.lock();
        if slot.is_some() {
            return None;
        }
        *slot = Some(GuardWindow {
            holder: std::thread::current().id(),
            taken_at: Instant::now(),
            released_at: None,
        });
        drop(slot);
        Some(GuardSpan {
            probe: Arc::clone(self),
        })
    }

    pub(crate) fn on_item(&self, site: Site) {
        let holder = self.window.lock().map(|w| w.holder);
        let is_holder = Some(std::thread::current().id()) == holder;
        let in_checked_pool = self
            .check_pool
            .as_ref()
            .is_some_and(|pool| pool.current_thread_index().is_some());
        let in_any_rayon = in_checked_pool || rayon::current_thread_index().is_some();
        if in_any_rayon {
            self.any_on_rayon[site as usize].store(true, Ordering::Release);
        }
        if !is_holder {
            self.non_holder_ran[site as usize].store(true, Ordering::Release);
            if in_any_rayon {
                self.non_holder_on_rayon[site as usize].store(true, Ordering::Release);
            }
            if self.park_site == Some(site) && !self.parked_once.swap(true, Ordering::AcqRel) {
                {
                    let mut state = self.park_state.lock();
                    state.0 = true;
                    self.park_cv.notify_all();
                }
                let mut released = self.released.lock();
                while !*released {
                    self.released_cv.wait(&mut released);
                }
            }
        }
    }

    pub(crate) fn wait_parked(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.park_state.lock();
        while !state.0 && !state.1 {
            if self.park_cv.wait_until(&mut state, deadline).timed_out() {
                break;
            }
        }
        state.0
    }

    pub(crate) fn release(&self) {
        let mut released = self.released.lock();
        *released = true;
        self.released_cv.notify_all();
    }

    pub(crate) fn window(&self) -> Option<GuardWindow> {
        *self.window.lock()
    }

    pub(crate) fn non_holder_ran(&self, site: Site) -> bool {
        self.non_holder_ran[site as usize].load(Ordering::Acquire)
    }

    pub(crate) fn non_holder_on_rayon(&self, site: Site) -> bool {
        self.non_holder_on_rayon[site as usize].load(Ordering::Acquire)
    }

    pub(crate) fn any_on_rayon(&self, site: Site) -> bool {
        self.any_on_rayon[site as usize].load(Ordering::Acquire)
    }
}

pub(crate) struct GuardSpan {
    probe: Arc<BuildProbe>,
}

impl Drop for GuardSpan {
    fn drop(&mut self) {
        if let Some(window) = self.probe.window.lock().as_mut() {
            window.released_at = Some(Instant::now());
        }
        let mut state = self.probe.park_state.lock();
        state.1 = true;
        self.probe.park_cv.notify_all();
    }
}
