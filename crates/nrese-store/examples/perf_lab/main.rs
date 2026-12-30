//! Perf lab: the in-process measurement loop for performance work (ROADMAP §3.1, PL).
//!
//! ```text
//! cargo run --release -p nrese-store --example perf_lab -- \
//!     [--store DIR] [--load FILE]... --queries DIR [--runs 5] [--warmup 1] [--batch 1 [--batch-queries A,B]] \
//!     [--timeout-s 120] [--only SUBSTRING] [--label NAME] [--json OUT] [--baseline JSON] \
//!     [--explain] [--qerror] [--format tsv|json|xml|csv] [--shapes FILE]
//!     [--shacl-report FILE] [--shacl-gate off|enforce [--gate-probe FILE] [--gate-passes FILE]]
//!     [--reason MODE]
//!     [--rules FILE.n3] [--reason-runs 1] [--results DIR] [--routes]
//!     [--commits FILE [--first-read]] [--then-commits FILE]... [--readers 0] [--clients N --duration-s 10] [--threads N]
//!     [--export FILE]
//!     [--canonicalize FILE]... [--prepare-vector-graph DIM:METRIC] [--read-graphs IRI,...]
//!     [--replication COMMITS:QUADS [--store DIR] [--replication-probe swap-one]]
//!     [--transaction FILE] [--disk-proof] [--killed | --reopened] [--held-views N,...] [--staggered-views VIEWS:ROWS]
//!     [--recovery-prepare COMMITS:QUADS] [--recovery COMMITS:QUADS --store DIR --load FILE]
//!     [--support-sets K|off] [--support-reader FILE [--support-commits FILE] [--support-updates FILE]]
//! cargo run --release -p nrese-store --example perf_lab -- generate KIND OUT [key=value]...
//! ```
//!
//! - **Data:** `--load` bulk-loads files (a statement it can't read ends the run, but for the
//!   `--quarantined N` or more that a file is known to have), into memory or, with `--store`, into an on-disk
//!   store. `--store` alone reopens a store loaded earlier, which skips the load on reruns.
//!   After a load (and its reasoning) the planner's statistics are prepared before the
//!   queries, as the server's load command does, timed apart (`statistics_ms`).
//! - **Queries:** every `*.rq` in `--queries`, in name order. Each runs `--warmup` times
//!   unmeasured, then `--runs` times measured; with `--batch K` each measured sample times K
//!   executions back to back and reports their mean, in nanoseconds (a query of a few
//!   microseconds, timed alone, is a few steps of the report's microsecond and its timer's
//!   overhead); `--batch-queries` limits it to the queries named (the short ones of a set
//!   that also has long ones). The result is serialised as the server
//!   would (TSV for SELECT, JSON for ASK, N-Triples for CONSTRUCT/DESCRIBE) into a
//!   counting sink, so evaluation, term decoding and serialisation are all included.
//! - **Report:** its settings (`settings`; with `--settings` them alone, no data read), rows,
//!   p50, min and max per query, peak memory (Linux), and a JSON file
//!   for `benches/baselines/`. `--baseline` adds the ratio against an earlier JSON report.
//!   `--shapes` loads a SHACL shapes file into the shapes graph and times validating the
//!   data against it (`--runs` times), before the queries; `--shacl-report FILE` writes
//!   the last validation's report there as N-Triples (after the timing).
//!   `--format` serialises SELECT results in another format than TSV (JSON is what most
//!   clients ask for).
//!   `--reason` materialises a ruleset (`owl2-rl`, `rdfs`, ...) after the load, timed, and
//!   the queries read the materialised data (the default read model).
//!   `--results` writes each query's serialised answer to `DIR/<query>.out` (once, after
//!   the measurement), to compare answers with another engine's.
//!   `--explain` prints each query's plan after its measurement: every operator with its
//!   estimated and actual rows and its time (inputs included), where the time goes when a
//!   profiler isn't at hand.
//!   `--routes` records the operators each query ran with (from EXPLAIN) in the JSON
//!   report, for the fast suite's route checks; a query with one row also records its
//!   first value there (`value`), the answer of a count.
//!   `--faults` prints, per query, the first execution's time and page faults beside the
//!   later executions' mean faults (the first execution after opening a mapped store, P6),
//!   and the working set after opening; the report gets `first_faults` and `faults`.
//!   `--read-graphs IRI,...` runs every query as a reader restricted to those named graphs
//!   (graph-level access control: not the default graph, not the inferred statements), the
//!   values and routes the report records included.
//!   `NRESE_MAX_QUERY_MEMORY_BYTES` and `NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES` (bytes; unset or
//!   0: none, the lab's default) give each query of the query set a memory limit within a
//!   limit for all queries, as the server's request limit and pool do: the envelope a request
//!   has there. The support reader's tally builds its own request, without the limit.
//!   `--qerror` measures the planner's estimates: every operator with an estimate, over
//!   every query, gets its q-error, `max(estimate, rows) / min(estimate, rows)` (both at
//!   least 1; Moerkotte et al., VLDB 2009), summarised per operator (median, p90, max, the
//!   share within 2×) and in the JSON report.
//!
//! - **The fast suite's measurements** (`benches/fast`): `--reason` takes every reasoning
//!   mode (`rdfs`, `rdfs-full`, `rdfs-plus`, `owl-horst`, `owl2-ql`, `owl2-rl`, `custom`)
//!   and `--rules` adds Notation3 user rules; `--reason-runs N` rematerialises N times (rounds
//!   and phases in the report). `--commits FILE` applies one SPARQL update per line as a
//!   commit through the mutation pipeline, which maintains the closure, with `--readers N`
//!   threads running the query set meanwhile; after the commits the closure is computed
//!   afresh and must have the same size. A commit that is refused ends them, its time apart
//!   (`refused_ms`). With `--first-read` the thread that commits runs one query of the set right
//!   after each commit, then the same once more, timed apart (`first_reads`): what a reader
//!   waits for the new revision.
//!   `--then-commits FILE` (repeatable) measures the query set again on a store that took
//!   commits: after the measurement above, FILE's updates are applied, one commit per line, and
//!   every query measured as `NAME@STEM` (FILE's stem); a second file goes on from there. The
//!   report's `states` tell what each measurement ran on (`modes::State`). `--after-only` leaves
//!   out the first measurement, on the loaded store.
//!   `--disk-proof`, with `--commits`, proves what they did with the disk, on a store on disk or in
//!   memory, and times the disk's own part between and after them (the report's `disk`, `disk.rs`).
//!   `--killed`, with `--store`, `--load` and `--commits`, does that in a child of this program and kills
//!   it; `--reopened`, with `--store`, opens what it left, times the open and the queries after it, and
//!   proves that the log was replayed (the report's `reopen`, `crash.rs`).
//!   `--transaction FILE` asks the queries again inside a transaction that holds FILE's updates
//!   and is never committed (the report's `transaction`, `pending.rs`).
//!   `--cache-bytes N` gives the store a result cache (0, the lab's default: none; `default`: the
//!   one a store has that sets none). `--cache-hits` reports what it answered in each query's
//!   measured runs (`cache_hits`). The reading walks the whole cache just before them, outside
//!   the time but not without effect on it, so only a case that needs it asks. `--empty-cache`
//!   empties it before each execution, inside the time: every one computes its answer and keeps it;
//!   each query's `cache_entries` is what the last one left in it.
//!   `--shacl-gate off|enforce` sets the store's SHACL commit gate for `--commits` (shapes from
//!   `--shapes`), and the report's `gate` proves what it did (`modes::gate`): the commits it
//!   checked; whether it then refused `--gate-probe FILE`, one update that violates a shape, and
//!   let `--gate-passes FILE` through, one that did until the commits changed the shapes; and
//!   whether a validation of the whole store found the same before and after the commits.
//!   `--clients N` runs the query set on N threads for `--duration-s`. `--threads N` sizes the thread pool (1: single-threaded). `--export`
//!   writes the store's statements, inferred ones included, as N-Triples (the closure the
//!   stores without reasoning load). `--canonicalize` canonicalises blank nodes.
//!   `--parse-turtle FILE` parses a Turtle file `--runs` times on one thread, nothing stored
//!   (the Turtle parser alone); `--read FILE` reads a file of any format as a bulk load reads
//!   Binary RDF or RDF/XML; `--split-turtle FILE:PARTS` cuts a Turtle file into up to PARTS chunks
//!   as bulk load does, nothing parsed (the skim alone). The file comes first: the native
//!   bench runtime maps a container path only at the start of a word.
//!   `--prepare-vector-graph 64:cosine` synchronously prepares that vector space before
//!   query timing, recording its preparation phase and checking full graph coverage.
//!   `--replication COMMITS:QUADS` times read replicas' log shipping: COMMITS commits of
//!   QUADS statements on a durable primary, then per run a fresh follower catching up from
//!   its image through the feed (`log_since`) and the apply (`apply_log`), timed apart, with
//!   the catch-up's peak memory (`modes::replication`; under `--store DIR` when given).
//!   `--held-views 0,1,8` times what holding views costs, per count of views held: snapshot
//!   acquisition, commits, reads, private reads in a transaction and their rollback, and the
//!   live bytes the views retain; `--staggered-views 8:100000` holds 8 views, one after each of
//!   8 commits replacing 100,000 statements (`views.rs`). `--recovery-prepare` (a case's setup,
//!   after `--load`) and `--recovery` time an image restore through the retained log, the
//!   restored store's open and first query, an image, and a follower's catch-up
//!   (`recovery.rs`); `--recovery` loads nothing: its `--load` files are the source's fixture,
//!   read for the expected contents. `NRESE_WAL_ARCHIVE=true`
//!   keeps the log a checkpoint covers, as the server's setting does.
//!   `--support-sets K` caps the support graph sets per statement (`off`: none), and
//!   `--support-reader FILE` times a reader of the default graph and FILE's named graphs with
//!   `inferred = "supported"`: its first read, then `--support-commits` each followed by a
//!   read, then `--support-updates` each read pending and applied by that reader
//!   (`support.rs`); the queries run as that reader.
//!   `generate` writes the suite's data (`generate.rs`). A failure still writes the report, with
//!   its `error`.
//!
//! This is the loop every Phase 2–5 work package is measured with before the Docker
//! scorecard confirms it against other systems. It runs anywhere the data is; the fast
//! suite (`benches/fast/fast.py`) runs it per case, in Docker or as a capped host process.
#![allow(clippy::disallowed_methods)] // a measuring tool's own query texts

use std::collections::BTreeMap;
use std::io::Write;
mod crash;
mod disk;
mod generate;
mod modes;
mod pending;
mod published;
mod recovery;
mod support;
#[allow(dead_code)]
mod support_family;
mod views;

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nrese_reasoner::{ReasonerConfig, ReasonerService, ReasoningMode, UserRules};
use nrese_store::{
    BulkLoadRequest, CancellationToken, GateSeverity, GraphTarget, MutationPipeline, PreparedQuery,
    QueryResultKind, ShaclGate, ShaclValidationRequest, SolutionsResultFormat, SparqlQueryRequest,
    StoreConfig, StoreService,
};

/// mimalloc, as in the server; `RUSTFLAGS="--cfg system_alloc"` measures the system allocator.
/// With `--count-allocations` it also counts allocations and their bytes, per phase.
#[cfg(not(any(system_alloc, alloc_profile)))]
#[global_allocator]
static GLOBAL: Counting = Counting;

/// `RUSTFLAGS="--cfg alloc_profile"`: mimalloc with every allocation counted, and a heap
/// profile of `--reason` by phase (the bytes requested, not what the system commits; the
/// counting slows parallel work, so time is measured without it).
#[cfg(alloc_profile)]
#[global_allocator]
static GLOBAL: nrese_exec::heap::Counting<mimalloc::MiMalloc> =
    nrese_exec::heap::Counting(mimalloc::MiMalloc);

/// Whether allocations are counted (`--count-allocations`), and the counts: allocations and
/// the bytes they requested in all (cumulative, never lowered by a free). Whether live bytes
/// are counted (`--count-live`): the bytes requested and not yet freed (`LIVE`, from when
/// counting began: frees of earlier allocations can take it below zero) with its high-water
/// mark (`PEAK_LIVE`, reset to `LIVE` when a phase starts: the peak live requested bytes of
/// that phase). Live counting has its own switch because every allocation and free then adds
/// to one count all threads share: a 10 M-statement load with 16 threads took 2.7 times as
/// long as uncounted, where calls and bytes alone (what base's perf lab counts) cost 1.2 times.
/// A case timed against a baseline counts calls and bytes only, as the baseline does.
static COUNT_ALLOCATIONS: AtomicBool = AtomicBool::new(false);
static COUNT_LIVE: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicI64 = AtomicI64::new(0);
static PEAK_LIVE: AtomicI64 = AtomicI64::new(0);
static LIVE_PEAK_RUN: AtomicI64 = AtomicI64::new(0);

