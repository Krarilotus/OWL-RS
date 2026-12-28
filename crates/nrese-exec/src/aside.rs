//! Parallel tasks that hold parallel work of their own, one at a time on a thread.
//!
//! A pool thread that waits for a parallel loop takes on any other job of its pool meanwhile, on
//! top of what it was doing. Where the tasks of one loop each hold another (a query with a
//! parallel filter in each), many of them would stand unfinished on one thread. [`run`] keeps
//! them apart: a thread knows whether a task of the kind stands on it ([`Standing`]), and a task
//! that comes to it then is put aside for a later round. What stands beneath a task can't end
//! before it does, so it is asked once, where the task starts.
//!
//! **Each kind of work has a flag of its own.** The loop inside a task is another kind: under the
//! task's flag its parts would be put aside by the very thread they belong to.

use std::cell::Cell;
use std::thread::LocalKey;

use rayon::prelude::*;

use crate::{Budget, BudgetExceeded, Reservation};

/// Whether a task of one kind stands on this thread: a thread-local of the kind's owner, `false`
/// at first.
pub type Standing = LocalKey<Cell<bool>>;

/// A task on its thread. Dropped, on a panic too, the flag is as it was before.
struct Stands {
    flag: &'static Standing,
    before: bool,
}

impl Stands {
    fn on(flag: &'static Standing) -> Self {
        let before = flag.replace(true);
        Self { flag, before }
    }
}

impl Drop for Stands {
    fn drop(&mut self) {
        self.flag.set(self.before);
    }
}

/// `task(i)` for every `i` below `count`, in parallel, its results in order. None starts on a
/// thread on which one of the kind `flag` tells stands, of this run or another: it is put aside,
/// and what was put aside runs in parallel again once the others are over. Where a round ends
/// none, the caller runs one itself, whatever stands on it, so that a run always ends. One task
/// alone is the caller's.
///
/// The results' slots are charged to `budget` before any task runs, however many are put aside:
/// a refusal never follows the schedule.
pub fn run<R: Send>(
    count: usize,
    flag: &'static Standing,
    budget: &Budget,
    task: impl Fn(usize) -> R + Sync,
) -> Result<Vec<R>, BudgetExceeded> {
    if count < 2 {
        let _stands = Stands::on(flag);
        return Ok((0..count).map(task).collect());
    }
    let mut held = Reservation::new(budget);
    held.charge(count.saturating_mul(size_of::<Option<R>>()))?;
    let mut slots: Vec<Option<R>> = std::iter::repeat_with(|| None).take(count).collect();
    let mut left = count;
    while left > 0 {
        (slots.par_iter_mut().enumerate())
            .filter(|(_, slot)| slot.is_none())
            .for_each(|(i, slot)| {
                if !flag.get() {
                    let _stands = Stands::on(flag);
                    *slot = Some(task(i));
                }
            });
        let now = slots.iter().filter(|slot| slot.is_none()).count();
        if now == left {
            let i = slots.iter().position(Option::is_none).expect("one is left");
            let _stands = Stands::on(flag);
            slots[i] = Some(task(i));
        }
        left = slots.iter().filter(|slot| slot.is_none()).count();
    }
    Ok(slots.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    thread_local! {
        static KIND: Cell<bool> = const { Cell::new(false) };
        static DEPTH: Cell<usize> = const { Cell::new(0) };
    }

    fn pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("a pool")
    }

    /// A task that lets its thread take on another job of the pool, as a wait does; the most of
    /// them that stood on one thread is kept in `most`.
    fn task(most: &AtomicUsize) -> impl Fn(usize) -> usize + Sync + '_ {
        |i| {
            DEPTH.set(DEPTH.get() + 1);
            most.fetch_max(DEPTH.get(), SeqCst);
            rayon::yield_now();
            DEPTH.set(DEPTH.get() - 1);
            i * 3
        }
    }

    /// Spec: every task runs once, the results keep the tasks' order, and none stands on top of
    /// another. In a pool of one thread the tasks of the second half are what the first task's
    /// thread takes on, each time.
    #[test]
    fn tasks_never_stand_on_each_other() {
        let unlimited = Budget::unlimited();
        for threads in [1, 4] {
            let pool = pool(threads);
            for count in [0, 1, 2, 97] {
                let most = AtomicUsize::new(0);
                let found = pool.install(|| run(count, &KIND, &unlimited, task(&most)));
                assert_eq!(
                    found.unwrap(),
                    (0..count).map(|i| i * 3).collect::<Vec<_>>()
                );
                assert_eq!(
                    most.load(SeqCst),
                    count.min(1),
                    "{threads} threads, {count}"
                );
            }
        }
    }

    /// Spec: the same for two runs at once of one kind, their callers outside the pool.
    #[test]
    fn two_runs_keep_their_tasks_apart() {
        let most = AtomicUsize::new(0);
        let one = || run(64, &KIND, &Budget::unlimited(), task(&most)).unwrap();
        let (a, b) = std::thread::scope(|scope| {
            let other = scope.spawn(one);
            (one(), other.join().unwrap())
        });
        assert_eq!(a, (0..64).map(|i| i * 3).collect::<Vec<_>>());
        assert_eq!(a, b);
        assert_eq!(most.load(SeqCst), 1);
    }

    /// Spec: a task that comes to a thread whose flag is set isn't run there; where every thread's
    /// is, the caller runs them all, one a round, and the flags stay as they were.
    #[test]
    fn a_run_ends_where_every_thread_is_taken() {
        let pool = pool(3);
        pool.broadcast(|_| KIND.set(true));
        let on = Mutex::new(Vec::new());
        let (caller, found) = pool.install(|| {
            let found = run(5, &KIND, &Budget::unlimited(), |i| {
                on.lock().unwrap().push(rayon::current_thread_index());
                std::thread::sleep(std::time::Duration::from_millis(5));
                i
            });
            (rayon::current_thread_index(), found.unwrap())
        });
        assert_eq!(found, [0, 1, 2, 3, 4]);
        assert_eq!(on.into_inner().unwrap(), [caller; 5]);
        assert!(pool.broadcast(|_| KIND.get()).into_iter().all(|set| set));
    }

    /// Spec: a panic in a task reaches the caller and leaves no thread's flag set.
    #[test]
    fn a_panic_leaves_no_flag_set() {
        let pool = pool(2);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.install(|| {
                run(8, &KIND, &Budget::unlimited(), |i| {
                    assert!(i != 5, "the injected panic");
                })
            })
        }));
        assert!(outcome.is_err());
        assert!(pool.broadcast(|_| KIND.get()).into_iter().all(|set| !set));
    }

    /// Spec: without room for the results' slots, no task runs and nothing stays charged.
    #[test]
    fn a_run_without_room_runs_nothing() {
        let budget = Budget::new(64);
        let ran = AtomicUsize::new(0);
        let refused = run(100, &KIND, &budget, |_| ran.fetch_add(1, SeqCst));
        assert!(refused.is_err());
        assert_eq!((ran.load(SeqCst), budget.used()), (0, 0));
    }
}
