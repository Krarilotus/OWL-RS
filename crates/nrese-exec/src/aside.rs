//! Parallel tasks that hold parallel work of their own, one at a time on a thread.
//!
//! A pool thread that waits for a parallel loop takes on any other job of its pool meanwhile, on
//! top of what it was doing. Where the tasks of one loop each hold another (a query with a
//! parallel filter in each), many of them would stand unfinished on one thread. [`run`] keeps
//! them apart: a thread knows whether a task of the kind stands on it ([`Standing`]), and a task
//! that comes to it then is put aside for a later round. What stands beneath a task can't end
//! before it does, so it is asked once, where the task starts.
//!
//! **Tasks are put aside, whole runs are not.** A run that comes to a thread on which a task of
//! the kind stands, as a job of a pool that an embedding program starts it in, runs there, on top.
//!
//! **Each kind of work has a flag of its own.** The loop inside a task is another kind: under the
//! task's flag its parts would be put aside by the very thread they belong to.
//!
//! The list of results is not charged: a slot a task, small beside the work a caller cuts into
//! tasks, and a charge could refuse what the tasks themselves have room for.

use std::cell::Cell;
use std::thread::LocalKey;

use rayon::prelude::*;

/// Whether a task of one kind stands on this thread: a thread-local of the kind's owner, `false`
/// at first.
pub type Standing = LocalKey<Cell<bool>>;

/// A task on its thread. Dropped, on a panic too, the flag is as it was before.
struct Stands {
    flag: &'static Standing,
    before: bool,
}

impl Drop for Stands {
    fn drop(&mut self) {
        self.flag.set(self.before);
    }
}

/// `work` as a task of the kind `flag` tells, on this thread: while it stands, [`run`]'s tasks of
/// that kind are put aside here.
pub fn alone<R>(flag: &'static Standing, work: impl FnOnce() -> R) -> R {
    let before = flag.replace(true);
    let _stands = Stands { flag, before };
    work()
}