thread_local! {
    /// The live bytes this thread's own allocations and frees changed while `bytes_freed_by`
    /// measures on it (`None` otherwise). Constant and without a destructor: the allocator
    /// reads it without allocating, even while the thread ends.
    static HERE: Cell<Option<i64>> = const { Cell::new(None) };
}

/// mimalloc, counting allocations when asked (one relaxed load when not).
#[cfg(not(any(system_alloc, alloc_profile)))]
struct Counting;

#[cfg(not(any(system_alloc, alloc_profile)))]
impl Counting {
    fn count(bytes: usize) {
        if COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }

    /// `delta` live bytes more (a successful allocation's size, a free's negated, a successful
    /// reallocation's difference); the high-water mark follows, without allocating.
    fn live(delta: i64) {
        if COUNT_LIVE.load(Ordering::Relaxed) {
            let now = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
            raise(&PEAK_LIVE, now);
            raise(&LIVE_PEAK_RUN, now);
            let _ = HERE.try_with(|here| {
                if let Some(bytes) = here.get() {
                    here.set(Some(bytes + delta));
                }
            });
        }
    }
}

/// Raises the high-water mark `peak` to `now` when `now` is a new high, and writes only then.
/// The peak is exact as before: it only falls when a phase starts (`Phase::start`), so a read
/// at or above `now` means `fetch_max` would change nothing (a call racing that reset could
/// land on either side of it, with or without the read). Every thread writing both peaks on
/// every allocation and free was two of the three shared writes per call: a 10 M-statement
/// load with 16 threads took 3.3 times as long counted as not, where counting calls and bytes
/// alone (what base's perf lab counts) costs about a tenth.
#[cfg(not(any(system_alloc, alloc_profile)))]
fn raise(peak: &AtomicI64, now: i64) {
    if now > peak.load(Ordering::Relaxed) {
        peak.fetch_max(now, Ordering::Relaxed);
    }
}

// SAFETY: every call is passed on to mimalloc unchanged; counting has no other effect.
#[cfg(not(any(system_alloc, alloc_profile)))]
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::count(layout.size());
        // SAFETY: the caller's contract for `alloc` is mimalloc's.
        let ptr = unsafe { mimalloc::MiMalloc.alloc(layout) };
        if !ptr.is_null() {
            Self::live(layout.size() as i64);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        Self::count(layout.size());
        // SAFETY: as for `alloc`.
        let ptr = unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) };
        if !ptr.is_null() {
            Self::live(layout.size() as i64);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        Self::live(-(layout.size() as i64));
        // SAFETY: `ptr` came from mimalloc with `layout`, as the caller guarantees.
        unsafe { mimalloc::MiMalloc.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        Self::count(new_size);
        // SAFETY: as for `dealloc`, and `new_size` is the caller's.
        let moved = unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) };
        // A failed reallocation leaves the old block in place: nothing changes.
        if !moved.is_null() {
            Self::live(new_size as i64 - layout.size() as i64);
        }
        moved
    }
}

/// Allocations and bytes counted so far.
fn allocations() -> (u64, u64) {
    (
        ALLOCATIONS.load(Ordering::Relaxed),
        ALLOCATED_BYTES.load(Ordering::Relaxed),
    )
}

/// The live requested bytes `f` frees on the calling thread (negative: allocates more than it
/// frees), counted at the allocator for this thread's own allocations and frees while `f`
/// runs: other threads' count nothing, whatever they do meanwhile. What `f` lets go of that
/// another thread still holds, and frees later there, isn't counted: a lower bound of what
/// `f` releases. One measurement at a time in the process (live counting is switched on for
/// it). `None` under another allocator (`system_alloc`, `alloc_profile`): nothing is counted
/// there.
pub(crate) fn bytes_freed_by(f: impl FnOnce()) -> Option<i64> {
    if cfg!(any(system_alloc, alloc_profile)) {
        f();
        return None;
    }
    let counting = COUNT_LIVE.swap(true, Ordering::SeqCst);
    HERE.set(Some(0));
    f();
    let changed = HERE.replace(None).unwrap_or(0);
    COUNT_LIVE.store(counting, Ordering::SeqCst);
    Some(-changed)
}

/// `bytes_freed_by`'s scope: exactly the calling thread's frees, never another thread's.
#[cfg(all(test, not(any(system_alloc, alloc_profile))))]
mod freed_tests {
    use std::hint::black_box;
    use std::sync::{Arc, Barrier, Mutex};

    /// One measurement at a time: `bytes_freed_by` switches counting for the process.
    static ONE: Mutex<()> = Mutex::new(());

    #[test]
    fn a_drop_counts_exactly_the_bytes_it_frees() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        // black_box: an allocation nothing reads may be elided, and then nothing is counted.
        let block = black_box(vec![7u8; 1 << 20]);
        assert_eq!(super::bytes_freed_by(|| drop(block)), Some(1 << 20));
    }

    #[test]
    fn another_thread_s_allocations_and_frees_during_the_span_count_nothing() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let barrier = || Arc::new(Barrier::new(2));
        let (ready, go, done) = (barrier(), barrier(), barrier());
        let (other_ready, other_go, other_done) =
            (Arc::clone(&ready), Arc::clone(&go), Arc::clone(&done));
        let other = std::thread::spawn(move || {
            // Made before the span opens (`ready`), freed within it.
            let earlier = black_box(vec![1u8; 1 << 20]);
            other_ready.wait();
            other_go.wait();
            // Within the span: a free of an earlier allocation, and an allocation kept past it.
            drop(black_box(earlier));
            let kept = black_box(vec![2u8; 3 << 20]);
            other_done.wait();
            kept
        });
        let mine = black_box(vec![3u8; 4096]);
        ready.wait();
        let freed = super::bytes_freed_by(|| {
            go.wait();
            done.wait();
            drop(mine);
        });
        drop(other.join().expect("the other thread"));
        assert_eq!(freed, Some(4096));
    }

    /// Spec: the tests of one process share the two switches, and some call `run`. A run without
    /// the options leaves a count that is on, or a measurement beside it would read nothing.
    #[test]
    fn a_run_leaves_a_count_that_is_on() {
        use std::sync::atomic::Ordering;
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("nrese-switches-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory");
        std::fs::write(dir.join("q.rq"), "SELECT (7 AS ?n) {}").expect("written");
        let raw = vec!["--queries".to_owned(), dir.display().to_string()];
        let args = super::parse_args(raw).expect("arguments");
        let switches = [&super::COUNT_ALLOCATIONS, &super::COUNT_LIVE];
        let before = switches.map(|switch| switch.swap(true, Ordering::SeqCst));
        let ended = super::run(&args, &mut super::Report::default()).map_err(|e| e.to_string());
        let on = switches.map(|switch| switch.load(Ordering::SeqCst));
        for (switch, was) in switches.into_iter().zip(before) {
            switch.store(was, Ordering::SeqCst);
        }
        std::fs::remove_dir_all(&dir).expect("removed");
        assert_eq!((ended, on), (Ok(()), [true, true]));
    }

    /// `--count-allocations` alone counts calls and bytes, as base's perf lab does: the live
    /// count (and so its peaks) stays where it was, however much is held. (Holding `ONE`: no
    /// `bytes_freed_by` switches live counting on meanwhile.)
    #[test]
    fn counting_allocations_alone_leaves_the_live_count_alone() {
        use std::sync::atomic::Ordering;
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let (counting, live) = (
            super::COUNT_ALLOCATIONS.swap(true, Ordering::SeqCst),
            super::COUNT_LIVE.swap(false, Ordering::SeqCst),
        );
        let (before, calls) = (super::LIVE.load(Ordering::Relaxed), super::allocations().0);
        let held = black_box(vec![5u8; 1 << 20]);
        let (after, counted) = (super::LIVE.load(Ordering::Relaxed), super::allocations().0);
        drop(held);
        super::COUNT_ALLOCATIONS.store(counting, Ordering::SeqCst);
        super::COUNT_LIVE.store(live, Ordering::SeqCst);
        assert_eq!(after - before, 0, "live bytes counted without --count-live");
        assert!(counted > calls, "the allocation was not counted");
    }

    /// A phase's JSON under each switch: `--count-allocations` alone gives its allocations and
    /// no live peak; with `--count-live` also the live peak. (Which fields, not their values:
    /// other test threads allocate meanwhile; the peak's arithmetic is `peak_tests`'.)
    #[test]
    fn a_phase_gives_its_live_peak_only_when_live_bytes_are_counted() {
        use std::sync::atomic::Ordering;
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let (counting, live) = (
            super::COUNT_ALLOCATIONS.swap(true, Ordering::SeqCst),
            super::COUNT_LIVE.load(Ordering::SeqCst),
        );
        let phase_with = |count_live: bool| {
            super::COUNT_LIVE.store(count_live, Ordering::SeqCst);
            let phase = super::Phase::start();
            let held = black_box(vec![6u8; 1 << 20]);
            let json = phase.json();
            drop(held);
            serde_json::from_str::<serde_json::Value>(&json).expect("a JSON object")
        };
        let (alone, both) = (phase_with(false), phase_with(true));
        super::COUNT_ALLOCATIONS.store(counting, Ordering::SeqCst);
        super::COUNT_LIVE.store(live, Ordering::SeqCst);
        let field = |json: &serde_json::Value| json.get("peak_live_requested_bytes").cloned();
        assert_eq!(field(&alone), None, "a live peak without --count-live");
        assert!(
            field(&both).is_some_and(|peak| peak.is_i64()),
            "no live peak with --count-live"
        );
        assert!(
            alone["allocations"].as_u64() >= Some(1),
            "the phase's allocations"
        );
    }
}

/// `raise`: the high-water mark of the live counts it is given, though it writes only on a
/// new high. (A local mark: the process's own counts move with every test thread.)
#[cfg(all(test, not(any(system_alloc, alloc_profile))))]
mod peak_tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    #[test]
    fn the_peak_is_the_most_held_at_once_and_what_falls_after_it_does_not_lower_it() {
        let peak = AtomicI64::new(0);
        // Live bytes after each call: 1 MiB and 2 MiB held at once, both freed, then 512 KiB.
        for now in [1 << 20, 3 << 20, 2 << 20, 0, 1 << 19] {
            super::raise(&peak, now);
        }
        assert_eq!(peak.load(Ordering::Relaxed), 3 << 20, "the peak");
    }
}

/// The memory a phase used: its peak (Linux: the resident set's, in a window started with
/// the phase; Windows: none, its peak can't be reset) and, when counted, its allocations, the
/// bytes they requested in all, and its peak live requested bytes.
struct Phase {
    allocations: (u64, u64),
}

impl Phase {
    fn start() -> Self {
        nrese_exec::memory::start_peak_window();
        PEAK_LIVE.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
        Self {
            allocations: allocations(),
        }
    }

    /// `{"peak_mib": .., "allocations": .., "requested_mib": .., "peak_live_requested_bytes": ..}`
    /// since `start` (the counts with `--count-allocations`, the live peak with `--count-live`).
    fn json(&self) -> String {
        let (count, bytes) = allocations();
        let peak = nrese_exec::memory::window_peak_bytes()
            .map_or("null".to_owned(), |peak| (peak / 1048576).to_string());
        let live = if COUNT_LIVE.load(Ordering::Relaxed) {
            let peak_live = PEAK_LIVE.load(Ordering::Relaxed).max(0);
            format!(", \"peak_live_requested_bytes\": {peak_live}")
        } else {
            String::new()
        };
        if COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
            format!(
                "{{\"peak_mib\": {peak}, \"allocations\": {}, \"requested_mib\": {}{live}}}",
                count - self.allocations.0,
                (bytes - self.allocations.1) / 1048576,
            )
        } else {
            format!("{{\"peak_mib\": {peak}}}")
        }
    }
}

struct Args {
    store: Option<PathBuf>,
    load: Vec<PathBuf>,
    queries: PathBuf,
    runs: usize,
    warmup: usize,
    batch: usize,
    batch_queries: Option<Vec<String>>,
    timeout: Duration,
    only: Option<String>,
    label: String,
    json: Option<PathBuf>,
    baseline: Option<PathBuf>,
    explain: bool,
    /// Report the settings and stop before any data is read.
    settings: bool,
    faults: bool,
    qerror: bool,
    format: SolutionsResultFormat,
    shapes: Option<PathBuf>,
    shacl_report: Option<PathBuf>,
    shacl_gate: Option<ShaclGate>,
    gate_probe: Option<PathBuf>,
    gate_passes: Option<PathBuf>,
    reason: Option<ReasoningMode>,
    rules: Option<PathBuf>,
    reason_runs: usize,
    results: Option<PathBuf>,
    routes: bool,
    commits: Option<PathBuf>,
    first_read: bool,
    then_commits: Vec<PathBuf>,
    after_only: bool,
    disk_proof: bool,
    killed: bool,
    to_be_killed: bool,
    reopened: bool,
    transaction: Option<PathBuf>,
    readers: usize,
    clients: Vec<usize>,
    cache_bytes: usize,
    cache_hits: bool,
    empty_cache: bool,
    quarantined: u64,
    /// A durable store's automatic checkpoint threshold, in WAL bytes (unset: the default).
    checkpoint_after_wal_bytes: Option<u64>,
    duration: Duration,
    threads: Option<usize>,
    export: Option<PathBuf>,
    canonicalize: Vec<PathBuf>,
    count_allocations: bool,
    count_live: bool,
    parse_only: bool,
    kernel: Option<String>,
    parse_turtle: Option<PathBuf>,
    read: Option<PathBuf>,
    split_turtle: Option<(usize, PathBuf)>,
    replication: Option<String>,
    replication_probe: bool,
    held_views: Vec<usize>,
    staggered_views: Option<String>,
    recovery_prepare: Option<String>,
    recovery: Option<String>,
    upload: Option<PathBuf>,
    upload_format: Option<nrese_store::GraphResultFormat>,
    upload_as: modes::UploadRoute,
    classify: bool,
    prepare_vector_graph: Option<(usize, nrese_engine::vector::Metric)>,
    read_graphs: Vec<String>,
    support_sets: Option<usize>,
    support_reader: Option<Arc<nrese_sparql::GraphAccess>>,
    support_commits: Option<PathBuf>,
    support_updates: Option<PathBuf>,
}

