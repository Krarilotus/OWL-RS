//! NRESE execution core (decision D11, `docs/design/execution-core.md`).
//!
//! The id-level machinery of the native SPARQL executor (`nrese-sparql`), the engine and
//! the reasoner's batch and delta executors (`nrese-reasoner`). What is shared is kernels,
//! not executors: the reasoner's rule joins are their own (investigation of 6 October
//! 2026, G1); it uses the closures ([`graph`]) and the memory watch, and the sort kernel
//! and the engine's probe cursors (`nrese_engine::ProbeCursor`) are there for it.
//! - [`table`]: [`IdTable`], column-major `u64` tables with sort metadata
//! - [`join`]: merge, hash, left (OPTIONAL) and anti (MINUS, NOT EXISTS) joins on key columns
//! - [`group`]: grouping with aggregates over sorted or unsorted input
//! - [`graph`]: adjacency, strongly connected components, reachability and closures
//!   (property paths, hierarchies)
//! - [`classes`]: equivalence classes by union (`owl:sameAs` classes)
//! - [`aside`]: parallel tasks that hold parallel work of their own, one at a time on a thread
//! - [`budget`]: memory accounting: the server's budget, each request's envelope, its parts,
//!   reservations and vectors charged before they grow
//! - [`cell`]: a value built once per key while those who need it wait (helping with its
//!   slices), never a Rayon worker waiting on parallel work it may hold
//! - [`terminal`]: one operation's end, recorded once: the first end wins, and a guard
//!   dropped before any end (a panic, a cancelled task) records its fallback
//! - `measure` (tests, and the `measure` feature): holds what an operation allocates
//!   against what it reserved
//! - [`memory`]: the process's memory, and a watch for limits on long operations
//! - [`region`]: growable arrays in pages of their own, charged before they grow
//! - [`heap`]: heap profiles by phase, for memory guards and profiles
//! - [`held`]: plain values held with their charge, and their growth charged first
//! - [`stop`]: stopping long work at bounded checkpoints ([`StopSource`], [`Ticker`])
//! - [`narrow`]: narrow representations, refused typed at their exact limit
//! - [`parts`]: the parts of a parallel operator that charge the query's budget, refused
//!   only where they are refused run one at a time
//! - [`slices`]: parallel work under a lock that pool jobs may wait for, on threads of no
//!   pool that the caller joins
//! - [`sort`]: sorting and deduplicating id keys by radix over their significant bits
//!
//! Everything here works on ids: it never decodes a term. Operations that need values
//! (numeric comparison, ordering, aggregation) take them through the caller's resolver,
//! so this crate knows nothing about RDF, SPARQL or the dictionary.
//!
//! Two ids are reserved for executors and never stored: [`UNDEF`], an unbound value, and
//! the `COMPUTED_TAG` range, values computed during a query (for example a sum) that
//! have no stored id.

pub mod aside;
pub mod budget;
pub mod cell;
pub mod charged_map;
pub mod classes;
pub mod graph;
pub mod group;
pub mod heap;
pub mod held;
pub mod join;
#[cfg(any(test, feature = "lifecycle-explorer"))]
pub mod lifecycle_explorer;
#[cfg(any(test, feature = "measure"))]
pub mod measure;
pub mod memory;
pub mod narrow;
pub mod parts;
pub mod region;
pub mod search;
pub mod slices;
pub mod sort;
pub mod stop;
pub mod table;
pub mod terminal;
pub mod workers;

pub use budget::{
    Budget, BudgetExceeded, Charged, ChargedVec, Envelope, Gauge, Grant, Part, Pool, Reservation,
    Room, RowsPast, Share, SharedBudget, limit_text,
};
pub use charged_map::ChargedMap;
pub use held::{Held, Meter, Unmetered};

/// The unit tests' allocator: the system's, counting what measured operations hold.
#[cfg(test)]
#[global_allocator]
static MEASURED: measure::Measured<std::alloc::System> = measure::Measured(std::alloc::System);
pub use join::RowLimit;
pub use narrow::RepresentationLimit;
pub use parts::{Finish, NEVER_CANCELLED, PartRun, PartStop, Parts};
pub use region::{BoundTooLarge, Pages, Region, Settled};
pub use stop::{POLL_UNITS, Stop, StopCheck, StopSource, Ticker};
pub use table::IdTable;

/// A hash map keyed by term ids, with the fast hasher the operators use.
pub type IdMap<V> = hashbrown::HashMap<u64, V, foldhash::fast::FixedState>;

/// Locks `mutex`, one a panic poisoned too: for state whose owner tells that panic another way.
pub fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An unbound value (SPARQL `UNDEF`, from OPTIONAL or VALUES). Tag 15, which the engine never
/// assigns; it sorts after every stored id.
pub const UNDEF: u64 = u64::MAX;

/// The kind tag (top 4 bits) of ids for values computed during a query; the payload indexes
/// the query's own table of computed terms. The engine never assigns tag 14.
pub(crate) const COMPUTED_TAG: u64 = 14;

/// The id of the `index`-th computed term of a query.
pub const fn computed_id(index: u64) -> u64 {
    (COMPUTED_TAG << 60) | (index & ((1 << 60) - 1))
}

/// The index of a computed id in its query's table, if `id` is one.
pub const fn computed_index(id: u64) -> Option<u64> {
    if id >> 60 == COMPUTED_TAG {
        Some(id & ((1 << 60) - 1))
    } else {
        None
    }
}