/// `task(i)` for every `i` below `count`, in parallel, its results in order. None starts on a
/// thread on which one of the kind `flag` tells stands, of this run or another: it is put aside,
/// and what was put aside runs in parallel again once the others are over. Where a round ends
/// none, the caller runs one itself, so that a run always ends. One task alone is the caller's.
///
/// `stopped` is asked before each round and each task, and stays true once it is: none is begun
/// then, but one that was asked for just before may still begin. The results are those of the
/// tasks that ran.
pub fn run<R: Send>(
    count: usize,
    flag: &'static Standing,
    stopped: impl Fn() -> bool + Sync,
    task: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    let one = |i: usize| (!stopped()).then(|| alone(flag, || task(i)));
    if count < 2 {
        return (0..count).filter_map(one).collect();
    }
    let mut slots: Vec<Option<R>> = std::iter::repeat_with(|| None).take(count).collect();
    let empty = |slots: &[Option<R>]| slots.iter().filter(|slot| slot.is_none()).count();
    loop {
        let left = empty(&slots);
        if left == 0 || stopped() {
            return slots.into_iter().flatten().collect();
        }
        (slots.par_iter_mut().enumerate())
            .filter(|(_, slot)| slot.is_none())
            .for_each(|(i, slot)| {
                if !flag.get() {
                    *slot = one(i);
                }
            });
        if empty(&slots) == left {
            let i = slots.iter().position(Option::is_none).expect("one is left");
            slots[i] = one(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    thread_local! {
        static KIND: Cell<bool> = const { Cell::new(false) };
        static TAKEN: Cell<bool> = const { Cell::new(false) };
        static DEPTH: Cell<usize> = const { Cell::new(0) };
    }

    fn pool(threads: usize) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("a pool")
    }

    /// Tasks that let their thread take on another job of the pool, as a wait does: how often
    /// each ran, and the most that stood on one thread.
    struct Tasks {
        ran: Vec<AtomicUsize>,
        most: AtomicUsize,
    }

    impl Tasks {
        fn new(count: usize) -> Self {
            Self {
                ran: std::iter::repeat_with(Default::default)
                    .take(count)
                    .collect(),
                most: AtomicUsize::new(0),
            }
        }

        fn task(&self, i: usize, meanwhile: impl Fn()) -> usize {
            self.ran[i].fetch_add(1, SeqCst);
            DEPTH.set(DEPTH.get() + 1);
            self.most.fetch_max(DEPTH.get(), SeqCst);
            meanwhile();
            DEPTH.set(DEPTH.get() - 1);
            i * 3
        }

        /// Each ran once, none on top of another, and `found` are their results in order.
        fn check(&self, found: &[usize]) {
            let count = self.ran.len();
            let ran: Vec<usize> = self.ran.iter().map(|ran| ran.load(SeqCst)).collect();
            assert_eq!(ran, vec![1; count]);
            assert_eq!(self.most.load(SeqCst), count.min(1), "on one thread");
            let expected: Vec<usize> = (0..count).map(|i| i * 3).collect();
            assert_eq!(found, expected);
        }
    }

    fn take_on() {
        rayon::yield_now();
    }

    /// Waits until `begun`, taking on what comes, for a bounded number of turns: where the other
    /// run fails before it begins, this one ends too.
    fn until(begun: impl Fn() -> bool) {
        for _ in 0..10_000 {
            if begun() {
                return;
            }
            take_on();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the other run doesn't begin");
    }

    /// Spec: every task runs once, the results keep the tasks' order, and none stands on top of
    /// another. In a pool of one thread the tasks of the second half are what the first task's
    /// thread takes on, each time.
    #[test]
    fn tasks_never_stand_on_each_other() {
        for threads in [1, 4] {
            for count in [0, 1, 2, 97] {
                let tasks = Tasks::new(count);
                let found = pool(threads)
                    .install(|| run(count, &KIND, || false, |i| tasks.task(i, take_on)));
                tasks.check(&found);
            }
        }
    }

    /// Spec: the same for two runs at once of one kind, their callers outside the pool: the
    /// first's task stands, taking on what comes, until the second run has begun.
    #[test]
    fn two_runs_keep_their_tasks_apart() {
        let (first, second) = (Tasks::new(64), Tasks::new(64));
        let begun = || second.ran.iter().any(|ran| ran.load(SeqCst) > 0);
        let (a, b) = std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                until(|| first.most.load(SeqCst) > 0);
                run(64, &KIND, || false, |i| second.task(i, take_on))
            });
            let a = run(64, &KIND, || false, |i| first.task(i, || until(begun)));
            (a, other.join().unwrap())
        });
        first.check(&a);
        second.check(&b);
    }

    /// Spec: a run that comes to a thread on which a task of the kind stands, as a job which the
    /// thread takes on, ends there and has all its results.
    #[test]
    fn a_run_that_comes_to_a_busy_thread_ends() {
        for count in [1, 2] {
            let found = std::sync::Mutex::new(None);
            pool(1).install(|| {
                rayon::scope(|scope| {
                    scope.spawn(|_| {
                        let results = run(count, &KIND, || false, |i| i * 3);
                        *found.lock().unwrap() = Some(results);
                    });
                    let came = alone(&KIND, || {
                        take_on();
                        found.lock().unwrap().is_some()
                    });
                    assert!(came, "the run came while the task stood");
                });
            });
            let expected: Vec<usize> = (0..count).map(|i| i * 3).collect();
            assert_eq!(found.into_inner().unwrap(), Some(expected));
        }
    }

    /// Spec: where a task of the kind stands on every thread of the pool, none is run there: the
    /// caller, outside it, runs them all, and the flags stay as they were.
    #[test]
    fn a_run_ends_where_every_thread_is_taken() {
        rayon::broadcast(|_| TAKEN.set(true));
        let here = std::thread::current().id();
        let on = run(5, &TAKEN, || false, |_| std::thread::current().id());
        assert_eq!(on, [here; 5]);
        assert!(!TAKEN.get());
        assert!(rayon::broadcast(|_| TAKEN.get()).into_iter().all(|set| set));
    }

    /// Spec: work alone on its thread counts as a task there: the run it waits for is another's.
    #[test]
    fn work_alone_holds_its_thread() {
        assert!(alone(&KIND, || KIND.get()));
        assert!(!KIND.get());
    }

    /// Spec: a panic in a task reaches the caller as it is and leaves no thread's flag set.
    #[test]
    fn a_panic_leaves_no_flag_set() {
        let pool = pool(2);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.install(|| {
                run(
                    8,
                    &KIND,
                    || false,
                    |i| assert!(i != 5, "the injected panic"),
                );
            });
        }));
        let panic = outcome.expect_err("the task's panic");
        assert_eq!(panic.downcast_ref(), Some(&"the injected panic"));
        assert!(pool.broadcast(|_| KIND.get()).into_iter().all(|set| !set));
    }

    /// Spec: once a run is stopped no task of it begins, in this round or a later one; before the
    /// first, none at all.
    #[test]
    fn a_stop_ends_a_run() {
        for (stop_at, count) in [(3, 8), (0, 8), (0, 1)] {
            let begun = AtomicUsize::new(0);
            let stopped = || begun.load(SeqCst) >= stop_at;
            let task = |_| begun.fetch_add(1, SeqCst);
            let found = pool(1).install(|| run(count, &KIND, stopped, task));
            assert_eq!((found.len(), begun.load(SeqCst)), (stop_at, stop_at));
        }
    }
}