fn parse_args(raw: Vec<String>) -> Result<Args, String> {
    let mut args = Args {
        store: None,
        load: Vec::new(),
        queries: PathBuf::new(),
        runs: 5,
        warmup: 1,
        batch: 1,
        batch_queries: None,
        timeout: Duration::from_secs(120),
        only: None,
        label: "nrese".into(),
        json: None,
        baseline: None,
        explain: false,
        settings: false,
        faults: false,
        qerror: false,
        format: SolutionsResultFormat::Tsv,
        shapes: None,
        shacl_report: None,
        shacl_gate: None,
        gate_probe: None,
        gate_passes: None,
        reason: None,
        rules: None,
        reason_runs: 1,
        results: None,
        routes: false,
        commits: None,
        first_read: false,
        then_commits: Vec::new(),
        after_only: false,
        disk_proof: false,
        killed: false,
        to_be_killed: false,
        reopened: false,
        transaction: None,
        readers: 0,
        clients: Vec::new(),
        cache_bytes: 0,
        cache_hits: false,
        empty_cache: false,
        quarantined: 0,
        checkpoint_after_wal_bytes: None,
        duration: Duration::from_secs(10),
        threads: None,
        export: None,
        canonicalize: Vec::new(),
        count_allocations: false,
        count_live: false,
        parse_only: false,
        kernel: None,
        parse_turtle: None,
        read: None,
        split_turtle: None,
        replication: None,
        replication_probe: false,
        held_views: Vec::new(),
        staggered_views: None,
        recovery_prepare: None,
        recovery: None,
        upload: None,
        upload_format: None,
        upload_as: modes::UploadRoute::GraphStore,
        classify: false,
        prepare_vector_graph: None,
        read_graphs: Vec::new(),
        support_sets: None,
        support_reader: None,
        support_commits: None,
        support_updates: None,
    };
    let mut it = raw.into_iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--store" => args.store = Some(value()?.into()),
            "--load" => args.load.push(value()?.into()),
            "--queries" => args.queries = value()?.into(),
            "--runs" => args.runs = value()?.parse().map_err(|e| format!("--runs: {e}"))?,
            "--warmup" => args.warmup = value()?.parse().map_err(|e| format!("--warmup: {e}"))?,
            "--batch" => args.batch = value()?.parse().map_err(|e| format!("--batch: {e}"))?,
            "--batch-queries" => {
                args.batch_queries = Some(value()?.split(',').map(str::to_owned).collect())
            }
            "--timeout-s" => {
                args.timeout =
                    Duration::from_secs(value()?.parse().map_err(|e| format!("--timeout-s: {e}"))?)
            }
            "--only" => args.only = Some(value()?),
            "--label" => args.label = value()?,
            "--json" => args.json = Some(value()?.into()),
            "--baseline" => args.baseline = Some(value()?.into()),
            "--explain" => args.explain = true,
            "--settings" => args.settings = true,
            "--faults" => args.faults = true,
            "--results" => args.results = Some(value()?.into()),
            "--qerror" => args.qerror = true,
            "--shapes" => args.shapes = Some(value()?.into()),
            "--shacl-report" => args.shacl_report = Some(value()?.into()),
            "--shacl-gate" => {
                args.shacl_gate = Some(match value()?.as_str() {
                    "off" => ShaclGate::Off,
                    "enforce" => ShaclGate::Enforce(GateSeverity::Violation),
                    other => return Err(format!("--shacl-gate off|enforce, not {other}")),
                })
            }
            "--gate-probe" => args.gate_probe = Some(value()?.into()),
            "--gate-passes" => args.gate_passes = Some(value()?.into()),
            "--reason" => {
                let name = value()?;
                args.reason = Some(
                    ReasoningMode::from_name(&name)
                        .ok_or(format!("--reason: unknown mode {name}"))?,
                );
            }
            "--rules" => args.rules = Some(value()?.into()),
            "--reason-runs" => {
                args.reason_runs = value()?
                    .parse()
                    .map_err(|e| format!("--reason-runs: {e}"))?
            }
            "--routes" => args.routes = true,
            "--commits" => args.commits = Some(value()?.into()),
            "--first-read" => args.first_read = true,
            "--then-commits" => args.then_commits.push(value()?.into()),
            "--after-only" => args.after_only = true,
            "--disk-proof" => args.disk_proof = true,
            crash::KILLED => args.killed = true,
            crash::TO_BE_KILLED => args.to_be_killed = true,
            "--reopened" => args.reopened = true,
            "--transaction" => args.transaction = Some(value()?.into()),
            "--readers" => {
                args.readers = value()?.parse().map_err(|e| format!("--readers: {e}"))?
            }
            "--cache-bytes" => {
                args.cache_bytes = match value()?.as_str() {
                    "default" => nrese_store::DEFAULT_QUERY_CACHE_BYTES,
                    bytes => bytes.parse().map_err(|e| format!("--cache-bytes: {e}"))?,
                }
            }
            "--cache-hits" => args.cache_hits = true,
            "--empty-cache" => args.empty_cache = true,
            "--quarantined" => {
                args.quarantined = value()?
                    .parse()
                    .map_err(|e| format!("--quarantined: {e}"))?;
            }
            "--checkpoint-after-wal-bytes" => {
                args.checkpoint_after_wal_bytes = Some(
                    value()?
                        .parse()
                        .map_err(|e| format!("--checkpoint-after-wal-bytes: {e}"))?,
                )
            }
            "--clients" => {
                args.clients = value()?
                    .split(',')
                    .map(str::parse)
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("--clients: {e}"))?
            }
            "--duration-s" => {
                args.duration = Duration::from_secs_f64(
                    value()?.parse().map_err(|e| format!("--duration-s: {e}"))?,
                )
            }
            "--threads" => {
                args.threads = Some(value()?.parse().map_err(|e| format!("--threads: {e}"))?)
            }
            "--export" => args.export = Some(value()?.into()),
            "--canonicalize" => args.canonicalize.push(value()?.into()),
            "--count-allocations" => args.count_allocations = true,
            "--count-live" => (args.count_allocations, args.count_live) = (true, true),
            "--parse-only" => args.parse_only = true,
            "--kernel" => args.kernel = Some(value()?),
            "--parse-turtle" => args.parse_turtle = Some(value()?.into()),
            "--read" => args.read = Some(value()?.into()),
            "--split-turtle" => {
                let spec = value()?;
                let (file, parts) = spec
                    .rsplit_once(':')
                    .ok_or("--split-turtle takes FILE:PARTS")?;
                let parts = parts
                    .parse()
                    .map_err(|e| format!("--split-turtle parts: {e}"))?;
                args.split_turtle = Some((parts, file.into()));
            }
            "--replication" => args.replication = Some(value()?),
            "--replication-probe" => match value()?.as_str() {
                "swap-one" => args.replication_probe = true,
                other => return Err(format!("--replication-probe swap-one, not {other}")),
            },
            "--held-views" => {
                args.held_views = value()?
                    .split(',')
                    .map(str::parse)
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("--held-views: {e}"))?
            }
            "--staggered-views" => args.staggered_views = Some(value()?),
            "--recovery-prepare" => args.recovery_prepare = Some(value()?),
            "--recovery" => args.recovery = Some(value()?),
            "--upload" => args.upload = Some(value()?.into()),
            "--upload-format" => {
                args.upload_format = Some(match value()?.as_str() {
                    "ntriples" => nrese_store::GraphResultFormat::NTriples,
                    "turtle" => nrese_store::GraphResultFormat::Turtle,
                    other => return Err(format!("--upload-format ntriples|turtle, not {other}")),
                })
            }
            "--upload-as" => {
                args.upload_as = match value()?.as_str() {
                    "graph-store" => modes::UploadRoute::GraphStore,
                    "statements" => modes::UploadRoute::Statements,
                    "delete" => modes::UploadRoute::Delete,
                    other => {
                        return Err(format!(
                            "--upload-as graph-store|statements|delete, not {other}"
                        ));
                    }
                }
            }
            "--classify" => args.classify = true,
            "--read-graphs" => args.read_graphs = value()?.split(',').map(str::to_owned).collect(),
            "--support-sets" => {
                args.support_sets = Some(match value()?.as_str() {
                    "off" => usize::MAX,
                    cap => cap.parse().map_err(|e| format!("--support-sets: {e}"))?,
                })
            }
            "--support-reader" => {
                args.support_reader = Some(support::reader(std::path::Path::new(&value()?))?)
            }
            "--support-commits" => args.support_commits = Some(value()?.into()),
            "--support-updates" => args.support_updates = Some(value()?.into()),
            "--prepare-vector-graph" => {
                let input = value()?;
                let (dimension, metric) = input
                    .split_once(':')
                    .ok_or("--prepare-vector-graph needs DIM:METRIC")?;
                let dimension = dimension
                    .parse::<usize>()
                    .map_err(|e| format!("--prepare-vector-graph dimension: {e}"))?;
                if dimension == 0 {
                    return Err("--prepare-vector-graph dimension must be positive".into());
                }
                let metric = nrese_engine::vector::Metric::from_name(metric)
                    .ok_or("--prepare-vector-graph metric must be cosine, dot or l2")?;
                args.prepare_vector_graph = Some((dimension, metric));
            }
            "--format" => {
                args.format = match value()?.as_str() {
                    "tsv" => SolutionsResultFormat::Tsv,
                    "json" => SolutionsResultFormat::Json,
                    "xml" => SolutionsResultFormat::Xml,
                    "csv" => SolutionsResultFormat::Csv,
                    other => return Err(format!("--format: unknown format {other}")),
                }
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.runs == 0 || args.reason_runs == 0 || args.batch == 0 {
        return Err("--runs, --reason-runs and --batch must be > 0".into());
    }
    if args.after_only && args.then_commits.is_empty() {
        return Err("--after-only needs --then-commits".into());
    }
    if args.disk_proof && args.commits.is_none() {
        return Err("--disk-proof needs --commits".into());
    }
    if (args.killed || args.to_be_killed) && (args.store.is_none() || args.commits.is_none()) {
        return Err("--killed needs --store and --commits".into());
    }
    if args.reopened && (args.store.is_none() || !args.load.is_empty() || args.commits.is_some()) {
        return Err("--reopened needs --store, and neither loads nor commits".into());
    }
    Ok(args)
}

/// Counts bytes and lines written, discarding the data.
#[derive(Default)]
pub(crate) struct CountingSink {
    bytes: u64,
    lines: u64,
}

impl Write for CountingSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes += buf.len() as u64;
        self.lines += buf.iter().filter(|&&b| b == b'\n').count() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Measured {
    rows: u64,
    times: Vec<Duration>,
    /// The query's first execution in this process (the warm-up, or the first measured run).
    first: Option<Duration>,
    error: Option<String>,
    /// Page faults of the first execution, and the later executions' mean.
    first_faults: Option<u64>,
    faults: Option<u64>,
    /// What the result cache answered in the measured runs (`--cache-hits`).
    cache_hits: Option<u64>,
    /// What the last execution left in the cache that was emptied before it (`--empty-cache`).
    cache_entries: Option<usize>,
}

/// Runs the query `executions` times back to back under one timeout: the rows of an execution
/// and the mean time of one (`--batch`; 1 times a single execution).
fn run_once(
    store: &StoreService,
    prepared: &PreparedQuery,
    args: &Args,
    executions: usize,
) -> Result<(u64, Duration), String> {
    let timeout = args.timeout;
    let token = CancellationToken::new();
    // The process's watchdog cancels at the timeout: armed before the timed window, disarmed
    // after it, so that no thread starts inside it (benches/PROTOCOL.md §5).
    let armed = perf_lab_watchdog::arm(&token, timeout);
    let mut sink = CountingSink::default();
    let started = Instant::now();
    let mut result = Ok(());
    for _ in 0..executions {
        if args.empty_cache {
            store.clear_query_cache();
        }
        sink = CountingSink::default();
        result = store.run_query(prepared, &token, &mut sink).map(|_| ());
        if result.is_err() {
            break;
        }
    }
    let elapsed = started.elapsed();
    drop(armed);
    result.map_err(|e| {
        if elapsed >= timeout {
            format!("timeout after {} s", timeout.as_secs())
        } else {
            e.to_string()
        }
    })?;
    // TSV and N-Triples: one line per row, plus the TSV header. ASK (JSON): one row.
    let rows = match prepared.kind() {
        QueryResultKind::Solutions => sink.lines.saturating_sub(1),
        QueryResultKind::Boolean => 1,
        QueryResultKind::Graph => sink.lines,
    };
    Ok((rows, elapsed / executions as u32))
}

/// The query's answer, serialised as the measurement does, into `path`.
fn write_results(
    store: &StoreService,
    text: &str,
    args: &Args,
    path: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut request = request(text);
    request.solutions_format = args.format;
    let mut prepared = PreparedQuery::parse(&request)?;
    if prepared.kind() == QueryResultKind::Boolean {
        request.solutions_format = SolutionsResultFormat::Json;
        prepared = PreparedQuery::parse(&request)?;
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    store.run_query(&prepared, &CancellationToken::new(), file)?;
    Ok(())
}

/// Each sample of `measure` times `batch` executions (1: one).
fn measure(store: &StoreService, text: &str, args: &Args, batch: usize) -> Measured {
    let mut request = request(text);
    request.solutions_format = args.format;
    let prepared = match PreparedQuery::parse(&request) {
        Ok(prepared) if prepared.kind() != QueryResultKind::Boolean => prepared,
        Ok(_) => {
            // ASK needs a boolean-capable format.
            request.solutions_format = SolutionsResultFormat::Json;
            PreparedQuery::parse(&request).expect("parsed once already")
        }
        Err(e) => {
            return Measured {
                rows: 0,
                times: Vec::new(),
                first: None,
                error: Some(e.to_string()),
                first_faults: None,
                faults: None,
                cache_hits: None,
                cache_entries: None,
            };
        }
    };
    let mut measured = Measured {
        rows: 0,
        times: Vec::new(),
        first: None,
        error: None,
        first_faults: None,
        faults: None,
        cache_hits: None,
        cache_entries: None,
    };
    // Page faults are read before the first execution, after it, and after the last sample,
    // never between two later samples: a read there (a /proc file on Linux) left the next
    // execution colder than another perf lab's that reads none, which a microsecond query's
    // time shows (entities q03, one execution a sample: IPC 2.17, batched 2.76; 10 Nov 2026).
    let start = nrese_exec::memory::page_faults();
    let mut after_first = None;
    let mut later_executions = 0u64;
    let mut hits = 0;
    for i in 0..args.warmup + args.runs {
        if args.cache_hits && i == args.warmup {
            hits = store.query_cache_stats().hits;
        }
        let executions = if i >= args.warmup { batch } else { 1 };
        match run_once(store, &prepared, args, executions) {
            Ok((rows, elapsed)) => {
                match i {
                    0 => after_first = Some(nrese_exec::memory::page_faults()),
                    _ => later_executions += executions as u64,
                }
                measured.rows = rows;
                measured.first.get_or_insert(elapsed);
                if i >= args.warmup {
                    measured.times.push(elapsed);
                }
            }
            Err(e) => {
                measured.error = Some(e);
                break;
            }
        }
    }
    if let (Ok(start), Some(Ok(first)), Ok(end)) =
        (start, after_first, nrese_exec::memory::page_faults())
    {
        measured.first_faults = Some(first.saturating_sub(start));
        measured.faults = Some(match later_executions {
            0 => 0,
            n => (end.saturating_sub(first) as f64 / n as f64).round() as u64,
        });
    }
    if args.cache_hits {
        measured.cache_hits = Some(store.query_cache_stats().hits.saturating_sub(hits));
    }
    if args.empty_cache {
        measured.cache_entries = Some(store.query_cache_stats().entries);
    }
    measured.times.sort();
    measured
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Prints how `text` runs: each operator, indented by depth, with estimated and actual
/// rows and its time.
fn explain(store: &StoreService, text: &str) {
    let explained = PreparedQuery::parse(&request(text))
        .map_err(|e| e.to_string())
        .and_then(|prepared| {
            store
                .explain_query(&prepared, &CancellationToken::new())
                .map_err(|e| e.to_string())
        });
    match explained {
        Ok(explanation) => {
            if let Some(ql) = &explanation.ql {
                println!(
                    "    ql: {} patterns, {} witnesses ({} realised), {} branches, {} atoms, limits {:?}, {} {:?}",
                    ql.patterns,
                    ql.witnesses,
                    ql.realised,
                    ql.branches,
                    ql.atoms,
                    ql.limits,
                    ql.completeness.as_str(),
                    ql.completeness
                        .reasons
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                );
            }
            for step in &explanation.steps {
                // Long patterns are cut; counts after ` | ` (seeks, lookups) are kept.
                let (mut detail, counts) = match step.detail.split_once(" | ") {
                    Some((pattern, counts)) => (pattern.to_owned(), format!(" | {counts}")),
                    None => (step.detail.clone(), String::new()),
                };
                if detail.len() > 90 {
                    let cut = (0..=90)
                        .rev()
                        .find(|&i| detail.is_char_boundary(i))
                        .unwrap_or(0);
                    detail.truncate(cut);
                    detail.push('…');
                }
                detail.push_str(&counts);
                println!(
                    "    {:indent$}{} {detail}  [est {} rows {} {:.2} ms]",
                    "",
                    step.operator,
                    step.estimated_rows
                        .map_or("-".to_owned(), |n| n.to_string()),
                    step.rows,
                    step.micros as f64 / 1000.0,
                    indent = 2 * step.depth,
                );
            }
        }
        Err(error) => println!("    explain failed: {error}"),
    }
}

/// The q-errors of `text`'s estimated operators, by operator.
fn qerrors(store: &StoreService, text: &str, into: &mut BTreeMap<String, Vec<f64>>) {
    let Ok(prepared) = PreparedQuery::parse(&request(text)) else {
        return;
    };
    let Ok(explanation) = store.explain_query(&prepared, &CancellationToken::new()) else {
        return;
    };
    for step in &explanation.steps {
        if let Some(estimate) = step.estimated_rows {
            let (e, r) = (estimate.max(1) as f64, step.rows.max(1) as f64);
            into.entry(step.operator.clone())
                .or_default()
                .push(e.max(r) / e.min(r));
        }
    }
}

/// `operator  n  median  p90  max  within 2x` per operator and over all; the JSON object.
fn qerror_summary(by_operator: &BTreeMap<String, Vec<f64>>) -> String {
    let stats = |values: &[f64]| {
        let mut v = values.to_vec();
        v.sort_by(f64::total_cmp);
        let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
        let within = v.iter().filter(|&&x| x <= 2.0).count() as f64 / v.len() as f64;
        (v.len(), at(0.5), at(0.9), *v.last().unwrap(), within)
    };
    println!(
        "{:<20} {:>6} {:>9} {:>9} {:>11} {:>9}",
        "q-error", "n", "median", "p90", "max", "within 2x"
    );
    let mut all: Vec<f64> = Vec::new();
    let mut json = Vec::new();
    for (operator, values) in by_operator {
        let (n, median, p90, max, within) = stats(values);
        println!(
            "{operator:<20} {n:>6} {median:>9.2} {p90:>9.2} {max:>11.1} {:>8.0}%",
            within * 100.0
        );
        json.push(format!(
            "    {:?}: {{\"n\": {n}, \"median\": {median:.3}, \"p90\": {p90:.3}, \"max\": {max:.1}, \"within_2x\": {within:.3}}}",
            operator
        ));
        all.extend(values);
    }
    if !all.is_empty() {
        let (n, median, p90, max, within) = stats(&all);
        println!(
            "{:<20} {n:>6} {median:>9.2} {p90:>9.2} {max:>11.1} {:>8.0}%",
            "all",
            within * 100.0
        );
        json.push(format!(
            "    \"all\": {{\"n\": {n}, \"median\": {median:.3}, \"p90\": {p90:.3}, \"max\": {max:.1}, \"within_2x\": {within:.3}}}"
        ));
    }
    format!("{{\n{}\n  }}", json.join(",\n"))
}

/// The heap profile of a materialisation (`--cfg alloc_profile` builds): each phase's peak
/// and what it left, merged over the rounds, in the order the phases first came.
fn heap_profile(phases: Vec<nrese_exec::heap::Phase>) {
    // Without the counting allocator every phase reads zero.
    if phases.iter().all(|phase| phase.peak == 0) {
        return;
    }
    let mib = |bytes: usize| bytes as f64 / 1048576.0;
    let mut merged: Vec<(&str, usize, usize, usize)> = Vec::new();
    for phase in &phases {
        match merged.iter_mut().find(|(label, ..)| *label == phase.label) {
            Some((_, peak, after, times)) => {
                *peak = (*peak).max(phase.peak);
                *after = (*after).max(phase.live_after);
                *times += 1;
            }
            None => merged.push((phase.label, phase.peak, phase.live_after, 1)),
        }
    }
    eprintln!("heap profile (MiB requested): phase, times, peak, most live after");
    for (label, peak, after, times) in merged {
        eprintln!(
            "  {label:<28} {times:>3} {:>10.1} {:>10.1}",
            mib(peak),
            mib(after)
        );
    }
    eprintln!("heap profile by round (MiB requested): phase, peak, live after");
    let mut round = 0;
    for phase in &phases {
        round += usize::from(phase.label == "reasoner: grounding");
        eprintln!(
            "  {round:>2} {:<28} {:>10.1} {:>10.1}",
            phase.label,
            mib(phase.peak),
            mib(phase.live_after)
        );
    }
    let top = phases
        .iter()
        .max_by_key(|phase| phase.peak)
        .expect("not empty");
    let round = phases
        .iter()
        .take_while(|phase| !std::ptr::eq(*phase, top))
        .filter(|phase| phase.label == "reasoner: grounding")
        .count();
    eprintln!(
        "heap peak {:.1} MiB in {} (round {round})",
        mib(top.peak),
        top.label
    );
}

/// The process's peak since it started and its memory now, in MiB, where the OS reports
/// them: on Linux the resident set, on Windows the committed private bytes. Reported as
/// "unread" where either isn't read, never as 0.
fn memory_mib() -> Result<(u64, u64), nrese_exec::memory::Unread> {
    use nrese_exec::memory;
    let now = if cfg!(windows) {
        memory::process_bytes()
    } else {
        memory::resident_bytes()
    };
    Ok((memory::peak_process_bytes()? / 1048576, now? / 1048576))
}

/// `query -> p50 ms` from an earlier `--json` report.
fn read_baseline(path: &PathBuf) -> BTreeMap<String, f64> {
    let Ok(text) = std::fs::read_to_string(path) else {
        eprintln!("baseline {} not readable; ignoring it", path.display());
        return BTreeMap::new();
    };
    // The report format is ours and flat: `"name": "...", ... "p50_ms": x` per query.
    let mut out = BTreeMap::new();
    let mut name = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("\"name\": \"") {
            name = rest.split('"').next().map(str::to_owned);
        } else if let Some(rest) = line.strip_prefix("\"p50_ms\": ")
            && let (Some(n), Ok(v)) = (name.take(), rest.trim_end_matches(',').parse::<f64>())
        {
            out.insert(n, v);
        }
    }
    out
}

/// The first value of a one-row result (a count's answer), as its lexical form.
fn first_value(store: &StoreService, text: &str) -> Option<String> {
    let mut request = request(text);
    request.solutions_format = SolutionsResultFormat::Tsv;
    let prepared = PreparedQuery::parse(&request).ok()?;
    if prepared.kind() != QueryResultKind::Solutions {
        return None;
    }
    let mut out = Vec::new();
    store
        .run_query(&prepared, &CancellationToken::new(), &mut out)
        .ok()?;
    let text = String::from_utf8(out).ok()?;
    let cell = text.lines().nth(1)?.split('\t').next()?;
    // `"12"^^<…#integer>` or a plain term: the lexical form.
    Some(
        cell.strip_prefix('"')
            .and_then(|c| c.split('"').next())
            .unwrap_or(cell)
            .to_owned(),
    )
}

/// The rewrites EXPLAIN reports for `text` (`ql-tree-witness`, `join-groups`, ...).
fn rewrites(store: &StoreService, text: &str) -> Vec<&'static str> {
    PreparedQuery::parse(&request(text))
        .ok()
        .and_then(|prepared| {
            store
                .explain_query(&prepared, &CancellationToken::new())
                .ok()
        })
        .map(|explanation| explanation.rewrites)
        .unwrap_or_default()
}

/// The status of `text`'s answers, as JSON (`null` where nothing can leave answers out):
/// sound, complete, the bounds' counts and, under `owl2-dl`, the paths that decided.
fn query_status(store: &StoreService, text: &str) -> String {
    let Ok(prepared) = PreparedQuery::parse(&request(text)) else {
        return "null".to_owned();
    };
    match store.run_query_dl(
        &prepared,
        &CancellationToken::new(),
        CountingSink::default(),
    ) {
        Ok(Some((status, detail))) => {
            let bounds = status.bounds.as_ref().map_or("null".to_owned(), |b| {
                format!(
                    "{{\"lower\": {}, \"upper\": {}, \"unresolved\": {}}}",
                    b.lower, b.upper, b.unresolved
                )
            });
            format!(
                "{{\"sound\": {}, \"complete\": {}, \"reasons\": {}, \"bounds\": {bounds}, \"paths\": {:?}, \"proved\": {}, \"refuted\": {}}}",
                status.sound,
                status.complete,
                status.reasons.len(),
                detail.paths,
                detail.proved,
                detail.refuted
            )
        }
        Ok(None) => "null".to_owned(),
        Err(e) => format!("{{\"error\": {:?}}}", e.to_string()),
    }
}

/// The distinct operators `text` runs with, in the order EXPLAIN lists them.
fn operators(store: &StoreService, text: &str) -> Vec<String> {
    let Ok(prepared) = PreparedQuery::parse(&request(text)) else {
        return Vec::new();
    };
    let Ok(explanation) = store.explain_query(&prepared, &CancellationToken::new()) else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    for step in explanation.steps {
        if !seen.contains(&step.operator) {
            seen.push(step.operator);
        }
    }
    seen
}

/// `{"minor": .., "major": ..}`: the process's page faults so far (Linux, /proc/self/stat).
fn faults() -> String {
    let fields: Vec<i64> = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            // The fields after the command name, which is in parentheses.
            let rest = stat.rsplit_once(')')?.1.to_owned();
            Some(
                rest.split_whitespace()
                    .filter_map(|f| f.parse().ok())
                    .collect(),
            )
        })
        .unwrap_or_default();
    // After the name: state (not numeric, skipped), ppid, pgrp, session, tty, tpgid (may
    // be -1), flags, minflt, cminflt, majflt.
    match (fields.get(6), fields.get(8)) {
        (Some(minor), Some(major)) => format!("{{\"minor\": {minor}, \"major\": {major}}}"),
        _ => "null".to_owned(),
    }
}

/// The container's peak memory in MiB, where it runs under cgroup v2 (Docker on Linux).
fn cgroup_peak_mib() -> Option<u64> {
    std::fs::read_to_string("/sys/fs/cgroup/memory.peak")
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|bytes| bytes / 1048576)
}

/// What a run measured, written as the JSON report even when the run fails.
#[derive(Default)]
struct Report {
    open_s: f64,
    load_s: f64,
    sum_p50: f64,
    /// `"key": value` members beyond the query set (reasoning, commits, clients, ...).
    sections: Vec<(&'static str, String)>,
    queries: Vec<String>,
    qerror: Option<String>,
}

impl Report {
    fn json(&self, label: &str) -> String {
        let memory = memory_mib();
        let mut sections: String = self
            .sections
            .iter()
            .map(|(key, value)| format!("\n  \"{key}\": {value},"))
            .collect();
        // What `peak_mib` measures, by name, and the working set's peak where the platform
        // keeps one (Windows); with counted live bytes, the run's peak live requested bytes.
        sections.push_str(&format!(
            "\n  \"peak_kind\": {:?},",
            nrese_exec::memory::peak_kind()
        ));
        if let Ok(peak) = nrese_exec::memory::peak_working_set_bytes() {
            sections.push_str(&format!("\n  \"peak_working_set_bytes\": {peak},"));
        }
        if COUNT_LIVE.load(Ordering::Relaxed) {
            sections.push_str(&format!(
                "\n  \"peak_live_requested_bytes\": {},",
                LIVE_PEAK_RUN.load(Ordering::Relaxed).max(0)
            ));
        }
        format!(
            "{{\n  \"label\": {label:?},\n  \"open_s\": {:.6},\n  \"load_s\": {:.6},\n  \"peak_mib\": {},\n  \"cgroup_peak_mib\": {},\n  \"sum_p50_ms\": {:.TIME_DIGITS$},{}{}\n  \"queries\": [\n{}\n  ]\n}}\n",
            self.open_s,
            self.load_s,
            memory.map_or("\"unread\"".to_owned(), |(peak, _)| peak.to_string()),
            cgroup_peak_mib().map_or("null".to_owned(), |m| m.to_string()),
            self.sum_p50,
            sections,
            self.qerror
                .as_ref()
                .map_or(String::new(), |q| format!("\n  \"qerror\": {q},")),
            self.queries.join(",\n")
        )
    }
}

/// Whose reads the queries are (`--read-graphs`); every graph when unset.
static SCOPE: std::sync::OnceLock<nrese_store::ReadScope> = std::sync::OnceLock::new();

/// The decimals of every millisecond in the report: to the nanosecond the clock is read in (a report to the
/// microsecond read 3 -> 4 us as a third more). The report says it (`time_digits`), so that a reader
/// knows a time's precision and needn't guess it from its values.
pub(crate) const TIME_DIGITS: usize = 6;

/// What the run is configured with, in the report (`settings`): a comparison of two trees refuses a pair that
/// differs (benches/suite/suitekit/paired.py). Every field of the store's settings, by their own `Debug`, so that
/// a new one can't be left out; the process's memory limit as resolved, since its default is a share.
fn settings(args: &Args, config: &StoreConfig) -> String {
    format!(
        "{config:#?}\nprocess_memory_limit: {:?}\nquery_memory_limit: {:?}\nthreads: {:?}\nmachine_threads: {:?}",
        config
            .process_memory_bytes
            .bytes_with(nrese_store::memory::capacity),
        QUERY_MEMORY.get(),
        args.threads,
        std::thread::available_parallelism().ok(),
    )
}

/// Each query's memory limit in bytes (`NRESE_MAX_QUERY_MEMORY_BYTES`, as the server's request
/// limit); none when unset or 0, the lab's default.
static QUERY_MEMORY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// A byte count from the environment: `None` when unset or empty, an error when not a number.
fn bytes_setting(name: &str) -> Result<Option<usize>, String> {
    match std::env::var(name) {
        Ok(text) if !text.is_empty() => text
            .parse()
            .map(Some)
            .map_err(|e| format!("{name}={text}: a number of bytes ({e})")),
        _ => Ok(None),
    }
}

/// A query request in the run's read scope, within the run's per-query memory limit.
pub(crate) fn request(text: &str) -> SparqlQueryRequest {
    let mut request = SparqlQueryRequest::new(
        text,
        SCOPE.get().cloned().unwrap_or(nrese_store::ReadScope::All),
    );
    request.memory_limit = QUERY_MEMORY.get().copied().filter(|&bytes| bytes > 0);
    request
}

/// [`request`] answering SELECT in TSV, as the query set's runs do by default: what the modes
/// that read their answers back (`views.rs`, `recovery.rs`) parse.
pub(crate) fn tsv_request(text: &str) -> SparqlQueryRequest {
    let mut request = request(text);
    request.solutions_format = SolutionsResultFormat::Tsv;
    request
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("generate") {
        return generate::main(&raw[1..]);
    }
    #[cfg(not(system_alloc))]
    // SAFETY: mimalloc's `mi_collect` may be called at any time, from any thread.
    nrese_engine::memory::set_release(|force| unsafe { libmimalloc_sys::mi_collect(force) });
    let args = parse_args(raw)
        .map_err(|e| format!("{e}\nsee the usage at the top of perf_lab/main.rs"))?;
    if let Some(bytes) = bytes_setting("NRESE_MAX_QUERY_MEMORY_BYTES")? {
        let _ = QUERY_MEMORY.set(bytes);
    }
    if !args.read_graphs.is_empty() {
        let access = support::access(args.read_graphs.clone(), false);
        let _ = SCOPE.set(nrese_store::ReadScope::of(Some(Arc::new(access))));
    }
    if let Some(access) = &args.support_reader {
        if !args.read_graphs.is_empty() {
            return Err("--read-graphs or --support-reader, not both".into());
        }
        let _ = SCOPE.set(nrese_store::ReadScope::of(Some(Arc::clone(access))));
    }
    let mut report = Report::default();
    let result = run(&args, &mut report);
    if let Err(error) = &result {
        eprintln!("error: {error}");
        report
            .sections
            .push(("error", format!("{:?}", error.to_string())));
    }
    if let Some(path) = &args.json {
        std::fs::write(path, report.json(&args.label))?;
    }
    result
}

/// An error if `loaded` quarantined statements it couldn't read: a measurement over input
/// that wasn't read is none. The lab loads as the store does by default (quarantine), and
/// stops after such a load (D16-546: N-Quads named `.nt` "loaded 0 quads", no error).
/// The lab is also built over older releases: only fields that v1.5.0 has. `bad` is how many the file is
/// known to have at the least (`--quarantined`): who asks also checks how many were loaded.
fn all_read(
    loaded: &nrese_store::BulkLoadReport,
    bad: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    if loaded.quarantined >= bad && (bad > 0 || loaded.quarantined == 0) {
        return Ok(());
    }
    let first: String = loaded
        .examples
        .iter()
        .map(|example| format!("\n  {}:{}: {}", example.file, example.line, example.reason))
        .collect();
    Err(format!(
        "the load could not read {} statements or more, not {bad} (load {}), the first:{first}",
        loaded.quarantined,
        loaded.load.as_deref().unwrap_or_default()
    )
    .into())
}

fn run(args: &Args, report: &mut Report) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(threads) = args.threads
        && !args.settings
    {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()?;
    }
    if let (true, Some(dir)) = (args.killed, &args.store) {
        return crash::prepare(dir);
    }
    let config = match &args.store {
        Some(dir) => StoreConfig::on_disk(dir),
        None => StoreConfig::in_memory(),
    };
    // No result cache: repeated runs measure evaluation. NRESE_BULK_LOAD_MEMORY (bytes)
    // bounds the load's quads (spilled past it).
    let bulk_load_memory_bytes = std::env::var("NRESE_BULK_LOAD_MEMORY")
        .ok()
        .and_then(|bytes| bytes.parse().ok())
        .unwrap_or(0);
    // The index encoding as the server takes it (`NRESE_INDEX_ENCODING`: fast, compact).
    let index_encoding = std::env::var("NRESE_INDEX_ENCODING")
        .ok()
        .and_then(|name| nrese_engine::IndexEncoding::from_name(&name))
        .unwrap_or_default();
    // The vocabulary as the server takes it (`NRESE_VOCABULARY`: plain, fsst).
    let vocabulary = std::env::var("NRESE_VOCABULARY")
        .ok()
        .and_then(|name| nrese_engine::VocabularyEncoding::from_name(&name))
        .unwrap_or_default();
    // Equality reasoning as the server takes it (`NRESE_REASONING_EQUALITY`).
    let equality = std::env::var("NRESE_REASONING_EQUALITY").unwrap_or_default();
    let equality_by_representatives = equality != "replicate";
    let equality_compact = equality == "compact";
    // Where classes are expanded and what answers name (`NRESE_REASONING_EQUALITY_EXPANSION`,
    // `NRESE_REASONING_EQUALITY_ANSWERS`).
    let setting = |name: &str| std::env::var(name).unwrap_or_default();
    let config = StoreConfig {
        // No result cache unless --cache-bytes: repeated runs measure evaluation.
        query_cache_bytes: args.cache_bytes,
        bulk_load_memory_bytes,
        index_encoding,
        vocabulary,
        equality_by_representatives,
        equality_compact,
        equality_early_expansion: setting("NRESE_REASONING_EQUALITY_EXPANSION") == "early",
        equality_canonical_answers: setting("NRESE_REASONING_EQUALITY_ANSWERS") == "canonical",
        // Memory given back between a materialisation's rounds (`NRESE_REASONING_RELEASE`).
        reasoning_release: setting("NRESE_REASONING_RELEASE") == "on",
        // The OWL 2 QL rewriting as the server takes it (`NRESE_REASONING_QL_REWRITING`).
        ql_rewriting: nrese_store::QlRewritingMode::from_name(&setting(
            "NRESE_REASONING_QL_REWRITING",
        ))
        .unwrap_or_default(),
        support_sets: args.support_sets.unwrap_or(config.support_sets),
        shacl_gate: args.shacl_gate.unwrap_or(config.shacl_gate),
        // What searches rank and select among, as the server takes it (`NRESE_SEARCH_SCOPE`:
        // global, reader).
        search_scope: nrese_store::SearchScope::from_name(&setting("NRESE_SEARCH_SCOPE"))
            .unwrap_or_default(),
        checkpoint_after_wal_bytes: args
            .checkpoint_after_wal_bytes
            .unwrap_or(config.checkpoint_after_wal_bytes),
        wal_archive: setting("NRESE_WAL_ARCHIVE") == "true",
        // All queries' memory together, in bytes, as the server takes it
        // (`NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES`; the server's percentage form is not read here).
        total_query_memory_bytes: bytes_setting("NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES")?
            .unwrap_or(config.total_query_memory_bytes),
        ..config
    };
    report
        .sections
        .push(("time_digits", TIME_DIGITS.to_string()));
    report
        .sections
        .push(("settings", format!("{:?}", settings(args, &config))));
    if args.settings {
        return Ok(());
    }
    // Both begin off. Switched on only: a run in one test must not end a count in another.
    COUNT_ALLOCATIONS.fetch_or(args.count_allocations, Ordering::Relaxed);
    COUNT_LIVE.fetch_or(args.count_live, Ordering::Relaxed);
    if let Some(kernel) = &args.kernel {
        report
            .sections
            .push(("kernel", modes::kernel(kernel, args.runs)?));
        return Ok(());
    }
    // Not dead: the server reads the memory capacity at start (`install_process_memory_policy`);
    // this embeds the store without that step, so its first budgeted step would read it in a timer.
    let _ = nrese_store::memory::capacity();
    if let Some(file) = &args.upload {
        let format = args
            .upload_format
            .unwrap_or(nrese_store::GraphResultFormat::NTriples);
        report.sections.push((
            "upload",
            modes::upload(&config, file, format, args.upload_as, args.runs)?,
        ));
        return Ok(());
    }
    if let Some(file) = &args.parse_turtle {
        report
            .sections
            .push(("parse_turtle", modes::parse_turtle(file, args.runs)?));
        return Ok(());
    }
    if let Some(file) = &args.read {
        report
            .sections
            .push(("read", modes::read(file, args.runs)?));
        return Ok(());
    }
    if let Some((parts, file)) = &args.split_turtle {
        report.sections.push((
            "split_turtle",
            modes::split_turtle(file, *parts, args.runs)?,
        ));
        return Ok(());
    }
    if let Some(spec) = &args.replication {
        report.sections.push((
            "replication",
            modes::replication(
                spec,
                args.runs,
                args.store.as_deref(),
                args.replication_probe,
            )?,
        ));
        return Ok(());
    }
    if let Some(spec) = &args.recovery {
        if args.store.is_none() {
            return Err("--recovery needs --store DIR, the prepared source".into());
        }
        report
            .sections
            .push(("recovery", recovery::measure(&config, &args.load, spec)?));
        return Ok(());
    }
    let mut phases: Vec<(&'static str, String)> = Vec::new();
    let proved = (args.disk_proof || args.reopened).then(|| config.clone());
    let started = Instant::now();
    let store = Arc::new(StoreService::new(config)?);
    report.open_s = started.elapsed().as_secs_f64();
    if let Ok((_, resident)) = memory_mib() {
        report
            .sections
            .push(("open_resident_mib", resident.to_string()));
    }
    report.sections.push(("faults_at_open", faults()));
    if !args.load.is_empty() {
        let phase = Phase::start();
        let started = Instant::now();
        // `--cfg alloc_profile`: the load's heap by phase (the engine names them).
        nrese_exec::heap::start("load: parsing and interning");
        let request = BulkLoadRequest {
            files: args.load.clone(),
            replace: false,
            graph: GraphTarget::DefaultGraph,
            invalid: None,
        };
        let (loaded, spilled) = published::spilled(|| store.bulk_load(&request));
        let loaded = loaded?;
        report.load_s = started.elapsed().as_secs_f64();
        if let Some(spilled) = spilled {
            report.sections.push(("load_spilled", spilled.to_string()));
        }
        heap_profile(nrese_exec::heap::finish());
        // Read as it is by `benches/breadth/era-shacl/nrese-era.sh`.
        eprintln!("loaded {} quads in {:.2} s", loaded.inserted, report.load_s);
        report
            .sections
            .push(("loaded", loaded.inserted.to_string()));
        report
            .sections
            .push(("quarantined", loaded.quarantined.to_string()));
        all_read(&loaded, args.quarantined)?;
        if let Some(peak) = nrese_exec::memory::window_peak_bytes() {
            report
                .sections
                .push(("load_peak_mib", (peak / 1048576).to_string()));
        }
        phases.push(("load", phase.json()));
    }
    let rules = match &args.rules {
        Some(path) => Some(Arc::new(UserRules::n3(
            path.display().to_string(),
            std::fs::read_to_string(path)?,
        )?)),
        None => None,
    };
    let reasoner = ReasonerConfig::for_mode(args.reason.unwrap_or(ReasoningMode::Disabled))
        .with_rules(rules)?;
    let mut program = reasoner.materialised_program();
    // A reopened store's inferences are looked at, as at the server's start, and not made again.
    let settled = match args.reopened {
        true => Some(crash::settle(&store, program.take().as_ref())?),
        false => None,
    };
    // Under `owl2-dl` the store enters the mode with its pipeline (the bounds, the
    // consistency gate, a status on every answer); the commits below use the same one.
    let mut dl_pipeline = reasoner.mode().is_dl().then(|| {
        MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(reasoner.clone())),
        )
    });
    if let Some(program) = &program {
        match memory_mib() {
            Ok((peak, rss)) => {
                eprintln!("before reasoning: memory peak {peak} MiB, resident {rss} MiB")
            }
            Err(unread) => eprintln!("before reasoning: memory {unread}"),
        }
        let phase = Phase::start();
        nrese_exec::heap::start("store: compile");
        let mut times = Vec::new();
        let mut last = None;
        // The process's memory while it reasons, read every 20 ms: the peak counter of
        // the OS also holds the load's.
        let sampling = AtomicBool::new(true);
        let sampled = std::thread::scope(|scope| -> Result<_, Box<dyn std::error::Error>> {
            // One unread sample leaves the peak unread: a missed sample may have been it.
            let sampler = scope.spawn(|| {
                let mut peak: nrese_exec::memory::Reading = Ok(0);
                while sampling.load(Ordering::Relaxed) {
                    peak = match (peak, nrese_exec::memory::process_bytes()) {
                        (Ok(peak), Ok(now)) => Ok(peak.max(now)),
                        (Err(unread), _) | (_, Err(unread)) => Err(unread),
                    };
                    std::thread::sleep(Duration::from_millis(20));
                }
                peak
            });
            let mut run = || -> Result<(), Box<dyn std::error::Error>> {
                for _ in 0..args.reason_runs {
                    let done = store.rematerialise(program)?;
                    times.push(done.elapsed);
                    last = Some(done);
                }
                Ok(())
            };
            let outcome = run();
            sampling.store(false, Ordering::Relaxed);
            let peak = sampler.join().expect("the sampler ends");
            outcome.map(|()| peak)
        })?;
        match sampled {
            Ok(peak) => eprintln!(
                "reasoning: process memory peak {} MiB (sampled)",
                peak / 1048576
            ),
            Err(unread) => eprintln!("reasoning: process memory peak {unread} (sampled)"),
        }
        heap_profile(nrese_exec::heap::finish());
        let done = last.expect("at least one run");
        let (p50, _, max) = modes::percentiles(&mut times);
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        eprintln!(
            "reasoned ({}): {} inferred, {} rounds, p50 {p50:.1} ms over {} runs (modules {:.1} ms)",
            done.ruleset,
            done.inferred,
            done.rounds,
            args.reason_runs,
            ms(done.phases.modules)
        );
        let samples: Vec<String> = times
            .iter()
            .map(|t| format!("{:.TIME_DIGITS$}", ms(*t)))
            .collect();
        report.sections.push((
            "reason",
            format!(
                "{{\"program\": {:?}, \"asserted\": {}, \"inferred\": {}, \"violations\": {}, \"rounds\": {}, \
                 \"runs\": {}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \"samples_ms\": [{}], \"grounding_ms\": {:.TIME_DIGITS$}, \
                 \"joins_ms\": {:.TIME_DIGITS$}, \"modules_ms\": {:.TIME_DIGITS$}, \"merge_ms\": {:.TIME_DIGITS$}, \"consistency_ms\": {:.TIME_DIGITS$}, \"bindings\": {}, \"probes\": {}, \"new_facts\": {}, \"passes\": {}}}",
                done.ruleset,
                done.asserted,
                done.inferred,
                done.violations,
                done.rounds,
                args.reason_runs,
                samples.join(", "),
                ms(done.phases.grounding),
                ms(done.phases.joins),
                ms(done.phases.modules),
                ms(done.phases.merge),
                ms(done.phases.consistency),
                done.phases.bindings,
                done.phases.probes,
                done.phases.new_facts,
                done.phases.passes,
            ),
        ));
        if let Some(peak) = nrese_exec::memory::window_peak_bytes() {
            report
                .sections
                .push(("reason_peak_mib", (peak / 1048576).to_string()));
        }
        phases.push(("reason", phase.json()));
    }
    let mut validated = None;
    if let Some(shapes) = &args.shapes {
        let request = BulkLoadRequest {
            files: vec![shapes.clone()],
            replace: false,
            graph: GraphTarget::NamedGraph(nrese_store::DEFAULT_SHAPES_GRAPH.to_owned()),
            invalid: None,
        };
        all_read(&store.bulk_load(&request)?, 0)?;
        let mut times = Vec::new();
        let mut results = 0;
        let mut last = None;
        for run in 0..args.runs {
            let started = Instant::now();
            let validation = store.validate_shacl(
                &nrese_store::ReadScope::All,
                &ShaclValidationRequest::default(),
                &nrese_store::CancellationToken::new(),
            )?;
            times.push(started.elapsed());
            results = validation.report.results.len();
            // Only the last run's report is kept, so every earlier one is dropped where it was,
            // as the baselines' perf labs do: no run validates beside an earlier run's report.
            last = (run + 1 == args.runs).then_some(validation);
        }
        if let (Some(path), Some(validation)) = (&args.shacl_report, &last) {
            std::fs::write(
                path,
                validation.serialize(nrese_store::GraphResultFormat::NTriples)?,
            )?;
        }
        let samples: Vec<String> = times
            .iter()
            .map(|t| format!("{:.TIME_DIGITS$}", t.as_secs_f64() * 1e3))
            .collect();
        let (p50, _, max) = modes::percentiles(&mut times);
        eprintln!("shacl: {results} results, p50 {p50:.2} ms (max {max:.2})");
        report.sections.push((
            "shacl",
            format!(
                "{{\"results\": {results}, \"runs\": {}, \"p50_ms\": {p50:.TIME_DIGITS$}, \"max_ms\": {max:.TIME_DIGITS$}, \"samples_ms\": [{}]}}",
                args.runs,
                samples.join(", ")
            ),
        ));
        validated = last.filter(|_| args.shacl_gate.is_some());
    }
    if let Some(access) = &args.support_reader {
        report.sections.extend(support::measure(
            &store,
            &reasoner,
            access,
            args.support_commits.as_deref(),
            args.support_updates.as_deref(),
            &mut phases,
        )?);
    }
    let mut files: Vec<PathBuf> = if args.queries.as_os_str().is_empty() {
        Vec::new()
    } else {
        std::fs::read_dir(&args.queries)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "rq"))
            .filter(|p| {
                args.only.as_ref().is_none_or(|only| {
                    p.file_stem()
                        .is_some_and(|s| s.to_string_lossy().contains(only.as_str()))
                })
            })
            .collect()
    };
    files.sort();
    let texts: Vec<String> = files
        .iter()
        .map(std::fs::read_to_string)
        .collect::<Result<_, _>>()?;
    let stem = |file: &PathBuf| {
        file.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    };
    if let Some(file) = &args.commits {
        let names: Vec<String> = files.iter().filter_map(stem).collect();
        let phase = Phase::start();
        let pipeline = dl_pipeline.take().unwrap_or_else(|| {
            MutationPipeline::new(
                Arc::clone(&store),
                Arc::new(ReasonerService::new(reasoner.clone())),
            )
        });
        let mut receipts = args.shacl_gate.map(|_| modes::Receipts::default());
        let mut watch = match (args.disk_proof, &proved) {
            (true, Some(config)) => Some(disk::Watch::new(config)?),
            _ => None,
        };
        report.sections.extend(modes::commits(
            &pipeline,
            file,
            (&names, &texts),
            args.readers,
            args.first_read,
            receipts.as_mut(),
            watch.as_mut(),
        )?);
        if let (true, Some(dir)) = (args.to_be_killed, &args.store) {
            return crash::wait(&store, dir, file);
        }
        if let (Some(config), Some(watch)) = (&proved, watch) {
            let proof = disk::proof(&store, config, watch)?;
            report.sections.push(("disk", proof));
        }
        if let Some(program) = &program {
            // The maintained closure against one computed afresh, both as stored: the
            // report's count is the closure handed to the engine, which in compact mode
            // also lists asserted facts that mention a class (stored only where they are
            // asserted in a named graph alone), so it exceeds what is stored.
            let held = store.engine_stats().inferred;
            let fresh = store.rematerialise(program)?;
            let recomputed = store.engine_stats().inferred;
            eprintln!(
                "closure after the commits: maintained {held}, recomputed {recomputed} (listed {})",
                fresh.inferred
            );
            report.sections.push((
                "closure_after_commits",
                format!(
                    "{{\"maintained\": {held}, \"recomputed\": {recomputed}, \"listed\": {}, \"equal\": {}}}",
                    fresh.inferred,
                    held == recomputed
                ),
            ));
        }
        phases.push(("commits", phase.json()));
        if let (Some(policy), Some(receipts)) = (args.shacl_gate, &receipts) {
            let probes = [args.gate_probe.as_deref(), args.gate_passes.as_deref()];
            let gate = modes::gate(&pipeline, policy, receipts, validated.as_ref(), probes)?;
            report.sections.push(("gate", gate));
        }
    }
    let views = !args.held_views.is_empty() || args.staggered_views.is_some();
    if views || args.recovery_prepare.is_some() {
        let pipeline = MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(reasoner.clone())),
        );
        if views {
            let phase = Phase::start();
            report.sections.extend(views::measure(
                &pipeline,
                &args.held_views,
                args.staggered_views.as_deref(),
                args.runs,
            )?);
            phases.push(("held_views", phase.json()));
        }
        if let Some(spec) = &args.recovery_prepare {
            let dir = args
                .store
                .as_deref()
                .ok_or("--recovery-prepare needs --store DIR")?;
            report
                .sections
                .push(("recovery_prepare", recovery::prepare(&pipeline, dir, spec)?));
        }
    }
    if args.classify {
        let phase = Phase::start();
        report
            .sections
            .push(("classification", modes::classification(&store, args.runs)?));
        phases.push(("classification", phase.json()));
    }
    if !args.clients.is_empty() {
        // One level per count of clients, each with its own peak memory.
        let mut levels = Vec::new();
        for &clients in &args.clients {
            let phase = Phase::start();
            let level = modes::clients(&store, &texts, clients, args.duration)?;
            levels.push(format!(
                "{}, \"memory\": {}}}",
                level.trim_end_matches('}'),
                phase.json()
            ));
        }
        report
            .sections
            .push(("clients", levels.last().cloned().unwrap_or_default()));
        if levels.len() > 1 {
            report
                .sections
                .push(("client_sweep", format!("[{}]", levels.join(", "))));
        }
    }
    if !args.canonicalize.is_empty() {
        report.sections.push((
            "canonicalize",
            modes::canonicalize(&args.canonicalize, args.runs)?,
        ));
    }
    if let Some(path) = &args.export {
        let started = Instant::now();
        let prepared = PreparedQuery::parse(&request("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }"))?;
        let file = std::io::BufWriter::new(std::fs::File::create(path)?);
        store.run_query(&prepared, &CancellationToken::new(), file)?;
        eprintln!("exported in {:.2} s", started.elapsed().as_secs_f64());
    }
    let memory_after_load = memory_mib();
    if args.faults
        && let Ok(resident) = nrese_exec::memory::resident_bytes()
    {
        eprintln!("working set after open: {} MiB", resident / 1048576);
    }
    eprintln!(
        "open {:.2} s{}",
        report.open_s,
        memory_after_load.map_or_else(
            |unread| format!(", memory {unread}"),
            |(peak, rss)| format!(", memory: peak {peak} MiB, resident {rss} MiB")
        )
    );
    // Where the resident memory goes: the indexes, the dictionary's text and its index.
    let stats = store.engine_stats();
    let mib = |bytes: u64| bytes / 1048576;
    eprintln!(
        "held: {} quads + {} inferred in {} runs; index {} MiB heap + {} MiB mapped; \
         dictionary {} terms: text {} MiB, heap index {} MiB, mapped {} MiB",
        stats.quads,
        stats.inferred,
        stats.runs,
        mib(stats.index_bytes),
        mib(stats.index_mapped_bytes),
        stats.dictionary.terms,
        mib(stats.dictionary.arena_bytes),
        mib(stats.dictionary.index_bytes),
        mib(stats.dictionary.mapped_bytes),
    );
    report.sections.push((
        "held",
        format!(
            "{{\"quads\": {}, \"inferred\": {}, \"index_mib\": {}, \"index_bytes\": {}, \"dictionary_terms\": {}, \
             \"dictionary_text_bytes\": {}, \"dictionary_index_bytes\": {}}}",
            stats.quads,
            stats.inferred,
            mib(stats.index_bytes),
            stats.index_bytes,
            stats.dictionary.terms,
            stats.dictionary.arena_bytes,
            stats.dictionary.index_bytes
        ),
    ));

    if !args.load.is_empty() {
        // As the server's load command does: the planner's statistics belong to the
        // loaded store, built before the first query (timed apart from the load).
        let started = Instant::now();
        store.prepare_statistics();
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        eprintln!("planner statistics prepared in {ms:.1} ms");
        report
            .sections
            .push(("statistics_ms", format!("{ms:.TIME_DIGITS$}")));
    }
    if let Some((dimension, metric)) = args.prepare_vector_graph {
        let phase = Phase::start();
        let started = Instant::now();
        let snapshot = store.read_snapshot(None)?;
        let mut query = nrese_engine::VectorQuery::new(vec![0.0; dimension], 1);
        query.vector[0] = 1.0;
        query.metric = metric;
        query.strategy = nrese_engine::VectorStrategy::Approximate;
        snapshot.prepare_vector_graph(&query);
        let (_, readiness) = snapshot
            .vector_search(&query, &|_| true, &nrese_exec::Budget::unlimited())
            .unwrap();
        report.sections.push(("vector_prepare", phase.json()));
        let metric = metric.name();
        report.sections.push(("vector_graph", format!(
            "{{\"dimension\": {dimension}, \"metric\": \"{metric}\", \"space\": {}, \"graph\": {}, \"scanned\": {}, \"prepare_ms\": {}}}",
            readiness.space, readiness.graph, readiness.scanned, started.elapsed().as_secs_f64() * 1000.0,
        )));
        if readiness.space == 0 || !readiness.graph || readiness.scanned != 0 {
            return Err(
                "vector graph does not cover the requested space; query timing skipped".into(),
            );
        }
    }
    let baseline = args
        .baseline
        .as_ref()
        .map(read_baseline)
        .unwrap_or_default();
    if !files.is_empty() {
        println!(
            "{:<28} {:>10} {:>11} {:>10} {:>10} {:>9}",
            "query", "rows", "p50 ms", "min", "max", "vs base"
        );
    }
    let mut estimates: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let queries_phase = Phase::start();
    // The set on the store as it stands, then again after each file of `--then-commits`.
    let pipeline = (!args.then_commits.is_empty()).then(|| {
        MutationPipeline::new(
            Arc::clone(&store),
            Arc::new(ReasonerService::new(reasoner.clone())),
        )
    });
    let mut states: Vec<modes::State> = pipeline
        .iter()
        .map(|_| modes::State::loaded(&store))
        .collect();
    let rounds = (0..=args.then_commits.len()).flat_map(|round| {
        let set = files.iter().zip(&texts).enumerate();
        set.map(move |(i, (file, text))| (round, i == 0, file, text))
    });
    for (round, first, file, text) in rounds {
        if let Some(pipeline) = &pipeline
            && first
            && round > 0
        {
            states.last_mut().expect("the loaded one").measured(&store);
            states.push(modes::State::after(
                pipeline,
                &args.then_commits[round - 1],
            )?);
        }
        if round == 0 && args.after_only {
            continue;
        }
        let query = file.file_stem().unwrap().to_string_lossy().into_owned();
        let name = match round {
            0 => query.clone(),
            _ => format!("{query}@{}", states[round].name),
        };
        if args.parse_only {
            let (json, p50) = modes::parse_and_plan(&store, &name, text, args.runs)?;
            report.queries.push(json);
            report.sum_p50 += p50;
            continue;
        }
        // Batched where asked: every query, or those `--batch-queries` names.
        let batch = match &args.batch_queries {
            Some(names) if !names.contains(&query) => 1,
            _ => args.batch,
        };
        let m = measure(&store, text, args, batch);
        // A query without an answer has none to write: its error is reported below.
        if let Some(dir) = &args.results
            && m.error.is_none()
        {
            write_results(&store, text, args, &dir.join(format!("{name}.out")))?;
        }
        if args.explain {
            explain(&store, text);
        }
        if args.qerror {
            qerrors(&store, text, &mut estimates);
        }
        if let Some(error) = &m.error {
            println!("{name:<28} error: {error}");
            report.queries.push(format!(
                "    {{\n      \"name\": \"{name}\",\n      \"error\": {:?}\n    }}",
                error
            ));
            continue;
        }
        let p50 = ms(m.times[m.times.len() / 2]);
        let (min, max) = (ms(m.times[0]), ms(*m.times.last().unwrap()));
        report.sum_p50 += p50;
        let ratio = baseline
            .get(&name)
            .map_or(String::from("-"), |base| format!("{:.2}x", base / p50));
        println!(
            "{name:<28} {:>10} {p50:>11.2} {min:>10.2} {max:>10.2} {ratio:>9}",
            m.rows
        );
        let mut extra = String::new();
        if let Some(hits) = m.cache_hits {
            extra.push_str(&format!(",\n      \"cache_hits\": {hits}"));
        }
        if let Some(entries) = m.cache_entries {
            extra.push_str(&format!(",\n      \"cache_entries\": {entries}"));
        }
        if let Some(first) = m.first {
            extra.push_str(&format!(
                ",\n      \"first_ms\": {:.TIME_DIGITS$}",
                ms(first)
            ));
        }
        if let Some(first) = m.first_faults {
            let later = m.faults.unwrap_or(0);
            extra.push_str(&format!(
                ",\n      \"first_faults\": {first},\n      \"faults\": {later}"
            ));
            if args.faults {
                println!(
                    "    first {:.2} ms, {first} page faults; later runs {later} faults (mean)",
                    m.first.map_or(0.0, ms)
                );
            }
        }
        if args.routes {
            if m.rows == 1
                && let Some(value) = first_value(&store, text)
            {
                extra.push_str(&format!(",\n      \"value\": {value:?}"));
            }
            extra.push_str(&format!(
                ",\n      \"rewrites\": {:?}",
                rewrites(&store, text)
            ));
            extra.push_str(&format!(
                ",\n      \"status\": {}",
                query_status(&store, text)
            ));
            extra.push_str(&format!(
                ",\n      \"operators\": {:?}",
                operators(&store, text)
            ));
        }
        if batch > 1 {
            extra.push_str(&format!(",\n      \"batch\": {batch}"));
        }
        let samples: Vec<String> = m
            .times
            .iter()
            .map(|t| format!("{:.TIME_DIGITS$}", ms(*t)))
            .collect();
        report.queries.push(format!(
            "    {{\n      \"name\": \"{name}\",\n      \"rows\": {},\n      \"p50_ms\": {p50:.TIME_DIGITS$},\n      \"min_ms\": {min:.TIME_DIGITS$},\n      \"max_ms\": {max:.TIME_DIGITS$},\n      \"samples_ms\": [{}]{extra}\n    }}",
            m.rows,
            samples.join(", ")
        ));
    }
    if !files.is_empty() {
        println!("sum of p50: {:.1} ms", report.sum_p50);
    }
    if let Some(file) = &args.transaction {
        let named = files.iter().filter_map(stem).zip(texts.iter().cloned());
        let queries: Vec<_> = named.collect();
        let section = pending::measure(&store, file, &queries, args.runs, || Ok(()))?;
        report.sections.push(("transaction", section));
    }
    if let (Some(settled), Some(config)) = (&settled, &proved) {
        let proof = crash::proof(&store, config, settled)?;
        report.sections.push(("reopen", proof));
    }
    if !args.then_commits.is_empty() {
        states.last_mut().expect("the loaded one").measured(&store);
        let states: Vec<String> = states.iter().map(modes::State::json).collect();
        eprintln!("states: {}", states.join(", "));
        report
            .sections
            .push(("states", format!("{{{}}}", states.join(", "))));
    }
    if args.batch > 1 {
        report.sections.push(("batch", args.batch.to_string()));
    }
    if !files.is_empty() {
        phases.push(("queries", queries_phase.json()));
    }
    report.sections.push(("faults_at_end", faults()));
    if args.cache_bytes > 0 {
        let cache = store.query_cache_stats();
        report.sections.push((
            "cache",
            format!(
                "{{\"hits\": {}, \"misses\": {}, \"entries\": {}, \"bytes\": {}}}",
                cache.hits, cache.misses, cache.entries, cache.bytes
            ),
        ));
    }
    if !phases.is_empty() {
        let members: Vec<String> = phases
            .iter()
            .map(|(name, json)| format!("\"{name}\": {json}"))
            .collect();
        report
            .sections
            .push(("phases", format!("{{{}}}", members.join(", "))));
    }
    report.qerror = (args.qerror && !estimates.is_empty()).then(|| qerror_summary(&estimates));
    match memory_mib() {
        Ok((peak, rss)) => println!("memory: peak {peak} MiB, resident {rss} MiB"),
        Err(unread) => println!("memory {unread}"),
    }
    Ok(())
}

/// A query set's run where one query has no answer (refused at its memory limit, or failed).
#[cfg(test)]
mod results_tests {
    use super::{Report, parse_args, run};

    /// The module's words on `--load`: a statement it can't read ends the run, but for the
    /// `--quarantined N` or more that a file is known to have.
    #[test]
    fn a_load_ends_the_run_unless_it_was_said_what_can_t_be_read() {
        let file = std::env::temp_dir().join(format!("nrese-unread-{}.nt", std::process::id()));
        std::fs::write(&file, "<e:a> <e:b> <e:c> .\nno statement\nnor this\n").expect("written");
        let path = file.display().to_string();
        for (said, goes_on) in [(None, false), (Some("1"), true), (Some("9"), false)] {
            let mut raw = vec!["--load".to_owned(), path.clone()];
            raw.extend(
                said.map(|n| ["--quarantined".to_owned(), n.to_owned()])
                    .into_iter()
                    .flatten(),
            );
            let args = parse_args(raw).expect("arguments");
            let ended = run(&args, &mut Report::default()).map_err(|e| e.to_string());
            assert_eq!(ended.is_ok(), goes_on, "{said:?}: {ended:?}");
        }
        std::fs::remove_file(&file).expect("removed");
    }

    #[test]
    fn a_query_without_an_answer_ends_neither_the_run_nor_another_query_s_answer() {
        let dir = std::env::temp_dir().join(format!("nrese-results-{}", std::process::id()));
        let (queries, answers) = (dir.join("queries"), dir.join("answers"));
        std::fs::create_dir_all(&queries).expect("a directory");
        std::fs::write(queries.join("a-fails.rq"), "SELECT nothing").expect("written");
        std::fs::write(queries.join("b-answers.rq"), "SELECT (7 AS ?n) {}").expect("written");
        let path = |p: &std::path::Path| p.display().to_string();
        let raw = ["--queries", &path(&queries), "--results", &path(&answers)];
        let args = parse_args(raw.map(str::to_owned).to_vec()).expect("arguments");
        let mut report = Report::default();
        let ended = run(&args, &mut report).map_err(|e| e.to_string());
        let written = |name: &str| std::fs::read_to_string(answers.join(name)).ok();
        let (failed, answered) = (written("a-fails.out"), written("b-answers.out"));
        std::fs::remove_dir_all(&dir).expect("removed");
        assert_eq!(ended, Ok(()));
        assert_eq!(report.queries.len(), 2, "both queries reported");
        assert!(report.queries[0].contains("\"error\""));
        assert_eq!(failed, None, "no answer, no file");
        assert_eq!(answered.as_deref(), Some("?n\n7\n"));
    }

    /// A run of `queries` over 100 loaded statements, with the arguments `more` and a file of
    /// `--then-commits` per `(name, updates)`: how it ended, the queries reported and the states.
    fn lab(
        test: &str,
        queries: &[(&str, &str)],
        more: &[&str],
        files: &[(&str, &str)],
    ) -> (
        Result<(), String>,
        Vec<serde_json::Value>,
        serde_json::Value,
    ) {
        let dir = std::env::temp_dir().join(format!("nrese-{test}-{}", std::process::id()));
        let path = |name: &str| dir.join(name).display().to_string();
        std::fs::create_dir_all(dir.join("queries")).expect("a directory");
        for (name, text) in queries {
            std::fs::write(dir.join(format!("queries/{name}.rq")), text).expect("written");
        }
        let loaded: String = (0..100)
            .map(|i| format!("<e:s{i}> <e:p> <e:o> .\n"))
            .collect();
        std::fs::write(dir.join("data.nt"), loaded).expect("written");
        let mut raw = vec!["--load".to_owned(), path("data.nt")];
        raw.extend(["--queries".to_owned(), path("queries")]);
        raw.extend(["--results".to_owned(), path("answers")]);
        raw.extend(more.iter().map(|&arg| arg.to_owned()));
        for (name, updates) in files {
            let file = format!("{name}.ru");
            std::fs::write(dir.join(&file), updates).expect("written");
            raw.extend(["--then-commits".to_owned(), path(&file)]);
        }
        let mut report = Report::default();
        let ended =
            parse_args(raw).and_then(|args| run(&args, &mut report).map_err(|e| e.to_string()));
        std::fs::remove_dir_all(&dir).expect("removed");
        let json = |text: &str| serde_json::from_str(text).expect("JSON");
        let states = report.sections.iter().find(|(name, _)| *name == "states");
        (
            ended,
            report.queries.iter().map(|q| json(q)).collect(),
            states.map_or(serde_json::Value::Null, |(_, text)| json(text)),
        )
    }

    const LOADED: (&str, &str) = ("q", "SELECT ?s { ?s <e:p> ?o }");

    /// Spec: each file's updates are commits of their own after the load, and the query set
    /// answers from the store as they left it. A state tells how many runs its index has and how
    /// many statements its commits removed, so a merge that folded them into the load shows.
    #[test]
    fn the_queries_are_measured_again_after_each_file_of_commits() {
        let insert = |i: usize| format!("INSERT DATA {{ <e:n{i}> <e:p> <e:o> }}\n");
        let one = insert(0);
        let edit = insert(1) + "DELETE DATA { <e:s0> <e:p> <e:o> }\n";
        // As many statements as a merge with the loaded ones takes.
        let many: String = (2..42)
            .map(|i| format!("<e:n{i}> <e:p> <e:o> . "))
            .collect();
        let many = format!("INSERT DATA {{ {many} }}\n");
        let files = [("one", &*one), ("edit", &*edit), ("many", &*many)];
        let (ended, queries, states) = lab("states", &[LOADED], &[], &files);
        assert_eq!(ended, Ok(()));
        let rows: Vec<_> = queries.iter().map(|q| (&q["name"], &q["rows"])).collect();
        let expected = [("q", 100), ("q@one", 101), ("q@edit", 101), ("q@many", 141)];
        assert_eq!(rows.len(), expected.len());
        for ((name, rows), (wanted, count)) in rows.into_iter().zip(expected) {
            assert_eq!((name, rows), (&wanted.into(), &count.into()));
        }
        for (state, runs, removed) in [
            ("loaded", 1, 0),
            ("one", 2, 0),
            ("edit", 2, 1),
            ("many", 1, 0),
        ] {
            let state = (state, &states[state]["runs"], &states[state]["removed"]);
            assert_eq!(state, (state.0, &runs.into(), &removed.into()));
        }
    }

    /// Spec: with `--after-only` the queries never run on the loaded store, whose answer may need
    /// more than the one after the commits; what came before each measurement is told all the same.
    #[test]
    fn after_only_leaves_the_loaded_store_unmeasured() {
        let one = [("one", "INSERT DATA { <e:n0> <e:p> <e:o> }\n")];
        let (ended, queries, states) = lab("after-only", &[LOADED], &["--after-only"], &one);
        assert_eq!(ended, Ok(()));
        let rows: Vec<_> = queries.iter().map(|q| (&q["name"], &q["rows"])).collect();
        assert_eq!(rows, [(&"q@one".into(), &101.into())]);
        let runs = [&states["loaded"]["runs"], &states["one"]["runs"]];
        assert_eq!(runs, [&serde_json::json!(1), &serde_json::json!(2)]);
    }

    /// Spec: `--after-only` without commits to measure after would measure nothing, so it is refused.
    #[test]
    fn after_only_without_commits_is_refused() {
        let (ended, queries, _) = lab("after-nothing", &[LOADED], &["--after-only"], &[]);
        assert_eq!(ended, Err("--after-only needs --then-commits".into()));
        assert!(queries.is_empty());
    }

    /// Spec: `--disk-proof` proves something of commits, so without any it is refused.
    #[test]
    fn a_disk_proof_without_commits_is_refused() {
        let args = parse_args(vec!["--disk-proof".to_owned()]).map(|_| ());
        assert_eq!(args, Err("--disk-proof needs --commits".into()));
    }

    /// Spec: what is killed has a store on disk with commits in its log; what is reopened is that
    /// store as it was left.
    #[test]
    fn a_kill_needs_a_log_and_a_reopen_adds_nothing_to_it() {
        let parsed = |raw: &[&str]| parse_args(raw.iter().map(|&a| a.to_owned()).collect()).is_ok();
        assert!(parsed(&["--killed", "--store", "s", "--commits", "c"]));
        assert!(!parsed(&["--killed", "--store", "s"]));
        assert!(!parsed(&["--killed", "--commits", "c"]));
        assert!(parsed(&["--reopened", "--store", "s"]));
        assert!(!parsed(&["--reopened"]));
        assert!(!parsed(&["--reopened", "--store", "s", "--load", "d"]));
        assert!(!parsed(&["--reopened", "--store", "s", "--commits", "c"]));
    }

    /// Spec: a state is what its commits made it, so a refused one ends the run.
    #[test]
    fn a_refused_commit_measures_no_state() {
        let (ended, queries, _) = lab("refused", &[LOADED], &[], &[("wrong", "INSERT nothing\n")]);
        assert!(ended.is_err());
        let names: Vec<_> = queries.iter().map(|q| &q["name"]).collect();
        assert_eq!(names, ["q"], "the loaded store's alone");
    }

    /// Spec: with `--cache-hits`, `cache_hits` tells how often the result cache answered a query's
    /// timed runs. The first run of a query is no hit, whatever ran it again after its time was
    /// taken (its answer written); the same query asked again is one; a warm-up's are not counted.
    #[test]
    fn a_query_s_cache_hits_are_those_of_its_timed_runs() {
        // Ten thousand pairs summed into one row: worth keeping.
        let heavy =
            "SELECT (SUM(STRLEN(CONCAT(STR(?a), STR(?b)))) AS ?n) { ?a <e:p> ?x . ?b <e:p> ?y }";
        let told = |field: &str, warmup: &str, more: &[&str]| {
            let mut args = vec![
                "--warmup",
                warmup,
                "--runs",
                "1",
                "--cache-bytes",
                "default",
            ];
            args.extend(more);
            let queries = [("a-first", heavy), ("b-again", heavy)];
            let (ended, queries, _) = lab("hits", &queries, &args, &[]);
            assert_eq!(ended, Ok(()));
            [0, 1].map(|i: usize| queries[i][field].as_u64())
        };
        let hits = |warmup: &str, more: &[&str]| told("cache_hits", warmup, more);
        let [first, again] = hits("0", &["--cache-hits"]);
        assert_eq!(first, Some(0));
        assert!(again > Some(0), "{again:?}");
        // One timed run each, after three warm-ups that hit too (all but the very first).
        assert_eq!(hits("3", &["--cache-hits"]), [again, again]);
        // Emptied before each execution, it answers none, whatever ran before.
        let emptied = ["--cache-hits", "--empty-cache", "--batch", "3"];
        assert_eq!(hits("3", &emptied), [Some(0), Some(0)]);
        // It is emptied, not off: the last execution's answer is in it.
        let kept = told("cache_entries", "3", &emptied);
        assert!(kept.iter().all(|entries| *entries > Some(0)), "{kept:?}");
        // Reading them walks the whole cache just before a timed run: only where asked for.
        assert_eq!(hits("0", &[]), [None, None]);
    }

    /// Spec: `--cache-bytes default` is the cache a store has that sets none.
    #[test]
    fn the_default_cache_is_the_store_s_own() {
        let raw = ["--cache-bytes", "default"].map(str::to_owned).to_vec();
        let args = parse_args(raw).map(|args| args.cache_bytes);
        assert_eq!(
            args,
            Ok(nrese_store::StoreConfig::default().query_cache_bytes)
        );
    }
}

/// The timeout of every timed run, by one thread for the whole process (benches/PROTOCOL.md §5;
/// main's and v1.5's measurement commits have the same): started once, before any timing, and
/// running before it returns; it polls every 10 ms and takes the slot's lock only then, which
/// the timed call never takes.
mod perf_lab_watchdog {
    use super::CancellationToken;
    use std::sync::{Mutex, OnceLock, mpsc};
    use std::time::{Duration, Instant};

    type Slot = Mutex<Option<(Instant, CancellationToken)>>;
    const POLL: Duration = Duration::from_millis(10);

    fn slot() -> &'static Slot {
        static SLOT: OnceLock<Slot> = OnceLock::new();
        static STARTED: OnceLock<()> = OnceLock::new();
        let slot: &'static Slot = SLOT.get_or_init(|| Mutex::new(None));
        STARTED.get_or_init(|| {
            let (ready, started) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = ready.send(());
                loop {
                    std::thread::sleep(POLL);
                    let mut armed = slot.lock().unwrap_or_else(|e| e.into_inner());
                    if armed
                        .as_ref()
                        .is_some_and(|(deadline, _)| Instant::now() >= *deadline)
                        && let Some((_, token)) = armed.take()
                    {
                        token.cancel();
                    }
                }
            });
            let _ = started.recv();
        });
        slot
    }

    /// Disarms the watchdog when dropped.
    pub struct Armed;

    impl Drop for Armed {
        fn drop(&mut self) {
            *slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// Cancels `token` once `timeout` has passed, unless the guard is dropped first.
    pub fn arm(token: &CancellationToken, timeout: Duration) -> Armed {
        *slot().lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now() + timeout, token.clone()));
        Armed
    }
}
