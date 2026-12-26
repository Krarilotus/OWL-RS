//! Memory accounting for queries.
//!
//! Operators charge the bytes of the tables they produce and release them when a table is
//! consumed. When a charge would exceed the limit, the query fails with [`BudgetExceeded`]
//! instead of growing the process: the scorecard showed server memory growing from 16 to
//! 24 GiB under 8 concurrent clients without any bound.
//!
//! Three levels apply. A [`SharedBudget`] is the server's, for all requests that run at
//! the same time. An [`Envelope`] is one request's: everything the request holds draws
//! from it (its evaluations and the results it retains, the DL tasks' capacity, DL
//! compilation scratch), and it draws from the server's. A [`Budget`] made by
//! [`Envelope::part`] is one part's, such as an evaluation, counted on its own so that
//! what the part leaves behind can be handed to its result. Each level charges the one
//! above it too, and returns what it holds when it ends, however it ends.
//!
//! A [`SharedBudget`] can itself lie within another ([`SharedBudget::within`]): the
//! process's, which everything charged in it draws from (queries, maintenance), above the
//! queries' and others'. Their limits may add up to more than the process's: it refuses
//! what doesn't fit them all.

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::memory::{Reading, Unread};

/// The memory a group of operations may hold together: all running queries, or the
/// process's for everything it charges.
///
/// A charge is shown at no level until every level admitted it. A level within another
/// holds its lock (`Held::serial`) while it checks that the charge fits here, has the
/// level above charge it, and only then adds it here; a refill likewise. So a charge
/// refused anywhere is seen nowhere: it refuses no other charge, shows in no reading of
/// the room, and stays in no peak; and the fit checked here can't be lost, since under
/// the lock only releases change what is held here, and they only lower it.
///
/// The lock order: a level's lock, then its parent's if the parent has one, child to
/// parent (acyclic, a tree), then the root's atomics (the root has no lock). No callback
/// runs under a lock: every lazy limit up to the root ([`Self::lazy`]) is found before the
/// first lock is taken. Releases take no lock, and a refill takes a lock only if it is
/// free, else nothing (`Self::take_up_to`). A charge, required or optional, waits for a
/// lock, held across two atomic steps, never for room.
#[derive(Debug)]
pub struct SharedBudget {
    /// The limit in bytes; [`UNRESOLVED`] until a lazy budget's first need finds it.
    limit: AtomicUsize,
    /// How a lazy budget finds its limit ([`Self::lazy`]); `None`: it was given.
    resolve: Option<Resolve>,
    /// Written by every request's first charge and its return: on 128 bytes of its own
    /// ([`Line`]), apart from every other field here, `limit` (read by every charge) and
    /// `peak` above all.
    used: Line<Held>,
    peak: AtomicUsize,
    /// The budget this one lies within, charged after this one.
    parent: Option<Arc<SharedBudget>>,
}

/// A lazy [`SharedBudget`]'s limit before its first need.
const UNRESOLVED: usize = usize::MAX;

/// A value alone on 128 bytes: what cores write to it shares no cache line, nor the line
/// beside it, with what they only read nearby. With `used` beside `limit` and `peak`,
/// 32 clients doing point lookups served 3 % fewer queries than with no budget; on 128
/// bytes of its own, as many. 128 is a conservative spacing (x86 cores prefetch lines in
/// pairs; a coherence miss costs one line), chosen for the hosts measured, not a promise
/// for every target. The gain is `used`'s own, not the `Arc`'s counts moving off with the
/// raised alignment: padding `used` without raising it, which left the counts beside
/// `limit` as before, kept the gain within half a percent.
#[derive(Debug)]
#[repr(align(128))]
struct Line<T>(T);

impl<T> Deref for Line<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// What a [`SharedBudget`] level holds, and what its charges write beside it.
#[derive(Debug)]
struct Held {
    bytes: AtomicUsize,
    /// Held by a charge or a refill from its check here to its addition here, where the
    /// level lies within another ([`SharedBudget`]'s lock order). Written by the same
    /// charges as `bytes`, so on its line. Not re-entrant: nothing under it charges this
    /// level again.
    serial: Mutex<()>,
    /// Charges waiting to be admitted here while another's is under way: counted for
    /// tests, which run a charge in that window and must know that it waits.
    #[cfg(test)]
    waiting: AtomicUsize,
}

impl Held {
    fn new(bytes: usize) -> Self {
        Self {
            bytes: AtomicUsize::new(bytes),
            serial: Mutex::new(()),
            #[cfg(test)]
            waiting: AtomicUsize::new(0),
        }
    }

    /// This level's lock, for a charge's check and addition; a panic under it leaves
    /// nothing to repair (nothing is added here before the level above admitted it). In
    /// tests, a charge that finds it taken is counted while it waits.
    fn serial(&self) -> MutexGuard<'_, ()> {
        #[cfg(test)]
        {
            match self.serial.try_lock() {
                Ok(serial) => return serial,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => return poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            self.waiting.fetch_add(1, Ordering::SeqCst);
            let serial = self.serial.lock().unwrap_or_else(PoisonError::into_inner);
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            serial
        }
        #[cfg(not(test))]
        self.serial.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// This level's lock if it is free now, else nothing: for a refill, which may go
    /// without and never waits ([`SharedBudget::take_up_to`]).
    fn serial_now(&self) -> Option<MutexGuard<'_, ()>> {
        match self.serial.try_lock() {
            Ok(serial) => Some(serial),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
}

/// A lazy [`SharedBudget`]'s limit: `explicit` bytes or the default share, of the capacity
/// `capacity` reads ([`crate::memory::limit_within`]).
#[derive(Debug)]
struct Resolve {
    explicit: Option<u64>,
    capacity: fn() -> Reading,
}

impl Resolve {
    fn limit(&self) -> Result<usize, Unread> {
        let bytes = crate::memory::limit_within(self.explicit, (self.capacity)())?;
        Ok(usize::try_from(bytes).map_or(UNRESOLVED - 1, |bytes| bytes.min(UNRESOLVED - 1)))
    }
}

/// A shared budget's refusal: the limit of the level that refused, and its use then; or
/// its limit unread ([`BudgetExceeded::unread`]).
#[derive(Debug, Clone, Copy)]
struct Refused {
    limit: usize,
    used: usize,
    unread: bool,
}

impl SharedBudget {
    pub fn new(limit_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit_bytes),
            resolve: None,
            used: Line(Held::new(0)),
            peak: AtomicUsize::new(0),
            parent: None,
        })
    }

    /// The process's budget, its limit found at its first need, never before: the first
    /// charge, refill, or question of its room or limit. Then `capacity` is read (the
    /// process's: [`crate::memory::capacity`], once per process), and the limit is
    /// `explicit` bytes but no more than the capacity (themselves where it can't be read),
    /// else three quarters of it ([`crate::memory::limit_within`]). The default whose
    /// capacity can't be read refuses the charge that needed it (the limit can't be
    /// enforced: fail closed, [`BudgetExceeded::unread`]) and leaves no room, and is read
    /// again at the next need.
    pub fn lazy(explicit: Option<u64>, capacity: fn() -> Reading) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(UNRESOLVED),
            resolve: Some(Resolve { explicit, capacity }),
            used: Line(Held::new(0)),
            peak: AtomicUsize::new(0),
            parent: None,
        })
    }

    /// `limit_bytes` within `parent`: a charge is checked to fit here first, then charged
    /// there, and added here only once there admitted it ([`SharedBudget`]); refused where
    /// either refuses, this level's refusal first. That order of refusals is shown for two
    /// shared levels, the queries' within the process's, the only chain built.
    pub fn within(limit_bytes: usize, parent: Arc<SharedBudget>) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(limit_bytes),
            resolve: None,
            used: Line(Held::new(0)),
            peak: AtomicUsize::new(0),
            parent: Some(parent),
        })
    }

    /// Bytes that may still be charged here: the own rest, and no more than the levels
    /// above have left.
    pub fn remaining(&self) -> usize {
        self.room().unwrap_or(0)
    }

    /// [`Self::remaining`], or why it can't be known: a lazy limit here or above that can't
    /// be read ([`Self::lazy`]).
    pub fn room(&self) -> Result<usize, Unread> {
        let own = self.known_limit()?.saturating_sub(self.used());
        match &self.parent {
            Some(parent) => Ok(own.min(parent.room()?)),
            None => Ok(own),
        }
    }

    /// The limit in bytes; a lazy budget's found now if not yet ([`Self::lazy`]), 0 while
    /// it can't be read.
    pub fn limit(&self) -> usize {
        self.known_limit().unwrap_or(0)
    }

    /// The first finite limit of this level and those above, as configured (a lazy one's
    /// as found), never their balances; `None` if none has one, or one can't be read.
    pub fn configured_limit(&self) -> Option<usize> {
        match self.known_limit().ok()? {
            usize::MAX => self.parent.as_ref()?.configured_limit(),
            limit => Some(limit),
        }
    }

    /// The limit, a lazy budget's found at this first need: one load of an atomic once known.
    fn known_limit(&self) -> Result<usize, Unread> {
        let limit = self.limit.load(Ordering::Relaxed);
        match &self.resolve {
            Some(resolve) if limit == UNRESOLVED => {
                let limit = resolve.limit()?;
                self.limit.store(limit, Ordering::Relaxed);
                Ok(limit)
            }
            _ => Ok(limit),
        }
    }

    pub fn used(&self) -> usize {
        self.used.bytes.load(Ordering::Relaxed)
    }

    /// The highest amount in use at any time.
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::Relaxed)
    }

    /// Every lazy limit from this level up to the root found now, before any lock is taken
    /// ([`SharedBudget`]'s lock order): the first that can't be read, as its refusal.
    fn unread_up_to_the_root(&self) -> Option<Refused> {
        let mut level = Some(self);
        while let Some(at) = level {
            if at.known_limit().is_err() {
                return Some(Refused {
                    limit: 0,
                    used: at.used(),
                    unread: true,
                });
            }
            level = at.parent.as_deref();
        }
        None
    }

    /// Charges `bytes` here and above; refused anywhere, nothing is charged, and nothing
    /// was shown ([`SharedBudget`]). This level's refusal comes first: a charge it refuses
    /// never reaches the levels above.
    fn charge(&self, bytes: usize) -> Result<(), Refused> {
        #[cfg(test)]
        writes::count();
        let refused = |limit, used, unread| {
            Err(Refused {
                limit,
                used,
                unread,
            })
        };
        let Ok(limit) = self.known_limit() else {
            return refused(0, self.used(), true);
        };
        let Some(parent) = &self.parent else {
            // The root: one step.
            let mut used = self.used.bytes.load(Ordering::Relaxed);
            loop {
                let Some(next) = used.checked_add(bytes).filter(|&next| next <= limit) else {
                    return refused(limit, used, false);
                };
                match self.used.bytes.compare_exchange_weak(
                    used,
                    next,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        self.peak.fetch_max(next, Ordering::Relaxed);
                        return Ok(());
                    }
                    Err(actual) => used = actual,
                }
            }
        };
        let above = parent.unread_up_to_the_root();
        let _serial = self.used.serial();
        let used = self.used.bytes.load(Ordering::Relaxed);
        if used.checked_add(bytes).is_none_or(|next| next > limit) {
            return refused(limit, used, false);
        }
        if let Some(unread) = above {
            return Err(unread);
        }
        #[cfg(test)]
        seam::between_levels();
        parent.charge(bytes)?;
        let before = self.used.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.peak.fetch_max(before + bytes, Ordering::Relaxed);
        Ok(())
    }

    /// Releases `bytes` here, at most what is charged, and as much above.
    fn release(&self, bytes: usize) {
        #[cfg(test)]
        writes::count();
        let before = self
            .used
            .bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                Some(used.saturating_sub(bytes))
            })
            .unwrap_or_else(|used| used);
        if let Some(parent) = &self.parent {
            parent.release(bytes.min(before));
        }
    }

    /// Up to `wanted` bytes charged here and above, never more than half of the room left
    /// at a level, never refused and never waiting: what was taken (0 where there is no
    /// room, a limit can't be read, or a level's lock is taken). Within another level, as a
    /// charge ([`SharedBudget`]): what the levels above granted is added here last, and
    /// only that.
    fn take_up_to(&self, wanted: usize) -> usize {
        #[cfg(test)]
        writes::count();
        let Ok(limit) = self.known_limit() else {
            return 0;
        };
        let Some(parent) = &self.parent else {
            return take_half_of_room(&self.used.bytes, &self.peak, limit, wanted);
        };
        if parent.unread_up_to_the_root().is_some() {
            return 0;
        }
        let Some(_serial) = self.used.serial_now() else {
            return 0;
        };
        let room = limit.saturating_sub(self.used.bytes.load(Ordering::Relaxed));
        let take = wanted.min(room / 2);
        if take == 0 {
            return 0;
        }
        #[cfg(test)]
        seam::between_levels();
        let got = parent.take_up_to(take);
        if got > 0 {
            let before = self.used.bytes.fetch_add(got, Ordering::Relaxed);
            self.peak.fetch_max(before + got, Ordering::Relaxed);
        }
        got
    }
}

/// Up to `wanted` bytes added to `used`, never more than half of what `limit` leaves of it:
/// one CAS loop, never refused, nothing recorded. What was added.
fn take_half_of_room(used: &AtomicUsize, peak: &AtomicUsize, limit: usize, wanted: usize) -> usize {
    let mut now = used.load(Ordering::Relaxed);
    loop {
        let take = wanted.min(limit.saturating_sub(now) / 2);
        if take == 0 {
            return 0;
        }
        match used.compare_exchange_weak(now, now + take, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                peak.fetch_max(now + take, Ordering::Relaxed);
                return take;
            }
            Err(actual) => now = actual,
        }
    }
}

/// The calls a thread makes on budgets ([`Budget`]'s own-level take and give, its
/// refills), counted for tests: an item charged within a [`Grant`]'s spare must make none.
#[cfg(test)]
mod calls {
    use std::cell::Cell;

    thread_local! {
        static CALLS: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn count() {
        CALLS.with(|calls| calls.set(calls.get() + 1));
    }

    /// The calls this thread has made so far.
    pub(super) fn made() -> u64 {
        CALLS.with(Cell::get)
    }
}

/// The writes a thread makes on shared budgets (a charge, a refill, a release), counted for
/// tests: a request's charges within its credit must make none.
#[cfg(test)]
mod writes {
    use std::cell::Cell;

    thread_local! {
        static WRITES: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn count() {
        WRITES.with(|writes| writes.set(writes.get() + 1));
    }

    /// The writes this thread has made so far.
    pub(super) fn made() -> u64 {
        WRITES.with(Cell::get)
    }
}

/// A point where a test holds a thread just before it adds to a credit (`add_credit`), to
/// run other workers' steps in between.
#[cfg(test)]
mod seam {
    use std::cell::RefCell;

    thread_local! {
        static BEFORE_CREDIT: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
        static BETWEEN_LEVELS: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// `hold` runs on this thread before each of its additions to a credit.
    pub(super) fn set(hold: impl FnMut() + 'static) {
        BEFORE_CREDIT.with(|seam| *seam.borrow_mut() = Some(Box::new(hold)));
    }

    /// `probe` runs on this thread once, where a shared level within another has taken its
    /// own step of a charge or refill and not yet the level above's.
    pub(super) fn between_levels_once(probe: impl FnOnce() + 'static) {
        BETWEEN_LEVELS.with(|seam| *seam.borrow_mut() = Some(Box::new(probe)));
    }

    pub(super) fn between_levels() {
        if let Some(probe) = BETWEEN_LEVELS.with(|seam| seam.borrow_mut().take()) {
            probe();
        }
    }

    pub(super) fn before_credit() {
        BEFORE_CREDIT.with(|seam| {
            if let Some(hold) = seam.borrow_mut().as_mut() {
                hold();
            }
        });
    }
}

/// The block an `Arc<T>` allocates: std's `ArcInner` (two counts, then `T`; `repr(C)`
/// there too), including any alignment padding before `T`.
#[repr(C)]
struct ArcBlock<T>(AtomicUsize, AtomicUsize, T);

/// The bytes an `Arc<T>` allocates: two reference counts and `T` with any alignment padding
/// between them.
pub const fn arc_bytes<T>() -> usize {
    size_of::<ArcBlock<T>>()
}

/// Memory accounting for one request or one part of a request.
///
/// The counters written by every charge sit on 128-byte blocks of their own (`Line`, see its doc
/// for the measurement): `taken` (`used`, `peak`, `ahead`) on one block and `credit` on another,
/// apart from each other and from the fields read by every charge (`limit`, `parent`,
/// `credit_cap`, `refused`, `optional`, `credits`, `beside`).
#[derive(Debug)]
pub struct Budget {
    limit: usize,
    /// Counters written by this budget's own charges and refills, on 128 bytes of their own
    /// ([`Line`]).
    taken: Line<Taken>,
    /// A charge failed here or above.
    refused: AtomicBool,
    parent: Option<Parent>,
    /// A refusal above is recorded here only ([`Envelope::optional_part`]).
    optional: bool,
    /// An envelope's credit at the server's budget ([`Envelope::new`]): bytes charged there,
    /// for this budget's next charges, not yet charged here. Reserved when taken, so what
    /// all budgets hold at the server never exceeds its limit; returned when this budget
    /// ends, however it ends. On 128 bytes of its own ([`Line`]), apart from `taken` and the
    /// fields charges only read.
    credit: Line<AtomicUsize>,
    /// The most credit this budget keeps ([`credit_cap`]), found at its first charge at the
    /// server; [`CREDIT_UNSET`] before, and for a budget without credit ([`Self::credits`]).
    credit_cap: AtomicUsize,
    /// Whether its charges at the server's budget go through [`Self::credit`]: an envelope's.
    credits: bool,
    /// The bytes held beside the request's work ([`Self::charge_beside`]). Locked only by
    /// those charges and releases and by a refusal of this budget's own limit, so that a
    /// refusal is judged by what `used` held of them then ([`BudgetExceeded::for_held`]).
    beside: Mutex<usize>,
}

/// Counters a [`Budget`]'s own charges and refills write together, held on one 128-byte block
/// ([`Line`]).
#[derive(Debug)]
struct Taken {
    used: AtomicUsize,
    peak: AtomicUsize,
    /// The spare this budget's [`Grant`]s hold ([`Budget::ahead`]). Changed only when a grant
    /// refills, gives back or ends, never per item.
    ahead: AtomicUsize,
}

/// [`Budget::credit_cap`] before it is found.
const CREDIT_UNSET: usize = usize::MAX;

/// The most credit an envelope keeps at the server's budget `shared`: 64 KiB, and no more
/// than a 65,536th of that budget's limit; none under 4 KiB (a limit under 256 MiB), where
/// every charge stays exact. The credit is reserved, so the limit holds exactly; what it
/// can cost is an earlier refusal close to the limit, by what other running requests hold
/// as credit unused: under a thousandth of the limit with up to 64 requests at once. A
/// request that is refused returns its credit at once and charges exactly from then on.
fn credit_cap(shared: &SharedBudget) -> usize {
    const MOST: usize = 64 << 10;
    const LEAST: usize = 4 << 10;
    let cap = MOST.min(shared.limit() >> 16);
    if cap < LEAST { 0 } else { cap }
}

/// What a budget charges besides itself.
#[derive(Debug)]
enum Parent {
    /// The server's, for all requests.
    Server(Arc<SharedBudget>),
    /// The request's that this budget is a part of.
    Envelope(Envelope),
}

/// A request's memory envelope: the one budget everything the request holds draws from,
/// within the server's. A clone shares it. A charge past it fails without charging, and
/// the request ends with its status (an error, or a DL answer that says what it couldn't
/// decide), never the process.
#[derive(Debug, Clone)]
pub struct Envelope(Arc<Budget>);

impl Envelope {
    /// `limit` bytes (`None`: unlimited) within `server`'s budget. Its charges there draw on
    /// a credit of its own (`credit_cap`), so that a request's charges and releases stay
    /// on its own counter, and the server's is written only when a credit is taken or
    /// returned: one cache line all running requests share.
    pub fn new(limit: Option<usize>, server: Option<Arc<SharedBudget>>) -> Self {
        let mut budget = limit
            .map_or_else(Budget::unlimited, Budget::new)
            .within(server);
        budget.credits = true;
        Self(Arc::new(budget))
    }

    /// As [`Self::new`], without a credit: every charge and release here writes `server`'s
    /// budget, which then holds exactly what this envelope holds. For budgets that live as
    /// long as their store (what it keeps, its statistics): they charge rarely, and a credit
    /// would stay reserved for their whole life.
    pub fn exact(limit: Option<usize>, server: Option<Arc<SharedBudget>>) -> Self {
        Self(Arc::new(
            limit
                .map_or_else(Budget::unlimited, Budget::new)
                .within(server),
        ))
    }

    pub fn unlimited() -> Self {
        Self::new(None, None)
    }

    /// This envelope, if a charge to it can ever fail: holders that only exist to be
    /// refused (an engine's observation, a size estimate) skip an unbounded one.
    pub fn bounded(&self) -> Option<&Self> {
        self.0.is_bounded().then_some(self)
    }

    /// A budget for one part of the request: what the part holds, counted on its own and
    /// drawn from this envelope.
    pub fn part(&self) -> Budget {
        let mut part = Budget::unlimited();
        part.parent = Some(Parent::Envelope(self.clone()));
        part
    }

    /// A part for work its caller can do without, such as a call into another crate that
    /// charges for itself, with an exact path beside it. Its bytes are charged here and at
    /// the server like any part's. A charge they refuse fails as any charge does, so the
    /// call ends with its error, but the refusal is recorded on this part only: the request
    /// isn't marked as limited by its budget for work its caller then does another way.
    /// Hand it only to a call that ends complete or with that error, never to one that goes
    /// on past a refusal.
    pub fn optional_part(&self) -> Budget {
        let mut part = self.part();
        part.optional = true;
        part
    }

    /// [`Self::optional_part`] as an envelope, for a call that takes one, on the same terms.
    pub fn optional(&self) -> Self {
        Self(Arc::new(self.optional_part()))
    }
}

impl Default for Envelope {
    fn default() -> Self {
        Self::unlimited()
    }
}

impl Deref for Envelope {
    type Target = Budget;

    fn deref(&self) -> &Budget {
        &self.0
    }
}

/// The same envelope, not an equal one: one request's.
impl PartialEq for Envelope {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Envelope {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetExceeded {
    pub limit: usize,
    pub requested: usize,
    pub used: usize,
    /// The limit is the server's, for all queries together: this query would fit if
    /// others held less.
    pub shared: bool,
    /// The process's limit couldn't be found where this charge first needed it (its memory
    /// unread, [`SharedBudget::lazy`]): refused because the limit can't be enforced, not
    /// because memory is in use.
    pub unread: bool,
    pub rows: Option<RowsPast>,
    /// Refused by this budget's own limit for what was held beside the request's work
    /// ([`Budget::charge_beside`]) at the refusal: something was, and the refused bytes had
    /// room with nothing held. Judged under the lock of what is held, and carried with this
    /// refusal alone: a later refusal of the same request is judged on its own.
    pub for_held: bool,
}

/// A table past the rows its memory has room for (`rows`: `room + 1` where not counted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowsPast {
    pub rows: usize,
    pub width: usize,
    pub room: usize,
}

/// A limit as a refusal writes it: `usize::MAX` is none.
pub fn limit_text(limit: usize) -> String {
    match limit {
        usize::MAX => "unlimited".to_owned(),
        bytes => format!("{} MiB", bytes >> 20),
    }
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.unread {
            return f.write_str(
                "the process's memory couldn't be read to find its memory limit, so nothing \
                 more can be admitted; set the limit by hand, in bytes, or 0 for none",
            );
        }
        let what = if self.shared {
            "the server's query memory is in use"
        } else {
            "query memory budget exceeded"
        };
        let (used, limit) = (self.used >> 20, limit_text(self.limit));
        let Some(RowsPast { rows, width, room }) = self.rows else {
            let requested = match self.requested {
                usize::MAX => "more requested than memory can address".to_owned(),
                bytes => format!("{} MiB more requested", bytes >> 20),
            };
            return write!(f, "{what}: {used} MiB in use, {requested}, limit {limit}");
        };
        let rows = match rows > room.saturating_add(1) {
            true => rows.to_string(),
            false => format!("more than {room}"),
        };
        write!(
            f,
            "{what}: {rows} rows of {width} columns asked for, room for {room} rows \
             ({used} MiB in use, limit {limit})"
        )
    }
}

impl std::error::Error for BudgetExceeded {}

impl Budget {
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            limit: limit_bytes,
            taken: Line(Taken {
                used: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                ahead: AtomicUsize::new(0),
            }),
            refused: AtomicBool::new(false),
            parent: None,
            optional: false,
            credit: Line(AtomicUsize::new(0)),
            credit_cap: AtomicUsize::new(CREDIT_UNSET),
            credits: false,
            beside: Mutex::default(),
        }
    }

    pub fn unlimited() -> Self {
        Self::new(usize::MAX)
    }

    /// Also charges `shared`, the server's budget for all queries.
    #[must_use]
    pub fn within(mut self, shared: Option<Arc<SharedBudget>>) -> Self {
        self.parent = shared.map(Parent::Server);
        self
    }

    pub fn limit(&self) -> usize {
        self.limit
    }
    /// A budget beside this one whose refusals neither it nor any level above records: an
    /// optional part ([`Envelope::optional_part`]) of the envelope this is an unlimited part
    /// of, so that it charges the same levels, with the same room and grant cap. `None` for
    /// any other budget (an envelope, a root, a part with a limit of its own). For work that
    /// runs again, charging this budget, where it is refused ([`crate::Parts`]).
    pub fn unrecorded_beside(&self) -> Option<Budget> {
        match &self.parent {
            Some(Parent::Envelope(envelope)) if self.limit == usize::MAX => {
                Some(envelope.optional_part())
            }
            _ => None,
        }
    }

    /// Records a refusal here and above, as a charge refused here records one: for a refusal
    /// judged on a budget beside this one that recorded none ([`Self::unrecorded_beside`]).
    pub(crate) fn record_refusal(&self) {
        // Before the credit is returned: see `add_credit`.
        self.refused.store(true, Ordering::SeqCst);
        self.return_credit();
        if let Some(Parent::Envelope(envelope)) = &self.parent
            && !self.optional
        {
            envelope.record_refusal();
        }
    }

    /// Whether a charge can ever fail: a finite limit here or above.
    pub fn is_bounded(&self) -> bool {
        self.limit != usize::MAX
            || match &self.parent {
                Some(Parent::Server(_)) => true,
                Some(Parent::Envelope(envelope)) => envelope.0.is_bounded(),
                None => false,
            }
    }

    /// Reserves `bytes`, or fails without reserving anything.
    pub fn charge(&self, bytes: usize) -> Result<(), BudgetExceeded> {
        self.take(bytes)?;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::charged(self, bytes);
        Ok(())
    }

    /// [`Self::charge`] here and above, unseen by a measurement: the caller tells it whose
    /// the bytes are.
    fn take(&self, bytes: usize) -> Result<(), BudgetExceeded> {
        self.take_as(bytes, true)
    }

    /// [`Self::take`], with a refusal recorded here and above only if `record` (not above
    /// an optional part: [`Envelope::optional_part`]); the error is the same either way.
    fn take_as(&self, bytes: usize, record: bool) -> Result<(), BudgetExceeded> {
        self.take_own(bytes, record)?;
        let above = self.take_above(bytes, record);
        if above.is_err() {
            self.taken.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        above
    }

    /// `bytes` charged at this level only: refused, and recorded if `record`, where its own
    /// limit hasn't room.
    fn take_own(&self, bytes: usize, record: bool) -> Result<(), BudgetExceeded> {
        #[cfg(test)]
        calls::count();
        let mut used = self.taken.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = used.checked_add(bytes).filter(|&next| next <= self.limit) else {
                used = self.refuse_own(bytes, used, record)?;
                continue;
            };
            match self.taken.used.compare_exchange_weak(
                used,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.taken.peak.fetch_max(next, Ordering::Relaxed);
                    return Ok(());
                }
                Err(actual) => used = actual,
            }
        }
    }

    /// Charges `bytes` held beside the request's work: its output, kept whole for a client
    /// that can be answered only so (an HTTP/1.0 answer). As [`Self::charge`], and counted
    /// apart, so that a refusal of the request's own work by this budget's limit says whether
    /// what was held beside it then caused it ([`BudgetExceeded::for_held`]).
    pub fn charge_beside(&self, bytes: usize) -> Result<(), BudgetExceeded> {
        let mut held = self.beside.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(refused) = self.take_as(bytes, false) {
            drop(held);
            // Recorded as `take_as` would (not under the lock it takes for a work's refusal).
            self.refused.store(true, Ordering::SeqCst);
            self.return_credit();
            return Err(refused);
        }
        *held += bytes;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::charged(self, bytes);
        Ok(())
    }

    /// Releases up to `bytes` of what [`Self::charge_beside`] holds.
    pub fn release_beside(&self, bytes: usize) {
        let mut held = self.beside.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = bytes.min(*held);
        *held -= bytes;
        self.release(bytes);
    }

    /// The refusal of `bytes` at this level with `used` in use, recorded if `record`. `Ok` is
    /// what is in use now where that changed before the refusal was recorded: the charge tries
    /// again with it. Apart from [`Self::take_own`], so that a charge with room does none of it.
    #[cold]
    #[inline(never)]
    fn refuse_own(&self, bytes: usize, used: usize, record: bool) -> Result<usize, BudgetExceeded> {
        let mut for_held = false;
        if record {
            // Decided again under the lock of what is held beside the request's work,
            // which `used` then holds exactly: the refusal is judged by what it held
            // then. Holding was its cause only where these bytes had room without it.
            let held = self.beside.lock().unwrap_or_else(PoisonError::into_inner);
            let now = self.taken.used.load(Ordering::Relaxed);
            if now != used {
                return Ok(now);
            }
            for_held = *held > 0
                && used
                    .saturating_sub(*held)
                    .checked_add(bytes)
                    .is_some_and(|next| next <= self.limit);
            drop(held);
            // Before the credit is returned: see `add_credit`.
            self.refused.store(true, Ordering::SeqCst);
            self.return_credit();
        }
        Err(BudgetExceeded {
            for_held,
            ..self.exceeded(bytes, used)
        })
    }

    /// `bytes` charged at the levels above exactly: refused where one hasn't room, which
    /// is recorded here too if `record` (above an optional part, here only). Nothing to
    /// charge above a root.
    fn take_above(&self, bytes: usize, record: bool) -> Result<(), BudgetExceeded> {
        let above = match &self.parent {
            Some(Parent::Server(shared)) => {
                self.charge_server(shared, bytes)
                    .map_err(|refused| BudgetExceeded {
                        limit: refused.limit,
                        requested: bytes,
                        used: refused.used,
                        shared: true,
                        unread: refused.unread,
                        for_held: false,
                        rows: None,
                    })
            }
            Some(Parent::Envelope(envelope)) => envelope.take_as(bytes, record && !self.optional),
            None => Ok(()),
        };
        if record && above.is_err() {
            // Before the credit is returned: see `add_credit`.
            self.refused.store(true, Ordering::SeqCst);
            self.return_credit();
        }
        above
    }

    /// Up to `wanted` bytes charged at the levels above, never more than half of the room
    /// left at a level: never refused and never recorded as refused. What was taken (0
    /// above a root).
    fn take_above_up_to(&self, wanted: usize) -> usize {
        match &self.parent {
            Some(Parent::Server(shared)) => match self.take_credit(wanted) {
                from_credit if from_credit == wanted => wanted,
                from_credit => from_credit + shared.take_up_to(wanted - from_credit),
            },
            Some(Parent::Envelope(envelope)) => envelope.take_up_to(wanted),
            None => 0,
        }
    }

    /// `bytes` charged here and at every level above where every level has room for them, else
    /// nothing; never recorded as refused, never waiting for room, though it may wait for a
    /// shared level's lock, held across two atomic steps ([`SharedBudget`]): an optional
    /// charge (a vector's doubling beyond what it asks, [`hold::Charge::renew_up_to`]).
    /// Whether it was taken.
    pub(crate) fn try_take(&self, bytes: usize) -> bool {
        #[cfg(test)]
        calls::count();
        let mut used = self.taken.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = used.checked_add(bytes).filter(|&next| next <= self.limit) else {
                return false;
            };
            match self.taken.used.compare_exchange_weak(
                used,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.taken.peak.fetch_max(next, Ordering::Relaxed);
                    break;
                }
                Err(actual) => used = actual,
            }
        }
        let above = match &self.parent {
            Some(Parent::Server(shared)) => self.charge_server(shared, bytes).is_ok(),
            Some(Parent::Envelope(envelope)) => envelope.try_take(bytes),
            None => true,
        };
        if !above {
            self.taken.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        above
    }

    /// Up to `wanted` bytes charged here and at every level above, never more than half of
    /// the room left at a level: never refused and never recorded as refused, never
    /// waiting. What was taken. A [`Grant`]'s refill.
    pub(crate) fn take_up_to(&self, wanted: usize) -> usize {
        #[cfg(test)]
        calls::count();
        let take = take_half_of_room(&self.taken.used, &self.taken.peak, self.limit, wanted);
        if take == 0 {
            return 0;
        }
        let got = match &self.parent {
            Some(_) => self.take_above_up_to(take),
            None => take,
        };
        if got < take {
            self.taken.used.fetch_sub(take - got, Ordering::Relaxed);
        }
        got
    }

    /// How much spare the [`Grant`]s on this budget may hold together: none but below an
    /// envelope (a request's part), so the server holds nothing ahead once the operation
    /// holding the grants ends; 64 KiB, and no more than a 64th of the envelope's limit, so
    /// siblings below a small envelope don't starve one another; none where that would be
    /// under 1 KiB, and every charge stays exact. Each grant holds this over its operator's
    /// workers ([`Grant::with_workers`]). The declared slack: at an envelope (and through it
    /// at the server) at most its live parts times this.
    fn grant_cap(&self) -> usize {
        const MOST: usize = 64 << 10;
        const LEAST: usize = 1 << 10;
        let cap = match &self.parent {
            Some(Parent::Envelope(envelope)) => MOST.min(envelope.limit() / 64),
            _ => 0,
        };
        if cap < LEAST { 0 } else { cap }
    }

    /// The refusal of `bytes` with `used` in use, recorded.
    fn refuse(&self, bytes: usize, used: usize) -> BudgetExceeded {
        // Before the credit is returned: see `add_credit`.
        self.refused.store(true, Ordering::SeqCst);
        self.return_credit();
        self.exceeded(bytes, used)
    }

    /// The refusal of `bytes` at this level with `used` in use.
    fn exceeded(&self, bytes: usize, used: usize) -> BudgetExceeded {
        BudgetExceeded {
            limit: self.limit,
            requested: bytes,
            used,
            shared: false,
            unread: false,
            for_held: false,
            rows: None,
        }
    }

    /// Whether a charge ever failed, here or above: what was computed under this budget
    /// may be limited by it (a request's own limit is no fact about the data, so a result
    /// it limited isn't published beyond the request).
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::Relaxed)
    }

    pub fn release(&self, bytes: usize) {
        let _released = self.give(bytes);
        #[cfg(any(test, feature = "measure"))]
        crate::measure::released(self, _released);
    }

    /// [`Self::release`] here and above, unseen by a measurement; what was released.
    fn give(&self, bytes: usize) -> usize {
        let bytes = self.give_own(bytes);
        self.release_above(bytes);
        bytes
    }

    /// Up to `bytes` released at this level only: what was released.
    fn give_own(&self, bytes: usize) -> usize {
        #[cfg(test)]
        calls::count();
        let bytes = bytes.min(self.used());
        self.taken.used.fetch_sub(bytes, Ordering::Relaxed);
        bytes
    }

    fn release_above(&self, bytes: usize) {
        match &self.parent {
            Some(Parent::Server(shared)) => self.release_server(shared, bytes),
            Some(Parent::Envelope(envelope)) => {
                envelope.give(bytes);
            }
            None => {}
        }
    }

    /// `bytes` charged at the server's budget `shared`: from this budget's credit as far as it
    /// covers them, writing nothing there; the rest charged there exactly, with a new credit
    /// of half the cap in the same charge where both fit, else alone. Refused as an exact
    /// charge of the rest is, the credit it drew on kept. (Half: what the request releases
    /// then fits the credit up to its cap, so a lookup's charge and release write nothing.)
    fn charge_server(&self, shared: &SharedBudget, bytes: usize) -> Result<(), Refused> {
        if !self.credits {
            return shared.charge(bytes);
        }
        let from_credit = self.take_credit(bytes);
        let rest = bytes - from_credit;
        if rest == 0 {
            return Ok(());
        }
        let cap = match self.credit_cap.load(Ordering::Relaxed) {
            CREDIT_UNSET => {
                let cap = credit_cap(shared);
                self.credit_cap.store(cap, Ordering::Relaxed);
                cap
            }
            cap => cap,
        };
        let new_credit = if self.refused() { 0 } else { cap / 2 };
        if new_credit > 0
            && let Some(with_credit) = rest.checked_add(new_credit)
            && shared.charge(with_credit).is_ok()
        {
            self.add_credit(shared, new_credit);
            return Ok(());
        }
        shared
            .charge(rest)
            .inspect_err(|_| self.add_credit(shared, from_credit))
    }

    /// `bytes` already charged at the server's budget `shared` added to this budget's credit:
    /// kept up to the cap, the rest released there; all of it released there once this
    /// budget is refused. So however many workers add at once, and whenever a refusal comes,
    /// the credit settles at most at the cap, and at nothing after a refusal: an adder checks
    /// the refusal after its addition, and a refusal is stored before its credit is
    /// returned, both in one order every thread sees ([`Ordering::SeqCst`]), so one of the
    /// two returns what was added.
    fn add_credit(&self, shared: &SharedBudget, bytes: usize) {
        #[cfg(test)]
        seam::before_credit();
        let cap = match self.credit_cap.load(Ordering::Relaxed) {
            CREDIT_UNSET => 0,
            cap => cap,
        };
        let mut credit = self.credit.fetch_add(bytes, Ordering::SeqCst) + bytes;
        while credit > cap {
            match self.credit.compare_exchange_weak(
                credit,
                cap,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    shared.release(credit - cap);
                    break;
                }
                Err(actual) => credit = actual,
            }
        }
        if self.refused.load(Ordering::SeqCst) {
            self.return_credit();
        }
    }

    /// Up to `wanted` bytes taken from this budget's credit: what was taken.
    fn take_credit(&self, wanted: usize) -> usize {
        let mut credit = self.credit.load(Ordering::Relaxed);
        loop {
            let take = credit.min(wanted);
            if take == 0 {
                return 0;
            }
            match self.credit.compare_exchange_weak(
                credit,
                credit - take,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return take,
                Err(actual) => credit = actual,
            }
        }
    }

    /// `bytes` released at the server's budget `shared`: into this budget's credit, and what
    /// the credit then holds beyond its cap (all of it once refused) released there.
    fn release_server(&self, shared: &SharedBudget, bytes: usize) {
        if !self.credits {
            shared.release(bytes);
            return;
        }
        self.add_credit(shared, bytes);
    }

    /// This budget's credit at the server's budget, unused: charged there, not here.
    fn credit(&self) -> usize {
        self.credit.load(Ordering::Relaxed)
    }

    /// Its credit returned to the server's budget: when it ends, and at a refusal, so that
    /// near the limit a refused request holds nothing it doesn't use (it charges exactly
    /// from then on); and by a holder done with it before it ends (an answer whose client
    /// stopped reading, kept only until its connection goes). A later charge takes a credit
    /// anew.
    pub fn return_credit(&self) {
        if let Some(Parent::Server(shared)) = &self.parent {
            let credit = self.credit.swap(0, Ordering::SeqCst);
            if credit > 0 {
                shared.release(credit);
            }
        }
    }

    /// The envelope this budget is a part of, if it is one: a measurement of the envelope
    /// counts its parts' charges ([`crate::measure`]).
    #[cfg(any(test, feature = "measure"))]
    pub(crate) fn above(&self) -> Option<&Budget> {
        match &self.parent {
            Some(Parent::Envelope(envelope)) => Some(envelope),
            _ => None,
        }
    }

    /// Bytes that may still be charged: the own rest, and no more than the levels above
    /// have left.
    pub fn remaining(&self) -> usize {
        self.room().unwrap_or(0)
    }

    /// [`Self::remaining`], or why it can't be known: the process's lazy limit above can't
    /// be read ([`SharedBudget::lazy`]); then nothing may be charged.
    pub fn room(&self) -> Result<usize, Unread> {
        let own = self.limit.saturating_sub(self.used());
        match &self.parent {
            Some(Parent::Server(shared)) => {
                Ok(own.min(shared.room()?.saturating_add(self.credit())))
            }
            Some(Parent::Envelope(envelope)) => Ok(own.min(envelope.room()?)),
            None => Ok(own),
        }
    }

    pub fn used(&self) -> usize {
        self.taken.used.load(Ordering::Relaxed)
    }

    /// The spare this budget's live [`Grant`]s hold, charged here and above beyond their
    /// items: at most this (it follows each grant's refills, give-backs and end, not its
    /// items, so items drawn from a spare since leave it higher), 0 once they have ended.
    pub fn ahead(&self) -> usize {
        self.taken.ahead.load(Ordering::Relaxed)
    }

    /// The highest amount in use at any time.
    pub fn peak(&self) -> usize {
        self.taken.peak.load(Ordering::Relaxed)
    }

    /// The one limit a refusal within this budget may be told by, from configuration
    /// alone, whatever refused it and whatever else is held: the first finite limit of
    /// this budget and the envelopes it is a part of, else of the shared levels above
    /// ([`SharedBudget::configured_limit`]); with whether it is a shared one. `None` where
    /// no level has one that can be told.
    pub fn configured_limit(&self) -> (Option<usize>, bool) {
        if self.limit != usize::MAX {
            return (Some(self.limit), false);
        }
        match &self.parent {
            Some(Parent::Envelope(envelope)) => envelope.configured_limit(),
            Some(Parent::Server(shared)) => (shared.configured_limit(), true),
            None => (None, false),
        }
    }

    /// Whether the rest is the server's and not the request's own (for the error message).
    pub fn bounded_by_shared(&self) -> bool {
        let own = self.limit.saturating_sub(self.used());
        match &self.parent {
            Some(Parent::Server(shared)) => shared.remaining().saturating_add(self.credit()) < own,
            Some(Parent::Envelope(envelope)) => {
                envelope.remaining() < own && envelope.bounded_by_shared()
            }
            None => false,
        }
    }
}

impl Drop for Budget {
    /// A part or request that ends, with a result or an error, holds nothing of the
    /// budgets above it.
    fn drop(&mut self) {
        let used = self.used();
        self.release_above(used);
        // An envelope's credit goes back with it, unused.
        self.return_credit();
        #[cfg(any(test, feature = "measure"))]
        crate::measure::released(self, used);
    }
}

/// Bytes charged to a budget that outlive the operation which charged them: released when
/// the reservation drops, however its holder ends. `B` borrows or shares the budget.
///
/// A measurement (`crate::measure`) tells reservations apart: it counts the charges and
/// releases of those made while it runs, and of no other.
#[derive(Debug)]
pub struct Reservation<B: Deref<Target = Budget> = Arc<Budget>> {
    budget: B,
    bytes: usize,
    /// The measurements' generation it was made in ([`crate::measure`]).
    #[cfg(any(test, feature = "measure"))]
    tag: u64,
}

impl<B: Deref<Target = Budget>> Reservation<B> {
    pub fn new(budget: B) -> Self {
        Self {
            budget,
            bytes: 0,
            #[cfg(any(test, feature = "measure"))]
            tag: crate::measure::tag(),
        }
    }

    /// Takes over `bytes` already charged to `budget` (by [`Budget::charge`]).
    pub fn adopt(budget: B, bytes: usize) -> Self {
        let mut held = Self::new(budget);
        held.bytes = bytes;
        #[cfg(any(test, feature = "measure"))]
        {
            crate::measure::reserved(&held.budget, held.tag, bytes);
            crate::measure::released(&held.budget, bytes);
        }
        held
    }

    /// Reserves `bytes` more, or fails without reserving anything. Nothing, it reserves
    /// without a call up the budget's levels: an empty table's charge, resize and release cost
    /// nothing (D16-039's timing: three such calls an empty scan, NOT EXISTS ×1.06).
    pub fn charge(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        if bytes == 0 {
            return Ok(());
        }
        let Some(total) = self.bytes.checked_add(bytes) else {
            return Err(self.budget.refuse(bytes, self.budget.used()));
        };
        self.budget.take(bytes)?;
        self.bytes = total;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::reserved(&self.budget, self.tag, bytes);
        Ok(())
    }

    /// [`Self::charge`] with no refusal recorded, on the budget or above: for a charge of work
    /// that runs again where it is refused ([`crate::Finish::charge`]), or that its caller then
    /// does another way in less room. Its own method, so the ordinary charge carries no choice
    /// of whether to record.
    pub fn charge_unrecorded(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        if bytes == 0 {
            return Ok(());
        }
        let Some(total) = self.bytes.checked_add(bytes) else {
            return Err(self.budget.exceeded(bytes, self.budget.used()));
        };
        self.budget.take_as(bytes, false)?;
        self.bytes = total;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::reserved(&self.budget, self.tag, bytes);
        Ok(())
    }

    /// Returns up to `bytes` of this reservation to the budget.
    pub fn release(&mut self, bytes: usize) {
        let bytes = bytes.min(self.bytes);
        // Nothing released, no call up the levels (a reservation dropped empty, after
        // [`Self::transfer`] too).
        if bytes == 0 {
            return;
        }
        let _released = self.budget.give(bytes);
        self.bytes -= bytes;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::unreserved(&self.budget, self.tag, _released);
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Holds exactly `bytes`: charges the growth or returns the rest. A failed charge
    /// leaves what it held.
    pub fn resize(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        match bytes.checked_sub(self.bytes) {
            Some(more) => self.charge(more),
            None => {
                self.release(self.bytes - bytes);
                Ok(())
            }
        }
    }

    /// Holds `bytes` in place of what it held, as a reservation made now: they are charged,
    /// and what it held is handed back as a reservation of its own, released when that
    /// drops. Until then both are held, as a reallocation holds the old block and the new.
    /// A refusal changes nothing.
    fn renew(&mut self, bytes: usize) -> Result<Reservation<&Budget>, BudgetExceeded> {
        self.budget.take(bytes)?;
        let old = Reservation {
            budget: &*self.budget,
            bytes: std::mem::replace(&mut self.bytes, bytes),
            #[cfg(any(test, feature = "measure"))]
            tag: std::mem::replace(&mut self.tag, crate::measure::tag()),
        };
        #[cfg(any(test, feature = "measure"))]
        crate::measure::reserved(old.budget, self.tag, bytes);
        Ok(old)
    }

    /// Takes over `other`'s bytes, charged to the same budget: this reservation releases
    /// them with its own.
    ///
    /// # Panics
    /// If `other` is a reservation on another budget.
    pub fn absorb(&mut self, mut other: Reservation<B>) {
        assert!(
            std::ptr::eq(&*self.budget, &*other.budget),
            "absorb: a reservation on another budget"
        );
        let bytes = std::mem::take(&mut other.bytes);
        // To a measurement the bytes stay covered throughout: nothing moves
        // between equal tags, and otherwise the new cover comes before the old one goes.
        #[cfg(any(test, feature = "measure"))]
        {
            if self.tag != other.tag {
                crate::measure::reserved(&self.budget, self.tag, bytes);
                crate::measure::unreserved(&other.budget, other.tag, bytes);
            }
        }
        self.bytes += bytes;
    }

    /// The bytes, held on `part` from now on: another part of the same envelope, without a limit
    /// of its own. The envelope and the levels above it hold them throughout, so no use or peak
    /// there changes and nothing can refuse the move.
    ///
    /// # Panics
    /// If the two aren't parts of one envelope, or `part` has a limit.
    pub fn moved_to<C: Deref<Target = Budget>>(mut self, part: C) -> Reservation<C> {
        let siblings = match (&self.budget.parent, &part.parent) {
            (Some(Parent::Envelope(from)), Some(Parent::Envelope(to))) => {
                Arc::ptr_eq(&from.0, &to.0)
            }
            _ => false,
        };
        assert!(
            siblings && part.limit == usize::MAX,
            "moved_to: not a sibling part"
        );
        let mut moved = Reservation::new(part);
        moved.bytes = std::mem::take(&mut self.bytes);
        let taken = moved.budget.take_own(moved.bytes, false);
        taken.expect("a part without a limit");
        self.budget.give_own(moved.bytes);
        // Covered throughout, as in [`Self::absorb`].
        #[cfg(any(test, feature = "measure"))]
        {
            moved.tag = self.tag;
            crate::measure::reserved(&moved.budget, moved.tag, moved.bytes);
            crate::measure::unreserved(&self.budget, self.tag, moved.bytes);
        }
        moved
    }

    /// Hands the bytes to a holder that releases them itself (with [`Budget::release`]);
    /// nothing is released.
    pub fn transfer(mut self) -> usize {
        let bytes = std::mem::take(&mut self.bytes);
        #[cfg(any(test, feature = "measure"))]
        {
            crate::measure::charged(&self.budget, bytes);
            crate::measure::unreserved(&self.budget, self.tag, bytes);
        }
        bytes
    }
}

impl<B: Deref<Target = Budget>> Drop for Reservation<B> {
    fn drop(&mut self) {
        self.release(self.bytes);
    }
}

/// Bytes charged one item at a time (an aggregate's values, ORDER BY's computed keys,
/// CONSTRUCT's triples) from spare the grant holds charged at every level: an item within
/// it costs one local subtraction, no atomic, no call up the levels (the executor memory
/// stack's timing: a shared atomic per item cost GROUP_CONCAT up to x1.94 in parallel
/// workers). Past the spare the item is charged exactly ([`Budget`]'s `take`, refused and
/// recorded where it doesn't fit), then the spare refilled with `Budget::take_up_to`:
/// never refused, never recorded as refused, never more than half of what a level has
/// left, never waiting. Nothing is shared between grants, so nothing races. The owner of
/// the budget types ruled this shape (3 Nov); a `Grant` is the executor's one way to
/// charge items.
///
/// A grant's spare is at most its budget's `Budget::grant_cap` divided by the workers
/// its operator runs on, none where that is under 1 KiB: an envelope's part holds at most
/// one cap of spare across the grants live on it at once (a grant held across a rayon
/// `join` may have a stolen sibling's grant live on the same thread, so the bound is per
/// concurrently live grant). The spare is the declared slack at the part and above.
#[derive(Debug)]
pub struct Grant<B: Deref<Target = Budget> = Arc<Budget>> {
    budget: B,
    /// What the grant's items hold, charged at every level.
    own: usize,
    /// Charged at every level beyond `own`: room for the next items.
    spare: usize,
    /// What it counts in its budget's [`Budget::ahead`]: `spare` as of its last refill,
    /// give-back or end (items drawn from the spare don't touch it).
    counted: usize,
    cap: usize,
    /// The measurements' generation it was made in ([`crate::measure`]).
    #[cfg(any(test, feature = "measure"))]
    tag: u64,
}

impl<B: Deref<Target = Budget>> Grant<B> {
    /// A grant for an operator running on the global pool's threads.
    pub fn new(budget: B) -> Self {
        Self::with_workers(budget, rayon::current_num_threads())
    }

    /// A grant for an operator running on `workers` threads, each with a grant of its own.
    pub fn with_workers(budget: B, workers: usize) -> Self {
        const LEAST: usize = 1 << 10;
        let cap = budget.grant_cap() / workers.max(1);
        Self {
            budget,
            own: 0,
            spare: 0,
            counted: 0,
            cap: if cap < LEAST { 0 } else { cap },
            #[cfg(any(test, feature = "measure"))]
            tag: crate::measure::tag(),
        }
    }

    /// Charges `bytes`, or fails without charging anything: from the spare, a local
    /// subtraction; past it the rest charged exactly at every level (refused there as any
    /// charge), then a refill.
    pub fn take(&mut self, bytes: usize) -> Result<(), BudgetExceeded> {
        if let Some(left) = self.spare.checked_sub(bytes) {
            self.spare = left;
        } else {
            self.budget.take(bytes - self.spare)?;
            self.set_spare(0);
            if self.cap > 0 {
                let got = self.budget.take_up_to(self.cap);
                self.set_spare(got);
            }
        }
        self.own += bytes;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::reserved(&self.budget, self.tag, bytes);
        Ok(())
    }

    /// Up to `wanted` more bytes for its items (a whole number of `unit`s), without refusal:
    /// from its spare first, then the rest whole where every level has room for it
    /// ([`Budget::try_take`]), else as far as half of the room left at a level allows
    /// ([`Budget::take_up_to`]); never refused nor recorded as refused. What it took
    /// ([`Share`]'s optional growth).
    fn take_up_to(&mut self, wanted: usize, unit: usize) -> usize {
        // Within the spare (a small buffer's growth, nothing wanted included): a subtraction.
        if wanted <= self.spare {
            self.spare -= wanted;
            self.own += wanted;
            #[cfg(any(test, feature = "measure"))]
            crate::measure::reserved(&self.budget, self.tag, wanted);
            return wanted;
        }
        let unit = unit.max(1);
        let from_spare = wanted.min(self.spare) / unit * unit;
        self.spare -= from_spare;
        let rest = wanted - from_spare;
        let above = match rest {
            0 => 0,
            rest if self.budget.try_take(rest) => rest,
            rest => {
                let above = self.budget.take_up_to(rest);
                // Whole units: the part of one returned at once.
                let part = above % unit;
                if part > 0 {
                    self.budget.give(part);
                }
                above - part
            }
        };
        let got = from_spare + above;
        self.own += got;
        #[cfg(any(test, feature = "measure"))]
        crate::measure::reserved(&self.budget, self.tag, got);
        got
    }

    /// Gives up to `bytes` back: kept as spare up to the cap, the rest released at every
    /// level.
    pub fn give_back(&mut self, bytes: usize) {
        let bytes = bytes.min(self.own);
        if bytes == 0 {
            return;
        }
        self.own -= bytes;
        let kept = bytes.min(self.cap.saturating_sub(self.spare));
        if kept < bytes {
            self.budget.give(bytes - kept);
        }
        self.set_spare(self.spare + kept);
        #[cfg(any(test, feature = "measure"))]
        crate::measure::unreserved(&self.budget, self.tag, bytes);
    }

    /// What the grant holds charged: its items'.
    pub fn bytes(&self) -> usize {
        self.own
    }

    /// What is released once the grant ends: its items' charge and its spare.
    pub fn bytes_with_spare(&self) -> usize {
        self.own + self.spare
    }

    /// The spare set to `spare`, its budget's [`Budget::ahead`] following: one atomic, at a
    /// refill, a give-back or the end, never per item.
    fn set_spare(&mut self, spare: usize) {
        self.spare = spare;
        if spare > self.counted {
            self.budget
                .taken
                .ahead
                .fetch_add(spare - self.counted, Ordering::Relaxed);
        } else if spare < self.counted {
            self.budget
                .taken
                .ahead
                .fetch_sub(self.counted - spare, Ordering::Relaxed);
        }
        self.counted = spare;
    }

    /// The spare released at every level.
    fn release_ahead(&mut self) {
        let spare = self.spare;
        self.set_spare(0);
        if spare > 0 {
            self.budget.give(spare);
        }
    }

    /// Releases everything: its items' charge and its spare.
    pub fn trim(&mut self) {
        let own = std::mem::take(&mut self.own);
        if own > 0 {
            self.budget.give(own);
            #[cfg(any(test, feature = "measure"))]
            crate::measure::unreserved(&self.budget, self.tag, own);
        }
        self.release_ahead();
    }

    /// Hands `bytes` of its items' charge (one [`Share`]'s) to a holder that releases them
    /// itself (with [`Budget::release`]): they stay charged at every level, and are no longer
    /// the grant's; nothing is released.
    fn hand_off(&mut self, bytes: usize) {
        let bytes = bytes.min(self.own);
        self.own -= bytes;
        #[cfg(any(test, feature = "measure"))]
        {
            crate::measure::charged(&self.budget, bytes);
            crate::measure::unreserved(&self.budget, self.tag, bytes);
        }
    }

    /// Hands its items' charge to a holder that releases it itself (with
    /// [`Budget::release`]); the spare is released.
    pub fn transfer(mut self) -> usize {
        self.release_ahead();
        let bytes = std::mem::take(&mut self.own);
        #[cfg(any(test, feature = "measure"))]
        {
            crate::measure::charged(&self.budget, bytes);
            crate::measure::unreserved(&self.budget, self.tag, bytes);
        }
        bytes
    }
}

impl<B: Deref<Target = Budget> + Clone> Grant<B> {
    /// Its items' charge as a [`Reservation`] on the same budget (to [`Reservation::absorb`]
    /// into another); the spare is released.
    pub fn into_reservation(mut self) -> Reservation<B> {
        self.release_ahead();
        let bytes = std::mem::take(&mut self.own);
        Reservation {
            budget: self.budget.clone(),
            bytes,
            #[cfg(any(test, feature = "measure"))]
            tag: self.tag,
        }
    }
}

impl<B: Deref<Target = Budget>> Drop for Grant<B> {
    fn drop(&mut self) {
        self.trim();
    }
}

/// What holds a charged buffer's charge ([`Charged`], [`crate::ChargedMap`]): a
/// [`Reservation`] on a budget, or a [`Share`] of a [`Pool`]. Its methods are the buffers'
/// own: each takes a token only this crate makes, so nothing but a buffer's growth, its
/// drop and its hand-over ([`Reservation::transfer`], [`Share::transfer`]) changes what a
/// buffer is charged (8 Nov: a path bag's charge
/// kept beside its vector by hand disagreed with it at a new site six times over).
pub trait Hold: hold::Charge {}

impl<B: Deref<Target = Budget>> Hold for Reservation<B> {}

impl<B: Deref<Target = Budget>> Hold for Share<'_, B> {}

/// [`Hold`]'s methods, sealed: each takes a [`hold::Token`], which only this crate can make.
pub mod hold {
    use super::BudgetExceeded;

    /// Made only in this crate: a [`Charge`] method can't be called from outside it.
    #[derive(Clone, Copy)]
    pub struct Token(());

    pub(crate) const TOKEN: Token = Token(());

    pub trait Charge {
        /// What holds the old bytes while a buffer moves: released when it drops.
        type Old<'a>
        where
            Self: 'a;

        /// The bytes held.
        fn held(&self, _: Token) -> usize;

        /// Holds `bytes` in place of what it held, as a charge made now: they are charged,
        /// and what it held is handed back, released when that drops. Until then both are
        /// held, as a reallocation holds the old block and the new. A refusal changes nothing.
        fn renew(&mut self, _: Token, bytes: usize) -> Result<Self::Old<'_>, BudgetExceeded>;

        /// [`Self::renew`] to at least `least` bytes and at most `most`, in whole `unit`s:
        /// `least` charged exactly (refused, and recorded as refused, where it doesn't fit),
        /// the rest never refused nor recorded: whole where every level has room for it
        /// (`super::Budget::try_take`), else no more than half of the room left at a level
        /// (`super::Budget::take_up_to`'s rule, which leaves siblings room). What it holds
        /// then, with the old bytes' holder. A refusal changes nothing.
        fn renew_up_to(
            &mut self,
            _: Token,
            least: usize,
            most: usize,
            unit: usize,
        ) -> Result<(Self::Old<'_>, usize), BudgetExceeded>;

        /// What it holds beyond `bytes` released (an upper bound trimmed to what was
        /// allocated). Never refused.
        fn trim(&mut self, _: Token, bytes: usize);

        /// The refusal of a size no buffer can hold.
        fn too_large(&self, _: Token) -> BudgetExceeded;
    }
}

/// Test-only: a pause on one thread between a growing vector's exact charge and its
/// optional one, where a sibling's growth can come
/// between them.
#[cfg(test)]
pub(crate) mod growing {
    use std::cell::RefCell;

    type Pause = Box<dyn Fn()>;

    thread_local! {
        static PAUSE: RefCell<Option<Pause>> = const { RefCell::new(None) };
    }

    /// `pause` runs at this thread's next growth, once.
    pub(crate) fn pause_with(pause: impl Fn() + 'static) {
        PAUSE.with(|slot| *slot.borrow_mut() = Some(Box::new(pause)));
    }

    pub(crate) fn pause() {
        if let Some(pause) = PAUSE.with(|slot| slot.borrow_mut().take()) {
            pause();
        }
    }
}

use hold::{Charge, TOKEN};

impl<B: Deref<Target = Budget>> Charge for Reservation<B> {
    type Old<'a>
        = Reservation<&'a Budget>
    where
        Self: 'a;

    fn held(&self, _: hold::Token) -> usize {
        self.bytes
    }

    fn renew(&mut self, _: hold::Token, bytes: usize) -> Result<Self::Old<'_>, BudgetExceeded> {
        Reservation::renew(self, bytes)
    }

    fn renew_up_to(
        &mut self,
        _: hold::Token,
        least: usize,
        most: usize,
        unit: usize,
    ) -> Result<(Self::Old<'_>, usize), BudgetExceeded> {
        self.budget.take(least)?;
        #[cfg(test)]
        growing::pause();
        let wanted = most.saturating_sub(least);
        let extra = match wanted == 0 || self.budget.try_take(wanted) {
            true => wanted,
            false => {
                let extra = self.budget.take_up_to(wanted);
                // Whole units: the part of one returned at once.
                let part = extra % unit.max(1);
                if part > 0 {
                    self.budget.give(part);
                }
                extra - part
            }
        };
        let held = least + extra;
        let old = Reservation {
            budget: &*self.budget,
            bytes: std::mem::replace(&mut self.bytes, held),
            #[cfg(any(test, feature = "measure"))]
            tag: std::mem::replace(&mut self.tag, crate::measure::tag()),
        };
        #[cfg(any(test, feature = "measure"))]
        crate::measure::reserved(old.budget, self.tag, held);
        Ok((old, held))
    }

    fn trim(&mut self, _: hold::Token, bytes: usize) {
        if self.bytes > bytes {
            self.release(self.bytes - bytes);
        }
    }

    fn too_large(&self, _: hold::Token) -> BudgetExceeded {
        self.budget.refuse(usize::MAX, self.budget.used())
    }
}

/// One thread's [`Grant`], which the buffers of one operation draw from together (a path
/// evaluator's bags, unions and columns): each holds its part as a [`Share`], so a small
/// buffer's growth comes from the grant's spare, a local subtraction, with no call up the
/// budget's levels (the executor memory stack's timings: an atomic per item or per node
/// cost up to x1.94 in parallel workers). Not `Sync`: one thread's. Its buffers borrow it,
/// so every one is freed, and its share given back, before the pool's grant releases what
/// it holds.
#[derive(Debug)]
pub struct Pool<B: Deref<Target = Budget> = Arc<Budget>>(std::cell::RefCell<Grant<B>>);

impl<B: Deref<Target = Budget>> Pool<B> {
    /// A pool for an operation on the global pool's threads ([`Grant::new`]).
    pub fn new(budget: B) -> Self {
        Self(std::cell::RefCell::new(Grant::new(budget)))
    }

    /// Whether its grant draws from `budget`.
    pub fn is_on(&self, budget: &Budget) -> bool {
        std::ptr::eq(&*self.0.borrow().budget, budget)
    }
}

/// What one buffer holds of a [`Pool`]'s grant: charged at every level of the pool's
/// budget, given back to the grant when it drops. It has no method that changes its
/// bytes: only its buffer's growth does ([`Hold`]).
#[derive(Debug)]
pub struct Share<'p, B: Deref<Target = Budget> = Arc<Budget>> {
    pool: &'p Pool<B>,
    bytes: usize,
}

impl<'p, B: Deref<Target = Budget>> Share<'p, B> {
    /// Nothing of `pool` held yet, for a buffer to grow.
    pub(crate) fn empty(pool: &'p Pool<B>) -> Self {
        Self { pool, bytes: 0 }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Hands the bytes to a holder that releases them itself (with [`Budget::release`]),
    /// out of the pool's grant: nothing is released.
    pub fn transfer(mut self) -> usize {
        let bytes = std::mem::take(&mut self.bytes);
        self.pool.0.borrow_mut().hand_off(bytes);
        bytes
    }
}

impl<'p, B: Deref<Target = Budget>> Charge for Share<'p, B> {
    type Old<'a>
        = Share<'p, B>
    where
        Self: 'a;

    fn held(&self, _: hold::Token) -> usize {
        self.bytes
    }

    fn renew(&mut self, _: hold::Token, bytes: usize) -> Result<Self::Old<'_>, BudgetExceeded> {
        self.pool.0.borrow_mut().take(bytes)?;
        Ok(Share {
            pool: self.pool,
            bytes: std::mem::replace(&mut self.bytes, bytes),
        })
    }

    fn renew_up_to(
        &mut self,
        _: hold::Token,
        least: usize,
        most: usize,
        unit: usize,
    ) -> Result<(Self::Old<'_>, usize), BudgetExceeded> {
        let held = {
            let mut grant = self.pool.0.borrow_mut();
            grant.take(least)?;
            least + grant.take_up_to(most.saturating_sub(least), unit)
        };
        let old = Share {
            pool: self.pool,
            bytes: std::mem::replace(&mut self.bytes, held),
        };
        Ok((old, held))
    }

    fn trim(&mut self, _: hold::Token, bytes: usize) {
        if self.bytes > bytes {
            self.pool.0.borrow_mut().give_back(self.bytes - bytes);
            self.bytes = bytes;
        }
    }

    fn too_large(&self, _: hold::Token) -> BudgetExceeded {
        let grant = self.pool.0.borrow();
        grant.budget.refuse(usize::MAX, grant.budget.used())
    }
}

impl<B: Deref<Target = Budget>> Drop for Share<'_, B> {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.pool.0.borrow_mut().give_back(self.bytes);
        }
    }
}

/// A vector whose memory is charged before it is allocated, to a budget ([`ChargedVec`]) or
/// to a [`Pool`]. Every change of its capacity takes one path (`Charged::set_capacity`):
/// the new capacity is charged first, beside the old (a reallocation holds both while it
/// moves the items), then allocated, then the old capacity released; one there is no room
/// for fails without allocating. It never holds more than it was charged, however a call
/// ends: what it lends a writer ([`Charged::fill`]) can't grow it. Dropped, it frees the
/// items, then releases their charge; [`Charged::into_parts`] hands the items out with
/// their charge, whose holder hands the bytes on ([`Reservation::transfer`],
/// [`Share::transfer`]) to a table that counts them, never released and charged again.
#[derive(Debug)]
pub struct Charged<T, H: Hold = Reservation> {
    /// Before `held`: fields drop in order, the items first.
    items: Vec<T>,
    /// Exactly `items`' capacity in bytes.
    held: H,
}

/// A [`Charged`] vector on a budget.
pub type ChargedVec<T, B = Arc<Budget>> = Charged<T, Reservation<B>>;

impl<T, B: Deref<Target = Budget>> Charged<T, Reservation<B>> {
    pub fn new(budget: B) -> Self {
        Self::empty(Reservation::new(budget))
    }

    /// Room for `capacity` items, reserved first.
    pub fn with_capacity(budget: B, capacity: usize) -> Result<Self, BudgetExceeded> {
        let mut vec = Self::new(budget);
        vec.reserve_exact(capacity)?;
        Ok(vec)
    }

    /// [`Self::with_capacity`] with no refusal recorded, on the budget or above
    /// ([`Reservation::charge_unrecorded`]): a finish's vector
    /// ([`crate::Finish::vec_with_capacity`]).
    pub(crate) fn with_capacity_unrecorded(
        budget: B,
        capacity: usize,
    ) -> Result<Self, BudgetExceeded> {
        let mut vec = Self::new(budget);
        let Some(bytes) = Self::bytes(capacity) else {
            let budget = &vec.held.budget;
            return Err(budget.exceeded(usize::MAX, budget.used()));
        };
        vec.held.charge_unrecorded(bytes)?;
        vec.items.reserve_exact(capacity);
        debug_assert_eq!(Self::bytes(vec.items.capacity()), Some(bytes));
        Ok(vec)
    }

    /// `items`, at most `bound` of them: the room for `bound` reserved first.
    pub fn collect(
        budget: B,
        bound: usize,
        items: impl IntoIterator<Item = T>,
    ) -> Result<Self, BudgetExceeded> {
        let mut vec = Self::with_capacity(budget, bound)?;
        vec.extend_bounded(bound, items)?;
        Ok(vec)
    }
}

impl<'p, T, B: Deref<Target = Budget>> Charged<T, Share<'p, B>> {
    /// An empty vector drawing from `pool`.
    pub fn in_pool(pool: &'p Pool<B>) -> Self {
        Self::empty(Share::empty(pool))
    }

    /// Room for `capacity` items, drawn from `pool` first.
    pub fn with_capacity_in(pool: &'p Pool<B>, capacity: usize) -> Result<Self, BudgetExceeded> {
        let mut vec = Self::in_pool(pool);
        vec.reserve_exact(capacity)?;
        Ok(vec)
    }
}

impl<T, H: Hold> Charged<T, H> {
    fn empty(held: H) -> Self {
        debug_assert_eq!(held.held(TOKEN), 0);
        Self {
            items: Vec::new(),
            held,
        }
    }

    /// `items`, made outside any budget (a producer that doesn't charge, such as a
    /// [`crate::graph`] closure), taken by this empty vector and their capacity charged now,
    /// after they were allocated; refused, they are freed and nothing is charged.
    ///
    /// # Panics
    /// If this vector has a capacity.
    pub fn adopt_vec(mut self, items: Vec<T>) -> Result<Self, BudgetExceeded> {
        assert_eq!(self.items.capacity(), 0, "adopt_vec: into an empty vector");
        let bytes = Self::bytes(items.capacity()).expect("a vector's capacity has a layout");
        drop(self.held.renew(TOKEN, bytes)?);
        self.items = items;
        Ok(self)
    }

    /// The bytes of `capacity` items, if a vector can hold them.
    fn bytes(capacity: usize) -> Option<usize> {
        std::alloc::Layout::array::<T>(capacity)
            .ok()
            .map(|layout| layout.size())
    }

    /// Room for `additional` more items: what is asked charged exactly (refused where it
    /// doesn't fit), and up to double the capacity as far as there is room, without refusal
    /// ([`hold::Charge::renew_up_to`]), beside the current capacity (a reallocation holds
    /// both).
    ///
    /// Grown by only what is asked, a vector near its limit reallocated at every push,
    /// copying all its items each time, until it was refused: pushes there cost copies
    /// quadratic in the vector's length. And
    /// a capacity chosen from a reading of the room, then charged exactly, was refused, and
    /// its budget recorded as refused, where a sibling's growth came between the reading and
    /// the charge although what was asked still fitted. Grown
    /// by what is asked, then doubled where that fits whole, else by no more than half of the
    /// room beyond (not half of the room alone: a vector that could double stopped short and
    /// was refused at its next growth, a column of 65,536 ending under 900 KiB), near the limit it grows
    /// a logarithmic number of times before it is refused, and it is refused only where what is
    /// asked has no room.
    pub fn reserve(&mut self, additional: usize) -> Result<(), BudgetExceeded> {
        let needed = self.needed(additional)?;
        if needed <= self.items.capacity() {
            return Ok(());
        }
        let size = std::mem::size_of::<T>();
        // At least std's first capacity (`Vec`'s: 8 items of a byte, 4 up to 1 KiB, else 1),
        // so a small bag grows once, not three times (the executor memory stack's
        // counts: a path from 2.7 million bound values makes a bag at each).
        let first = match size {
            1 => 8,
            2..=1024 => 4,
            _ => 1,
        };
        let doubled = needed
            .max(self.items.capacity().saturating_mul(2))
            .max(first);
        if size == 0 {
            return self.set_capacity(doubled);
        }
        let least = Self::bytes(needed).ok_or_else(|| self.held.too_large(TOKEN))?;
        let most = Self::bytes(doubled).unwrap_or(least);
        // Released when it drops: after the reallocation, or as an unwinding one ends.
        let (_old, held) = self.held.renew_up_to(TOKEN, least, most, size)?;
        let capacity = held / size;
        self.items.reserve_exact(capacity - self.items.len());
        debug_assert_eq!(Self::bytes(self.items.capacity()), Some(held));
        Ok(())
    }

    /// Room for exactly `additional` more items.
    pub fn reserve_exact(&mut self, additional: usize) -> Result<(), BudgetExceeded> {
        let needed = self.needed(additional)?;
        match needed <= self.items.capacity() {
            true => Ok(()),
            false => self.set_capacity(needed),
        }
    }

    /// The length with `additional` more items, if it can be counted.
    fn needed(&self, additional: usize) -> Result<usize, BudgetExceeded> {
        self.items
            .len()
            .checked_add(additional)
            .ok_or_else(|| self.held.too_large(TOKEN))
    }

    /// The one path that changes the capacity, to `capacity` items (at least the length):
    /// charged beside the old capacity, the vector reallocated, the old capacity released.
    /// A capacity no vector can hold is refused as one there is no room for.
    fn set_capacity(&mut self, capacity: usize) -> Result<(), BudgetExceeded> {
        let bytes = Self::bytes(capacity).ok_or_else(|| self.held.too_large(TOKEN))?;
        // Released when it drops: after the reallocation, or as an unwinding one ends.
        let _old = self.held.renew(TOKEN, bytes)?;
        if capacity > self.items.capacity() {
            self.items.reserve_exact(capacity - self.items.len());
        } else {
            self.items.shrink_to(capacity);
        }
        debug_assert_eq!(Self::bytes(self.items.capacity()), Some(bytes));
        Ok(())
    }

    pub fn push(&mut self, item: T) -> Result<(), BudgetExceeded> {
        if self.items.len() == self.items.capacity() {
            self.reserve(1)?;
        }
        self.items.push(item);
        Ok(())
    }

    /// `item` appended within the capacity already charged, with no budget call and no
    /// refusal to carry; `Err(item)` where there is no room, for the caller to grow first
    /// ([`Self::reserve`]). For a hot loop of one item an iteration: a [`Self::push`]'s
    /// `Result` there cost D16-039's group walk a 5 % rise in instructions on NOT EXISTS.
    #[inline]
    pub fn push_within(&mut self, item: T) -> Result<(), T> {
        if self.items.len() < self.items.capacity() {
            self.items.push(item);
            Ok(())
        } else {
            Err(item)
        }
    }

    pub fn extend_from_slice(&mut self, items: &[T]) -> Result<(), BudgetExceeded>
    where
        T: Clone,
    {
        self.reserve(items.len())?;
        self.items.extend_from_slice(items);
        Ok(())
    }

    /// `items` appended, at most `bound` of them (an iterator that may yield more is cut
    /// there): the room for `bound` reserved first.
    pub fn extend_bounded(
        &mut self,
        bound: usize,
        items: impl IntoIterator<Item = T>,
    ) -> Result<(), BudgetExceeded> {
        self.fill(bound, |room| {
            items
                .into_iter()
                .take(bound)
                .for_each(|item| room.push(item));
        })
    }

    /// `len` items, those past the current ones `value`'s clones.
    pub fn resize(&mut self, len: usize, value: T) -> Result<(), BudgetExceeded>
    where
        T: Clone,
    {
        self.reserve(len.saturating_sub(self.items.len()))?;
        self.items.resize(len, value);
        Ok(())
    }

    /// `fill` given room for `bound` more items, reserved first: for a writer that knows
    /// how many items it adds at most (a decoder that knows its bound). It can't grow the
    /// vector: an item past the room panics before anything is allocated.
    pub fn fill<R>(
        &mut self,
        bound: usize,
        fill: impl FnOnce(&mut Room<'_, T>) -> R,
    ) -> Result<R, BudgetExceeded> {
        Ok(fill(&mut self.room(bound)?))
    }

    /// The room [`Self::fill`] lends, for a writer of several vectors at once.
    pub fn room(&mut self, bound: usize) -> Result<Room<'_, T>, BudgetExceeded> {
        self.reserve(bound)?;
        Ok(Room(&mut self.items))
    }

    pub fn truncate(&mut self, len: usize) {
        self.items.truncate(len);
    }

    /// The capacity cut to the length, through the one path that changes it: the smaller
    /// capacity charged beside the old while the vector moves, then the old released. A
    /// refusal leaves the vector as it was.
    pub fn shrink_to_fit(&mut self) -> Result<(), BudgetExceeded> {
        match self.items.len() < self.items.capacity() {
            true => self.set_capacity(self.items.len()),
            false => Ok(()),
        }
    }

    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.items.retain(keep);
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn capacity(&self) -> usize {
        self.items.capacity()
    }

    /// The bytes held: the capacity's.
    pub fn charged(&self) -> usize {
        self.held.held(TOKEN)
    }

    /// The items, and the charge of their capacity, for a holder that keeps it until they
    /// are freed or hands it on with them.
    pub fn into_parts(self) -> (Vec<T>, H) {
        let Self { items, held } = self;
        (items, held)
    }
}

impl<T, H: Hold> Deref for Charged<T, H> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        &self.items
    }
}

impl<T, H: Hold> std::ops::DerefMut for Charged<T, H> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.items
    }
}

/// The room a [`Charged`] vector lends a writer ([`Charged::fill`]): items are added within
/// the capacity reserved, which it never grows.
#[derive(Debug)]
pub struct Room<'v, T>(&'v mut Vec<T>);

impl<T> Room<'_, T> {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Panics where no room is left.
    pub fn push(&mut self, item: T) {
        assert!(self.0.len() < self.0.capacity(), "past the room reserved");
        self.0.push(item);
    }

    /// Panics where there is no room for them.
    pub fn extend_from_slice(&mut self, items: &[T])
    where
        T: Clone,
    {
        assert!(
            items.len() <= self.0.capacity() - self.0.len(),
            "past the room reserved"
        );
        self.0.extend_from_slice(items);
    }

    /// `items` appended at once, as many as they say they are: one check of the room, not
    /// one an item ([`Self::push`]; a path's columns, made of millions of copies, paid one
    /// each). Panics where there is no room for them; items past the room, where an iterator
    /// yields more than it said, are cut there, never grow the vector.
    pub fn extend<I: IntoIterator<Item = T, IntoIter: ExactSizeIterator>>(&mut self, items: I) {
        let items = items.into_iter();
        let room = self.0.capacity() - self.0.len();
        assert!(items.len() <= room, "past the room reserved");
        // Taken at most `room`: an iterator longer than it says can't grow the vector.
        self.0.extend(items.take(room));
    }

    /// The room left, to be written; [`Self::set_len`] then takes what was written.
    pub fn spare_capacity_mut(&mut self) -> &mut [std::mem::MaybeUninit<T>] {
        self.0.spare_capacity_mut()
    }

    /// As [`Vec::set_len`].
    ///
    /// # Safety
    /// `len` is at most the capacity, and the items up to it are initialised.
    pub unsafe fn set_len(&mut self, len: usize) {
        // SAFETY: the caller's.
        unsafe { self.0.set_len(len) }
    }

    /// `n` items after the room's, the `i`-th `item(i)`, written in parallel: each worker
    /// writes a range of slots of its own, and the length is published once, after every
    /// item is written. If `item` panics anywhere, every item written (in any range) is
    /// dropped once, no slot not written is read, the room holds what it held, and the
    /// panic goes on. Panics where the room has fewer than `n` slots left.
    pub fn par_fill(&mut self, n: usize, item: impl Fn(usize) -> T + Sync)
    where
        T: Send,
    {
        use rayon::prelude::*;
        let len = self.0.len();
        assert!(n <= self.0.capacity() - len, "past the room reserved");
        // The only pointer to the slots: no reference to them is made until the length is
        // published.
        let slots = Slots(self.0.as_mut_ptr().wrapping_add(len));
        let part = n.div_ceil(4 * rayon::current_num_threads()).max(1);
        let written = (0..n.div_ceil(part))
            .into_par_iter()
            .map(|p| {
                let mut written = Written::new(slots, p * part);
                for i in p * part..(p * part + part).min(n) {
                    let value = item(i);
                    // SAFETY: (`Slots`) slot `i` is this range's, and not yet written.
                    unsafe { slots.0.add(i).write(value) };
                    written.len += 1;
                }
                written
            })
            // Adjacent ranges, in order: one range of every item, or, where a worker
            // panicked, the ranges written dropped as the panic unwinds.
            .reduce(|| Written::new(slots, 0), Written::join);
        debug_assert_eq!((written.start, written.len), (0, n));
        // Every slot written: the items are the vector's.
        std::mem::forget(written);
        // SAFETY: the `n` slots after the items are written, within the capacity.
        unsafe { self.0.set_len(len + n) };
    }

    /// [`Self::par_fill`] with items that can fail: the first `Err` stops the fill, every
    /// worker seeing it (one relaxed load per item) before its next item. Every worker is
    /// joined before it returns; on an error every item written is dropped once, the room
    /// holds what it held, and the error of the lowest index observed is returned (workers
    /// stopped early may skip lower items, so it needn't be the one a sequential fill would
    /// meet first). A panic is handled as in [`Self::par_fill`].
    pub fn try_par_fill<E: Send>(
        &mut self,
        n: usize,
        item: impl Fn(usize) -> Result<T, E> + Sync,
    ) -> Result<(), E>
    where
        T: Send,
    {
        use rayon::prelude::*;
        let len = self.0.len();
        assert!(n <= self.0.capacity() - len, "past the room reserved");
        // As in `par_fill`: the only pointer to the slots until the length is published.
        let slots = Slots(self.0.as_mut_ptr().wrapping_add(len));
        let part = n.div_ceil(4 * rayon::current_num_threads()).max(1);
        let failed = AtomicBool::new(false);
        // One token per range, with the range's error: ranges stopped early aren't adjacent,
        // so the tokens are kept apart, at most a few per worker.
        let ranges: Vec<FillRange<T, E>> = (0..n.div_ceil(part))
            .into_par_iter()
            .map(|p| {
                let mut written = Written::new(slots, p * part);
                for i in p * part..(p * part + part).min(n) {
                    if failed.load(Ordering::Relaxed) {
                        break;
                    }
                    match item(i) {
                        Ok(value) => {
                            // SAFETY: (`Slots`) slot `i` is this range's, and not yet written.
                            unsafe { slots.0.add(i).write(value) };
                            written.len += 1;
                        }
                        Err(error) => {
                            failed.store(true, Ordering::Relaxed);
                            return (written, Some((i, error)));
                        }
                    }
                }
                (written, None)
            })
            .collect();
        let mut first: Option<(usize, E)> = None;
        let mut complete = Vec::with_capacity(ranges.len());
        for (written, error) in ranges {
            complete.push(written);
            if let Some((i, error)) = error
                && first.as_ref().is_none_or(|(at, _)| i < *at)
            {
                first = Some((i, error));
            }
        }
        if let Some((_, error)) = first {
            // Dropping the tokens drops what each range wrote, once.
            drop(complete);
            return Err(error);
        }
        // No error, so no range stopped: one range of every item, in order.
        let written = complete
            .into_iter()
            .fold(Written::new(slots, 0), Written::join);
        assert_eq!((written.start, written.len), (0, n), "every slot written");
        std::mem::forget(written);
        // SAFETY: the `n` slots after the items are written, within the capacity.
        unsafe { self.0.set_len(len + n) };
        Ok(())
    }

    /// Parts of `lengths[i]` items after the room's, in order, part `i` written by
    /// `fill(i, part)`, the parts in parallel, each by one task through a [`Part`] that can't
    /// go past its slots: for a writer whose items come in runs of known lengths (a
    /// closure's pairs, component by component), written in place, with no second copy.
    /// The first error (by part) is returned and nothing is published: the room holds what
    /// it held (items are `Copy`: what was written needs no drop). Panics where the room
    /// has fewer slots than the parts, or a part that returns `Ok` is short, before
    /// publishing. Its bookkeeping, a slot range and a result a part, is uncharged: the
    /// caller bounds the parts (the graph's closure: at most four a thread and one more).
    pub fn try_par_fill_parts<E: Send>(
        &mut self,
        lengths: &[usize],
        fill: impl Fn(usize, &mut Part<'_, T>) -> Result<(), E> + Sync,
    ) -> Result<(), E>
    where
        T: Copy + Send,
    {
        use rayon::prelude::*;
        let total = lengths
            .iter()
            .try_fold(0usize, |n, &len| n.checked_add(len))
            .expect("the parts' length is counted");
        let len = self.0.len();
        let spare = self.0.spare_capacity_mut();
        assert!(total <= spare.len(), "past the room reserved");
        // Disjoint slots, one run a part, tiling the first `total` spare slots in order.
        let mut slots = Vec::with_capacity(lengths.len());
        let mut rest = &mut spare[..total];
        for &part in lengths {
            let (head, tail) = rest.split_at_mut(part);
            slots.push(head);
            rest = tail;
        }
        let written: Vec<Result<usize, E>> = slots
            .into_par_iter()
            .enumerate()
            .map(|(i, slots)| {
                let mut part = Part { slots, len: 0 };
                fill(i, &mut part).map(|()| part.len)
            })
            .collect();
        for (written, &part) in written.into_iter().zip(lengths) {
            assert_eq!(written?, part, "a part left short");
        }
        // SAFETY: the parts' slots tile the `total` spare slots after the room's items, in
        // order (split above), and every part wrote all of its own, slot 0 up (a `Part`
        // writes only its next slot, and each returned exactly its length, asserted above):
        // the `total` slots after the items are initialised, within the capacity.
        unsafe { self.0.set_len(len + total) };
        Ok(())
    }
}

/// The slots of one part of [`Room::try_par_fill_parts`], written in order: it can't write
/// past them.
#[derive(Debug)]
pub struct Part<'s, T> {
    slots: &'s mut [std::mem::MaybeUninit<T>],
    len: usize,
}

impl<T> Part<'_, T> {
    /// Panics where the part is full.
    #[inline]
    pub fn push(&mut self, item: T) {
        assert!(self.len < self.slots.len(), "past the part");
        self.slots[self.len].write(item);
        self.len += 1;
    }
}

/// What one range of [`Room::try_par_fill`] leaves: the items it wrote, and the index and error
/// of the item it stopped at, if one failed.
type FillRange<T, E> = (Written<T>, Option<(usize, E)>);

/// The spare slots [`Room::par_fill`] writes, by one pointer taken from the vector before
/// the work splits.
///
/// SAFETY: the slots are `n` within the vector's capacity, and the vector is borrowed
/// mutably for the whole fill, so nothing else reaches them. Each slot index belongs to one
/// range, and each range to one worker, which alone writes it, and one [`Written`] token at
/// a time owns the items of a range (tokens are joined, never copied), so no slot is
/// written or dropped twice; a slot outside every token's range is never read. Hence the
/// pointer may be shared between the workers (`Send`, `Sync`) when the items may move
/// between threads (`T: Send`).
struct Slots<T>(*mut T);

impl<T> Clone for Slots<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Slots<T> {}

// SAFETY: see `Slots`.
unsafe impl<T: Send> Send for Slots<T> {}
// SAFETY: see `Slots`.
unsafe impl<T: Send> Sync for Slots<T> {}

/// The items written into slots `start..start + len` by [`Room::par_fill`], not yet the
/// vector's: they are dropped with this, unless it is forgotten once the vector takes them.
struct Written<T> {
    slots: Slots<T>,
    start: usize,
    len: usize,
}

impl<T> Written<T> {
    fn new(slots: Slots<T>, start: usize) -> Self {
        Self {
            slots,
            start,
            len: 0,
        }
    }

    /// `self` and the range right after it, as one.
    fn join(self, next: Self) -> Self {
        if self.len == 0 {
            return next;
        }
        if next.len == 0 {
            return self;
        }
        assert_eq!(self.start + self.len, next.start, "adjacent ranges");
        let joined = Self {
            slots: self.slots,
            start: self.start,
            len: self.len + next.len,
        };
        std::mem::forget((self, next));
        joined
    }
}

impl<T> Drop for Written<T> {
    fn drop(&mut self) {
        // SAFETY: (`Slots`) the `len` slots from `start` were written, and this alone owns them.
        unsafe {
            let first = self.slots.0.add(self.start);
            std::ptr::drop_in_place(std::ptr::slice_from_raw_parts_mut(first, self.len));
        }
    }
}

/// A [`Reservation`] that follows what its holder samples it holds, from any thread (a
/// DL engine's capacity estimate). It charges growth an eighth ahead, so a growing holder
/// reaches the budget's counters once per eighth rather than at every sample, and returns
/// what it no longer needs once the holder falls below half of it.
#[derive(Debug)]
pub struct Gauge<B: Deref<Target = Budget> = Arc<Budget>> {
    held: Mutex<Reservation<B>>,
    /// `held`'s bytes, read without the lock.
    reserved: AtomicUsize,
}

impl<B: Deref<Target = Budget>> Gauge<B> {
    pub fn new(budget: B) -> Self {
        Self {
            held: Mutex::new(Reservation::new(budget)),
            reserved: AtomicUsize::new(0),
        }
    }

    /// Records that the holder holds `bytes`; false if the budget has no room for them
    /// (the gauge then holds what it held). O(1); takes the lock only to change the charge.
    pub fn follow(&self, bytes: usize) -> bool {
        let reserved = self.reserved.load(Ordering::Relaxed);
        if bytes <= reserved && bytes >= reserved / 2 {
            return true;
        }
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        // An eighth ahead where the budget has room for it, so that only a charge of
        // what the holder holds can be refused.
        let ahead = bytes.saturating_add(bytes / 8);
        let target = match ahead.saturating_sub(held.bytes()) <= held.budget.remaining() {
            true => ahead,
            false => bytes,
        };
        let fits =
            bytes <= held.bytes() && bytes >= held.bytes() / 2 || held.resize(target).is_ok();
        self.reserved.store(held.bytes(), Ordering::Relaxed);
        fits
    }

    /// The bytes charged now.
    pub fn bytes(&self) -> usize {
        self.reserved.load(Ordering::Relaxed)
    }

    /// How much more than `held` the holder may come to hold: what it has reserved beyond
    /// it, and what the budget has left.
    pub fn room(&self, held: usize) -> usize {
        let held_now = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held_now
            .bytes()
            .saturating_sub(held)
            .saturating_add(held_now.budget.remaining())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker that panics after other ranges are written leaves nothing behind: every
    /// item written is dropped once, the vector holds what it held, and the items' memory
    /// (charged to the budget, so a leak would stay charged) is all released. The text
    /// filter's fill published nothing and leaked them. Filled without a panic, it holds
    /// nothing uncharged beside the items.
    #[test]
    fn a_panicking_parallel_fill_drops_every_item_it_wrote() {
        if !crate::measure::alone() {
            return;
        }
        static MADE: AtomicUsize = AtomicUsize::new(0);
        static DROPPED: AtomicUsize = AtomicUsize::new(0);
        /// An item holding memory charged to the budget, counting its drops.
        struct Item<'b>(#[allow(dead_code)] ChargedVec<u8, &'b Budget>);
        impl Drop for Item<'_> {
            fn drop(&mut self) {
                DROPPED.fetch_add(1, Ordering::SeqCst);
            }
        }
        let budget = Budget::unlimited();
        let item = |i: usize, panics_at: usize| {
            assert!(i != panics_at, "the worker at item {i} panics");
            MADE.fetch_add(1, Ordering::SeqCst);
            Item(ChargedVec::with_capacity(&budget, 1_000).unwrap())
        };
        // One thread: the ranges are written in order, so the panic comes after some.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let mut items: ChargedVec<Item<'_>, &Budget> = ChargedVec::new(&budget);
        items.push(Item(ChargedVec::new(&budget))).unwrap();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            items.fill(100, |room| {
                pool.install(|| room.par_fill(100, |i| item(i, 60)))
            })
        }));
        assert!(unwound.is_err());
        assert_eq!(MADE.load(Ordering::SeqCst), 60, "earlier ranges completed");
        assert_eq!(DROPPED.load(Ordering::SeqCst), 60, "each dropped once");
        assert_eq!(items.len(), 1);
        assert_eq!(budget.used(), items.charged(), "the items' memory released");
        let ((), excess) = crate::measure::measure_within(&budget, || {
            items
                .fill(100, |room| {
                    pool.install(|| room.par_fill(100, |i| item(i, usize::MAX)))
                })
                .unwrap();
        });
        assert_eq!((items.len(), excess), (101, 0));
    }

    /// A fill whose item fails stops its siblings and leaves nothing behind: every item
    /// written is dropped once, the vector holds what it held, the items' memory is released,
    /// and the error returned is the lowest index observed. Without a failure it publishes
    /// every item.
    #[test]
    fn a_failing_parallel_fill_stops_and_drops_every_item_it_wrote() {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        static DROPPED: AtomicUsize = AtomicUsize::new(0);
        struct Item<'b>(#[allow(dead_code)] ChargedVec<u8, &'b Budget>);
        impl Drop for Item<'_> {
            fn drop(&mut self) {
                DROPPED.fetch_add(1, Ordering::SeqCst);
            }
        }
        let budget = Budget::unlimited();
        let item = |i: usize, fails: &[usize]| {
            if fails.contains(&i) {
                return Err(i);
            }
            MADE.fetch_add(1, Ordering::SeqCst);
            Ok(Item(ChargedVec::with_capacity(&budget, 100).unwrap()))
        };
        let fill = |threads: usize, fails: &[usize]| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            let mut items: ChargedVec<Item<'_>, &Budget> = ChargedVec::new(&budget);
            items.push(Item(ChargedVec::new(&budget))).unwrap();
            let filled = items
                .fill(100, |room| {
                    pool.install(|| room.try_par_fill(100, |i| item(i, fails)))
                })
                .unwrap();
            (filled, items.len())
        };
        // One thread: the ranges in order, so the failure at 60 stops everything after it.
        assert_eq!(fill(1, &[60, 80]), (Err(60), 1));
        assert_eq!(MADE.load(Ordering::SeqCst), 60);
        assert_eq!(
            DROPPED.load(Ordering::SeqCst),
            60 + 1,
            "each once, then the vector"
        );
        // Several threads: whichever failures were observed, the lowest is returned, and
        // every item made is dropped once.
        let made = MADE.load(Ordering::SeqCst);
        let (filled, len) = fill(4, &[30, 70]);
        assert!(matches!(filled, Err(30 | 70)), "{filled:?}");
        assert_eq!(len, 1);
        assert_eq!(
            DROPPED.load(Ordering::SeqCst) - 61,
            MADE.load(Ordering::SeqCst) - made + 1
        );
        assert_eq!(budget.used(), 0, "the items' memory released");
        assert_eq!(fill(4, &[]), (Ok(()), 101));
    }

    /// Parts are written in order, each by its writer, in place; a part that errs publishes
    /// nothing and the room holds what it held; parts past the room, a writer past its part
    /// and a short part panic before anything is published.
    #[test]
    fn parts_are_written_in_order_and_an_error_publishes_nothing() {
        let budget = Budget::unlimited();
        let mut vec: ChargedVec<u64, &Budget> = ChargedVec::with_capacity(&budget, 10).unwrap();
        vec.push(99).unwrap();
        let lengths = [3, 0, 4];
        vec.fill(0, |room| {
            room.try_par_fill_parts(&lengths, |i, part| {
                for k in 0..lengths[i] {
                    part.push((10 * i + k) as u64);
                }
                Ok::<_, ()>(())
            })
        })
        .unwrap()
        .unwrap();
        assert_eq!(&vec[..], &[99, 0, 1, 2, 20, 21, 22, 23]);
        let failed = vec
            .fill(0, |room| {
                room.try_par_fill_parts(&[1, 1], |i, part| {
                    part.push(7);
                    if i == 1 { Err(i) } else { Ok(()) }
                })
            })
            .unwrap();
        assert_eq!(failed, Err(1));
        assert_eq!(vec.len(), 8, "nothing published");
        let mut panics = |lengths: &'static [usize], pushes: usize| {
            let mut vec = std::panic::AssertUnwindSafe(&mut vec);
            std::panic::catch_unwind(move || {
                vec.fill(0, |room| {
                    room.try_par_fill_parts(lengths, |_, part| {
                        (0..pushes).for_each(|_| part.push(1));
                        Ok::<_, ()>(())
                    })
                })
            })
            .is_err()
        };
        assert!(panics(&[5], 5), "parts past the room");
        assert!(panics(&[1], 2), "a writer past its part");
        assert!(panics(&[2], 1), "a short part");
        assert_eq!(&vec[..], &[99, 0, 1, 2, 20, 21, 22, 23]);
    }

    /// Two failures both observed return the lower: items 2 and 6 of 8, a range each on two
    /// workers (each half of the fill on its own), each waiting until the other has started,
    /// for at most 5 seconds, so that neither stops the other first. And a worker that panics
    /// while another fails unwinds out of the fill with every item made dropped once, the
    /// vector as it was and the items' memory released.
    #[test]
    fn a_parallel_fill_returns_its_lowest_failure_and_unwinds_past_one() {
        use std::time::{Duration, Instant};
        static MADE: AtomicUsize = AtomicUsize::new(0);
        static DROPPED: AtomicUsize = AtomicUsize::new(0);
        struct Item<'b>(#[allow(dead_code)] ChargedVec<u8, &'b Budget>);
        impl Drop for Item<'_> {
            fn drop(&mut self) {
                DROPPED.fetch_add(1, Ordering::SeqCst);
            }
        }
        let budget = Budget::unlimited();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let started = AtomicUsize::new(0);
        let meet = || {
            started.fetch_add(1, Ordering::SeqCst);
            let since = Instant::now();
            while started.load(Ordering::SeqCst) < 2 && since.elapsed() < Duration::from_secs(5) {
                std::thread::yield_now();
            }
        };
        let made = || {
            MADE.fetch_add(1, Ordering::SeqCst);
            Ok(Item(ChargedVec::with_capacity(&budget, 100).unwrap()))
        };
        let mut items: ChargedVec<Item<'_>, &Budget> = ChargedVec::new(&budget);
        items.push(Item(ChargedVec::new(&budget))).unwrap();
        let filled = items
            .fill(8, |room| {
                pool.install(|| {
                    room.try_par_fill(8, |i| match i {
                        2 | 6 => {
                            meet();
                            Err(i)
                        }
                        _ => made(),
                    })
                })
            })
            .unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 2, "both failures observed");
        assert_eq!(filled, Err(2), "the lower of the two");
        assert_eq!(items.len(), 1);
        assert_eq!(DROPPED.load(Ordering::SeqCst), MADE.load(Ordering::SeqCst));
        assert_eq!(budget.used(), items.charged(), "the items' memory released");
        // Item 2 panics once item 6 has started, and item 6 fails.
        started.store(0, Ordering::SeqCst);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            items.fill(8, |room| {
                pool.install(|| {
                    room.try_par_fill(8, |i| match i {
                        2 => {
                            meet();
                            panic!("the worker at item 2 panics");
                        }
                        6 => {
                            meet();
                            Err(i)
                        }
                        _ => made(),
                    })
                })
            })
        }));
        assert!(unwound.is_err(), "the panic unwinds out of the fill");
        assert_eq!(
            started.load(Ordering::SeqCst),
            2,
            "the failure observed too"
        );
        assert_eq!(items.len(), 1, "the vector as it was");
        assert_eq!(
            DROPPED.load(Ordering::SeqCst),
            MADE.load(Ordering::SeqCst),
            "each item made dropped once"
        );
        assert_eq!(budget.used(), items.charged(), "the items' memory released");
    }

    /// A writer's run of items ([`Room::extend`]) can't grow its vector either: one that says
    /// it has more items than the room left panics before anything is written, and one that
    /// yields more than it says is cut at the room. Within the room, the items come in order.
    #[test]
    fn a_run_of_items_stays_within_the_room() {
        /// Says it has one item, yields `n`.
        struct Lying(usize);
        impl Iterator for Lying {
            type Item = u64;
            fn next(&mut self) -> Option<u64> {
                self.0.checked_sub(1).map(|left| {
                    self.0 = left;
                    left as u64
                })
            }
        }
        impl ExactSizeIterator for Lying {
            fn len(&self) -> usize {
                1
            }
        }
        let budget = Budget::new(1 << 10);
        let mut vec: ChargedVec<u64, &Budget> = ChargedVec::with_capacity(&budget, 4).unwrap();
        let past = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            vec.fill(0, |room| room.extend([1, 2, 3, 4, 5]))
        }));
        assert!(past.is_err());
        assert!(vec.is_empty());
        vec.fill(0, |room| room.extend(Lying(10))).unwrap();
        assert_eq!((vec.len(), vec.capacity(), budget.used()), (4, 4, 32));
        vec.truncate(0);
        vec.fill(0, |room| room.extend(std::iter::repeat_n(7, 3)))
            .unwrap();
        assert_eq!(&vec[..], &[7, 7, 7]);
    }

    /// A charged vector never holds more than it was charged: every path that grows it
    /// reserves first, a writer it lends can't grow it, a capacity no vector can hold is
    /// refused, and its items leave with their reservation.
    #[test]
    fn a_charged_vector_never_holds_more_than_it_was_charged() {
        if !crate::measure::alone() {
            return;
        }
        let budget = Budget::new(1 << 20);
        let mut vec: ChargedVec<u64, &Budget> = ChargedVec::collect(&budget, 4, 0..10).unwrap();
        // A writer past what it said it would add panics before the vector grows.
        let past = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            vec.fill(0, |room| room.push(4))
        }));
        assert!(past.is_err());
        assert_eq!((vec.capacity(), budget.used()), (4, 32));
        let ((), excess) = crate::measure::measure_within(&budget, || {
            vec.push(4).unwrap();
            vec.extend_from_slice(&[5; 100]).unwrap();
            vec.resize(300, 6).unwrap();
            vec.fill(50, |room| room.extend_from_slice(&[7; 50]))
                .unwrap();
            assert!(vec.reserve_exact(usize::MAX - vec.len()).is_err());
            assert_eq!(budget.used(), vec.capacity() * 8);
            drop(vec);
        });
        assert_eq!((excess, budget.used()), (0, 0));
        // The items keep their charge to the server once the last other holder of their
        // budget is gone.
        let server = SharedBudget::new(1 << 20);
        let part = Arc::new(Budget::unlimited().within(Some(Arc::clone(&server))));
        let (items, held) = ChargedVec::<u8>::with_capacity(part, 1_000)
            .unwrap()
            .into_parts();
        assert_eq!(server.used(), 1_000);
        drop(items);
        drop(held);
        assert_eq!(server.used(), 0);
    }

    /// Pushes near a budget's limit cost copies linear in what they push, and the vector
    /// never holds more than the limit: where doubling has no room it grows by what is asked
    /// and half of the room beyond, so it is refused after a few growths, not reallocated
    /// (every item copied) at each push. The limit is 90,000 items' bytes, so doubling from
    /// 32,768 items (32,768 beside 65,536) has no room. Grown by what each push asks, that
    /// vector reallocated 12,248 times from 32,768 items on: 475,655,739 items copied for
    /// 45,000 pushes. Doubling's copies are at most two a push; the last growths, by half of
    /// the room left, add at most one more.
    #[test]
    fn pushes_near_the_limit_copy_each_item_a_bounded_number_of_times() {
        const LIMIT: usize = 90_000 * 8;
        let budget = Budget::new(LIMIT);
        let mut vec: ChargedVec<u64, &Budget> = ChargedVec::new(&budget);
        let (mut pushed, mut copied, mut growths) = (0usize, 0usize, 0usize);
        loop {
            let (capacity, len) = (vec.capacity(), vec.len());
            if vec.push(pushed as u64).is_err() {
                break;
            }
            if vec.capacity() != capacity {
                growths += 1;
                copied += len;
            }
            pushed += 1;
            assert!(budget.used() <= LIMIT && vec.capacity() * 8 <= LIMIT);
        }
        assert!(
            copied <= 3 * pushed,
            "{copied} items copied for {pushed} pushes in {growths} growths"
        );
        assert!(budget.peak() <= LIMIT, "peak {}", budget.peak());
        assert_eq!(budget.used(), vec.capacity() * 8);
        assert!(vec.iter().copied().eq(0..pushed as u64));
    }

    /// Spec: two vectors on one budget, growing at once near
    /// its limit, both grow where what each asks fits, and the budget isn't recorded as
    /// refused. The limit leaves room beside their 1,000 items each for both to ask 1,001 more,
    /// and for either alone to double, but not for both to double. The first to grow pauses
    /// between its exact charge and its optional one (`growing`), and the other grows
    /// meanwhile. Chosen from a reading of the room and then charged exactly, the first's
    /// doubled capacity was refused, and the budget recorded as refused, though what it asked
    /// fitted.
    #[test]
    fn vectors_growing_at_once_near_the_limit_both_grow() {
        use std::sync::{Arc, Barrier};
        const ITEMS: usize = 1_000;
        let budget = Budget::new((2 * ITEMS + 2_500) * 8);
        let mut vectors = [(); 2].map(|()| {
            let mut vec: ChargedVec<u64, &Budget> =
                ChargedVec::with_capacity(&budget, ITEMS).unwrap();
            vec.resize(ITEMS, 0).unwrap();
            vec
        });
        let [first, second] = &mut vectors;
        let (paused, resumed) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        let (grew_first, grew_second) = std::thread::scope(|scope| {
            let (pause, resume) = (Arc::clone(&paused), Arc::clone(&resumed));
            let pausing = scope.spawn(move || {
                growing::pause_with(move || {
                    pause.wait();
                    resume.wait();
                });
                first.push(1)
            });
            paused.wait();
            let grew_second = second.push(1);
            resumed.wait();
            (pausing.join().unwrap(), grew_second)
        });
        assert!(
            grew_first.is_ok() && grew_second.is_ok(),
            "{grew_first:?}, {grew_second:?}"
        );
        assert!(!budget.refused(), "the budget recorded as refused");
        assert_eq!(budget.used(), vectors[0].charged() + vectors[1].charged());
    }

    /// A vector whose doubling fits doubles, however near the limit: 32,768 items under a
    /// limit of three times their bytes (32,768 beside 65,536 while it moves) grow to 65,536
    /// and take them all. Grown by half of the room beyond what is asked alone, it stopped at
    /// 49,152 and its next growth was refused (a path column of 65,536 ends under 900 KiB,
    /// ems-r4-c6-bf3699b9).
    #[test]
    fn a_vector_whose_doubling_fits_doubles() {
        const ITEMS: usize = 32_768;
        let budget = Budget::new(3 * ITEMS * 8);
        let mut vec: ChargedVec<u64, &Budget> = ChargedVec::with_capacity(&budget, ITEMS).unwrap();
        vec.resize(ITEMS, 0).unwrap();
        vec.push(1).unwrap();
        assert_eq!(vec.capacity(), 2 * ITEMS);
        vec.resize(2 * ITEMS, 0).unwrap();
        assert!(!budget.refused());
        assert_eq!(budget.used(), 2 * ITEMS * 8);
    }

    /// A pool's vectors draw on its grant: each is charged exactly its capacity while it
    /// lives, and given back to the grant once dropped (freed first); a vector's charge handed
    /// over with its items ([`Share::transfer`]) stays charged at the budget and is the
    /// grant's no more, so the pool's end releases only the rest. Nothing is held beyond its
    /// charge at any moment.
    #[test]
    fn a_pools_vectors_hold_their_charge_and_hand_it_over_whole() {
        if !crate::measure::alone() {
            return;
        }
        let envelope = Envelope::new(Some(1 << 20), None);
        let part = envelope.part();
        let ((), excess) = crate::measure::measure_within(&part, || {
            let pool = Pool::new(&part);
            let mut kept: Charged<u64, Share<'_, &Budget>> = Charged::in_pool(&pool);
            let mut dropped: Charged<u64, Share<'_, &Budget>> = Charged::in_pool(&pool);
            for i in 0..1_000 {
                kept.push(i).unwrap();
                dropped.push(i).unwrap();
            }
            assert_eq!(kept.charged(), kept.capacity() * 8);
            assert_eq!(dropped.charged(), dropped.capacity() * 8);
            assert!(part.used() >= kept.charged() + dropped.charged());
            drop(dropped);
            let (items, share) = kept.into_parts();
            let bytes = share.transfer();
            assert_eq!(bytes, items.capacity() * 8);
            drop(pool);
            assert_eq!(
                part.used(),
                bytes,
                "the handed-over bytes alone stay charged"
            );
            drop(items);
            part.release(bytes);
        });
        assert_eq!((excess, part.used()), (0, 0));
    }

    /// A vector made outside a budget, adopted, is charged its capacity, not its length; one
    /// there is no room for is refused, freed, and charges nothing.
    #[test]
    fn an_adopted_vector_is_charged_its_capacity_or_refused() {
        let budget = Budget::new(1 << 10);
        let mut items: Vec<u64> = Vec::with_capacity(100);
        items.extend(0..10);
        let adopted = ChargedVec::new(&budget).adopt_vec(items).unwrap();
        assert_eq!(
            (adopted.len(), adopted.charged(), budget.used()),
            (10, 800, 800)
        );
        let refused = ChargedVec::new(&budget).adopt_vec(Vec::<u64>::with_capacity(100));
        assert!(refused.is_err());
        assert_eq!(budget.used(), 800, "nothing charged for the refused one");
        drop(adopted);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn a_reservation_releases_what_it_holds_when_dropped() {
        let budget = Arc::new(Budget::new(100));
        let mut held = Reservation::new(Arc::clone(&budget));
        held.charge(60).unwrap();
        assert!(held.charge(50).is_err());
        assert_eq!(held.bytes(), 60);
        held.release(20);
        assert_eq!(budget.used(), 40);
        budget.charge(10).unwrap();
        let adopted = Reservation::adopt(&*budget, 10);
        drop(held);
        assert_eq!(budget.used(), 10);
        assert_eq!(adopted.transfer(), 10);
        assert_eq!(budget.used(), 10, "a transfer releases nothing");
    }

    #[test]
    fn charges_up_to_the_limit_and_tracks_the_peak() {
        let budget = Budget::new(100);
        budget.charge(60).unwrap();
        let err = budget.charge(50).unwrap_err();
        assert_eq!((err.used, err.requested, err.shared), (60, 50, false));
        budget.release(60);
        budget.charge(100).unwrap();
        assert_eq!(budget.peak(), 100);
    }

    #[test]
    fn queries_share_the_servers_budget_and_return_it_when_they_end() {
        let server = SharedBudget::new(100);
        let first = Budget::new(80).within(Some(Arc::clone(&server)));
        let second = Budget::new(80).within(Some(Arc::clone(&server)));
        first.charge(70).unwrap();
        assert_eq!(second.remaining(), 30);
        // The second query is within its own limit, and the server has no room for it.
        let err = second.charge(40).unwrap_err();
        assert_eq!(
            (err.shared, err.limit, err.used, err.requested),
            (true, 100, 70, 40)
        );
        assert_eq!(second.used(), 0, "a failed charge reserves nothing");
        // Its own limit is reported as its own.
        let err = first.charge(20).unwrap_err();
        assert_eq!((err.shared, err.limit), (false, 80));
        second.charge(30).unwrap();
        assert_eq!(server.used(), 100);
        first.release(20);
        assert_eq!(server.used(), 80);
        // A query that ends, however, returns what it still holds.
        drop(first);
        assert_eq!(server.used(), 30);
        drop(second);
        assert_eq!((server.used(), server.peak()), (0, 100));
    }

    /// The process's budget above the queries' and maintenance's: each level refuses
    /// what doesn't fit it, a refusal leaves nothing charged at any level, and what is
    /// released is released all the way up.
    #[test]
    fn shared_budgets_nest_within_the_processs() {
        let process = SharedBudget::new(100);
        let queries = SharedBudget::within(80, Arc::clone(&process));
        let query = Budget::new(usize::MAX).within(Some(Arc::clone(&queries)));
        let maintenance = Budget::new(usize::MAX).within(Some(Arc::clone(&process)));
        query.charge(70).unwrap();
        assert_eq!((queries.used(), process.used()), (70, 70));
        // The queries' own limit refuses, the process's is left as it was.
        let err = query.charge(20).unwrap_err();
        assert_eq!((err.shared, err.limit, err.used), (true, 80, 70));
        assert_eq!((query.used(), queries.used(), process.used()), (70, 70, 70));
        // Maintenance takes what the process has left; then the process refuses the
        // queries what their own limit would allow.
        maintenance.charge(25).unwrap();
        assert_eq!((query.remaining(), queries.remaining()), (5, 5));
        let err = query.charge(8).unwrap_err();
        assert_eq!((err.shared, err.limit, err.used), (true, 100, 95));
        assert_eq!(
            (queries.used(), process.used()),
            (70, 95),
            "nothing charged"
        );
        assert!(query.bounded_by_shared());
        // Released, and ended, all the way up.
        query.release(30);
        assert_eq!((queries.used(), process.used()), (40, 65));
        drop(maintenance);
        drop(query);
        assert_eq!((queries.used(), process.used()), (0, 0));
        assert_eq!((queries.peak(), process.peak()), (70, 95));
    }

    /// The process's limit found lazily: nothing is read until the first need, that need
    /// reads once, and the limit is then exact: three quarters of the capacity by default,
    /// a limit set by hand no more than the capacity.
    #[test]
    fn a_lazy_limit_is_read_once_at_its_first_need() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        fn capacity() -> Reading {
            READS.fetch_add(1, Ordering::Relaxed);
            Ok(400)
        }
        let process = SharedBudget::lazy(None, capacity);
        let queries = SharedBudget::within(1000, Arc::clone(&process));
        let query = Budget::new(usize::MAX).within(Some(Arc::clone(&queries)));
        assert_eq!(READS.load(Ordering::Relaxed), 0, "made, nothing read");
        query.charge(100).unwrap();
        assert_eq!(READS.load(Ordering::Relaxed), 1, "the first charge reads");
        let err = query.charge(201).unwrap_err();
        assert_eq!((err.limit, err.used, err.unread), (300, 100, false));
        assert_eq!((process.remaining(), process.limit()), (200, 300));
        assert_eq!(READS.load(Ordering::Relaxed), 1, "read once");
        // A limit set by hand above the capacity is the capacity; below it, itself; its
        // first need may be a question of room.
        assert_eq!(SharedBudget::lazy(Some(10_000), capacity).remaining(), 400);
        assert_eq!(SharedBudget::lazy(Some(50), capacity).limit(), 50);
    }

    /// The default whose capacity can't be read refuses the charge that needed the limit, as
    /// unread and with nothing left charged at any level, leaves no room and no refill, and
    /// is read again at the next need (never "no limit").
    #[test]
    fn an_unread_lazy_limit_refuses_and_is_read_again() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        fn capacity() -> Reading {
            match READS.fetch_add(1, Ordering::Relaxed) {
                0..=3 => Err(Unread::Failed),
                _ => Ok(400),
            }
        }
        let process = SharedBudget::lazy(None, capacity);
        let queries = SharedBudget::within(1000, Arc::clone(&process));
        let query = Budget::new(usize::MAX).within(Some(Arc::clone(&queries)));
        let err = query.charge(1).unwrap_err();
        assert!(err.unread && err.shared, "{err:?}");
        assert!(err.to_string().contains("couldn't be read"), "{err}");
        assert_eq!((query.used(), queries.used(), process.used()), (0, 0, 0));
        assert_eq!(query.room(), Err(Unread::Failed));
        assert_eq!(process.remaining(), 0);
        assert_eq!(process.take_up_to(10), 0);
        assert_eq!(READS.load(Ordering::Relaxed), 4, "each need read again");
        query.charge(60).unwrap();
        assert_eq!((process.used(), process.limit()), (60, 300));
    }

    /// A limit set by hand whose capacity can't be read stands as set (the operator's size is
    /// the fallback where the system's can't be read), and is exact from the first byte.
    #[test]
    fn an_explicit_lazy_limit_stands_where_the_capacity_is_unread() {
        fn capacity() -> Reading {
            Err(Unread::Failed)
        }
        let process = SharedBudget::lazy(Some(100), capacity);
        let query = Budget::new(usize::MAX).within(Some(Arc::clone(&process)));
        query.charge(100).unwrap();
        let err = query.charge(1).unwrap_err();
        assert_eq!((err.limit, err.used, err.unread), (100, 100, false));
        assert_eq!((process.limit(), process.remaining()), (100, 0));
    }

    #[test]
    fn a_requests_parts_draw_from_its_envelope_within_the_servers_budget() {
        let server = SharedBudget::new(100);
        let request = Envelope::new(Some(60), Some(Arc::clone(&server)));
        let (first, second) = (request.part(), request.part());
        first.charge(40).unwrap();
        // Each part counts what it holds; the envelope, all of them.
        assert_eq!((first.used(), request.used(), server.used()), (40, 40, 40));
        assert_eq!(second.remaining(), 20);
        let err = second.charge(30).unwrap_err();
        assert_eq!((err.shared, err.limit, err.used), (false, 60, 40));
        assert_eq!((second.used(), request.used()), (0, 40), "nothing charged");
        assert!(second.refused() && request.refused() && !first.refused());
        assert!(request.bounded().is_some() && second.is_bounded());
        assert!(
            Envelope::unlimited().bounded().is_none() && !Envelope::unlimited().part().is_bounded()
        );
        assert!(
            Envelope::new(None, Some(Arc::clone(&server)))
                .bounded()
                .is_some()
        );
        // The server's limit, reached through another request, is reported as the server's.
        let other = Envelope::new(None, Some(Arc::clone(&server)));
        other.charge(50).unwrap();
        assert!(second.bounded_by_shared());
        assert!(second.charge(15).unwrap_err().shared);
        drop(other);
        // A reservation follows what its holder holds.
        let mut held = Reservation::new(request.clone());
        held.resize(15).unwrap();
        assert!(held.resize(25).is_err(), "past the envelope");
        assert_eq!(held.bytes(), 15);
        held.resize(5).unwrap();
        assert_eq!((request.used(), server.used()), (45, 45));
        // A part that ends returns what it holds to every level above it.
        drop(first);
        drop(held);
        assert_eq!((request.used(), server.used()), (0, 0));
        assert_eq!(request.peak(), 55);
    }

    /// Spec: bytes moved from one part of a request to another are held by the request
    /// throughout: neither its use nor its peak changes, nor the server's, also where neither has
    /// room for them twice; and nothing is recorded as refused.
    ///
    /// - Input: 60 bytes on an optional part, all that the request and the server allow, moved to
    ///   an ordinary part, then dropped.
    /// - Expected: 60 used on the new part and none on the old, 60 above before and after, the peak
    ///   60; nothing used once dropped.
    #[test]
    fn bytes_moved_between_parts_are_held_above_once() {
        let server = SharedBudget::new(60);
        let request = Envelope::new(Some(60), Some(Arc::clone(&server)));
        let (optional, part) = (request.optional_part(), request.part());
        let mut held = Reservation::new(&optional);
        held.charge(60).unwrap();
        let above = || (request.used(), request.peak(), server.used(), server.peak());
        assert_eq!(above(), (60, 60, 60, 60));
        let moved = held.moved_to(&part);
        assert_eq!((moved.bytes(), part.used(), optional.used()), (60, 60, 0));
        assert_eq!(above(), (60, 60, 60, 60));
        assert!(!request.refused() && !part.refused() && !optional.refused());
        drop(moved);
        assert_eq!((part.used(), request.used(), server.used()), (0, 0, 0));
    }

    /// An optional part's bytes are the request's and the server's like any part's. A
    /// charge past the request's or the server's limit fails as any charge does, and is
    /// recorded on the optional part alone, while an ordinary part refused at the same
    /// point marks the request.
    #[test]
    fn a_refusal_above_an_optional_part_fails_its_charge_and_marks_only_that_part() {
        let server = SharedBudget::new(100);
        let request = Envelope::new(Some(60), Some(Arc::clone(&server)));
        let optional = request.optional_part();
        let mut held = Reservation::new(&optional);
        held.charge(40).unwrap();
        assert_eq!(
            (optional.used(), request.used(), server.used()),
            (40, 40, 40)
        );
        let err = held.charge(30).unwrap_err();
        assert_eq!(
            (err.limit, err.used, err.shared),
            (60, 40, false),
            "the request's limit"
        );
        // Another request leaves the server 10 bytes, the request 20.
        let other = Envelope::new(None, Some(Arc::clone(&server)));
        other.charge(50).unwrap();
        let err = held.charge(15).unwrap_err();
        assert_eq!(
            (err.limit, err.used, err.shared),
            (100, 90, true),
            "the server's limit"
        );
        assert_eq!(
            (held.bytes(), optional.used(), request.used(), server.used()),
            (40, 40, 40, 90),
            "nothing charged at any level"
        );
        assert!(optional.refused() && !request.refused());
        let part = request.part();
        let ordinary = part.charge(15).unwrap_err();
        assert_eq!(
            format!("{ordinary:?}"),
            format!("{err:?}"),
            "the same refusal"
        );
        assert!(part.refused() && request.refused());
        drop(held);
        assert_eq!((request.used(), server.used()), (0, 50));

        // A server whose capacity can't be read refuses as unread, above an optional part too.
        fn unread() -> Reading {
            Err(Unread::Failed)
        }
        let request = Envelope::new(None, Some(SharedBudget::lazy(None, unread)));
        let optional = request.optional_part();
        let err = optional.charge(1).unwrap_err();
        assert!(err.unread && err.shared, "{err:?}");
        assert!(optional.refused() && !request.refused());
    }

    #[test]
    fn a_gauge_charges_growth_ahead_and_returns_what_its_holder_gave_up() {
        let request = Envelope::new(Some(1_000), None);
        let gauge = Gauge::new(request.clone());
        assert!(gauge.follow(400));
        assert_eq!(gauge.bytes(), 450, "an eighth ahead");
        assert!(gauge.follow(440));
        assert_eq!(request.used(), 450, "within what it holds: no charge");
        // Past the envelope with the eighth, within it without.
        assert!(gauge.follow(950));
        assert_eq!(gauge.bytes(), 950);
        assert!(!request.refused(), "no charge ahead was refused");
        assert!(!gauge.follow(1_001));
        assert_eq!(request.used(), 950, "a failed charge keeps what it held");
        assert!(gauge.follow(100));
        assert_eq!(request.used(), 112);
        drop(gauge);
        assert_eq!(request.used(), 0);
    }

    /// Guard (the executor memory stack's timing, EMS-13: a shared atomic per item cost GROUP_CONCAT
    /// x1.94 in parallel workers): an item
    /// within a grant's spare makes no budget call at all, so 10^4 items of 6 bytes after the
    /// first make none; every level is exact again once the grant ends, the server's holding
    /// the request's credit until the request ends.
    #[test]
    fn an_item_within_a_grants_spare_makes_no_budget_call() {
        let server = SharedBudget::new(1 << 30);
        let request = Envelope::new(None, Some(Arc::clone(&server)));
        let part = request.part();
        let mut grant = Grant::with_workers(&part, 1);
        grant.take(6).unwrap();
        assert_eq!(part.ahead(), 64 << 10, "a refill of one cap");
        let before = calls::made();
        for _ in 0..10_000 {
            grant.take(6).unwrap();
        }
        assert_eq!(calls::made(), before, "no budget call within the spare");
        assert_eq!(grant.bytes(), 6 * 10_001);
        drop(grant);
        assert_eq!((part.used(), request.used()), (0, 0));
        assert_eq!(server.used(), request.credit());
        assert_eq!(part.ahead(), 0);
        drop(part);
        drop(request);
        assert_eq!(server.used(), 0);
    }

    /// Spec: a charge isn't refused by a figure that no longer holds. Where what is in use changed
    /// before the refusal is recorded, the charge tries again with what is in use now, and nothing
    /// is marked; by the figure that holds it is refused, and marked.
    #[test]
    fn a_charge_is_not_refused_by_a_use_that_no_longer_holds() {
        let budget = Budget::new(100);
        budget.charge(60).unwrap();
        // 90 were in use when the charge of 40 looked, and 30 have been let go since.
        assert_eq!(budget.refuse_own(40, 90, true).ok(), Some(60));
        assert!(!budget.refused());
        let refused = budget.refuse_own(50, 60, true).unwrap_err();
        assert_eq!((refused.requested, refused.used), (50, 60));
        assert!(budget.refused());
    }

    /// Spec: a grant's refill is never refused and
    /// never recorded as a refusal; an item that fits is never refused for the spare; where
    /// an item's rest doesn't fit, nothing is charged and the refusal is the real one; a
    /// give-back keeps spare up to the cap; no spare below 64 KiB of envelope, nor directly
    /// below the server.
    #[test]
    fn a_grants_refill_never_refuses_and_a_refusal_charges_nothing() {
        let request = Envelope::new(Some(100_000), None);
        let part = request.part();
        let mut grant = Grant::with_workers(&part, 1);
        let cap = part.grant_cap();
        assert!(cap > 0 && cap <= 100_000 / 64, "{cap}");
        grant.take(50_000).unwrap();
        assert_eq!((part.used(), request.used()), (50_000 + cap, 50_000 + cap));
        // The rest of the envelope, exactly: from the spare and the rest.
        grant.take(50_000).unwrap();
        assert_eq!((grant.bytes(), request.used()), (100_000, 100_000));
        assert!(
            !part.refused() && !request.refused(),
            "a refill never refuses"
        );
        let err = grant.take(1).unwrap_err();
        assert_eq!((err.limit, err.used, err.shared), (100_000, 100_000, false));
        assert_eq!(
            (part.used(), request.used(), grant.bytes()),
            (100_000, 100_000, 100_000)
        );
        assert!(part.refused() && request.refused());
        // Given back: kept as spare up to the cap, the rest released.
        grant.give_back(10_000);
        assert_eq!(request.used(), 90_000 + cap);
        drop(grant);
        assert_eq!((part.used(), request.used()), (0, 0));

        let small = Envelope::new(Some(60_000), None);
        let part = small.part();
        let mut grant = Grant::with_workers(&part, 1);
        grant.take(10).unwrap();
        assert_eq!(small.used(), 10, "no spare below 64 KiB");
        let server = SharedBudget::new(1 << 30);
        let below = Budget::unlimited().within(Some(Arc::clone(&server)));
        let mut grant = Grant::with_workers(&below, 1);
        grant.take(10).unwrap();
        assert_eq!(server.used(), 10, "none directly below the server");
    }

    /// Spec: grants of parallel workers over one part,
    /// taking and giving back, are never refused while what they hold fits, record no
    /// refusal, and leave every level as it was.
    #[test]
    fn parallel_grants_over_one_part_never_refuse_what_fits() {
        let request = Envelope::new(Some(4 << 20), None);
        let part = request.part();
        std::thread::scope(|scope| {
            for t in 0..8 {
                let part = &part;
                scope.spawn(move || {
                    let mut grant = Grant::new(part);
                    for i in 0..5_000 {
                        let bytes = 8 + (t * 31 + i) % 97;
                        grant.take(bytes).unwrap();
                        if i % 3 == 0 {
                            grant.give_back(bytes);
                        }
                    }
                });
            }
        });
        assert!(!request.refused() && !part.refused());
        assert_eq!((part.used(), request.used(), part.ahead()), (0, 0, 0));
    }

    /// Spec (the spare per part is one cap): 16 workers'
    /// grants on one part below a 1 MiB envelope, each sized for 16 workers, never hold more
    /// spare together than one cap, and are never refused while what they hold fits.
    #[test]
    fn sixteen_workers_grants_on_one_part_hold_one_cap_ahead() {
        let request = Envelope::new(Some(1 << 20), None);
        let part = request.part();
        let cap = part.grant_cap();
        assert_eq!(cap, (1 << 20) / 64);
        std::thread::scope(|scope| {
            for t in 0..16 {
                let part = &part;
                scope.spawn(move || {
                    let mut grant = Grant::with_workers(part, 16);
                    for i in 0..3_000 {
                        let bytes = 8 + (t * 37 + i) % 89;
                        grant.take(bytes).unwrap();
                        assert!(part.ahead() <= cap, "{} spare, cap {cap}", part.ahead());
                        if i % 2 == 0 {
                            grant.give_back(bytes);
                        }
                    }
                });
            }
        });
        assert!(!request.refused() && !part.refused());
        assert_eq!((part.used(), request.used(), part.ahead()), (0, 0, 0));
    }

    /// Spec: a grant hands exactly its items' charge over as a
    /// reservation on the same budget, its spare released: the envelope then holds exactly
    /// that, and nothing once the reservation ends.
    #[test]
    fn a_grant_hands_over_exactly_its_items() {
        let request = Envelope::new(None, None);
        let part = request.part();
        let mut grant = Grant::with_workers(&part, 1);
        for _ in 0..3 {
            grant.take(100).unwrap();
        }
        assert!(request.used() > 300, "spare held");
        let held = grant.into_reservation();
        assert_eq!(held.bytes(), 300);
        assert_eq!((part.used(), request.used(), part.ahead()), (300, 300, 0));
        let mut other = Reservation::new(&part);
        other.charge(20).unwrap();
        other.absorb(held);
        assert_eq!(other.bytes(), 320);
        drop(other);
        assert_eq!((part.used(), request.used()), (0, 0));
    }

    /// Spec: a reservation that absorbs another's bytes, while what they
    /// cover is live, leaves a measurement no excess: the bytes stay covered throughout
    /// (ORDER BY's computed keys, a grant's items absorbed into the keys' reservation).
    #[test]
    fn absorbing_live_items_leaves_a_measurement_no_excess() {
        if !crate::measure::alone() {
            return;
        }
        let request = Envelope::new(Some(64 << 20), None);
        let part = request.part();
        let ((), excess) = crate::measure::measure_within(&request, || {
            let mut held = Reservation::new(&part);
            held.charge(8).unwrap();
            let mut grant = Grant::new(&part);
            grant.take(1_000 * 4_096).unwrap();
            let items: Vec<u8> = Vec::with_capacity(1_000 * 4_096);
            held.absorb(grant.into_reservation());
            assert_eq!(held.bytes(), 8 + 1_000 * 4_096);
            drop(items);
            drop(held);
        });
        assert_eq!(excess, 0);
        assert_eq!(request.used(), 0);
    }

    /// Guard (ported): no grant draws another's spare. Two grants on one
    /// part, each for two workers, hold half a cap each; one's refill moves nothing of the
    /// other's, whose next item still makes no budget call.
    #[test]
    fn one_grants_refill_never_moves_anothers_spare() {
        let request = Envelope::new(None, None);
        let part = request.part();
        let half = part.grant_cap() / 2;
        let mut first = Grant::with_workers(&part, 2);
        first.take(10).unwrap();
        let mut second = Grant::with_workers(&part, 2);
        second.take(10).unwrap();
        assert_eq!((request.used(), part.ahead()), (20 + 2 * half, 2 * half));
        let before = calls::made();
        first.take(10).unwrap();
        assert_eq!(calls::made(), before, "the first drew on its own spare");
        drop((first, second));
        assert_eq!((request.used(), part.ahead()), (0, 0));
    }

    /// Spec (the declared slack): below a 4 KiB envelope
    /// no grant holds spare, so two grants charging every item exactly fill the envelope to
    /// the byte without a false refusal.
    #[test]
    fn grants_below_a_small_envelope_hold_no_spare() {
        let request = Envelope::new(Some(4_096), None);
        let part = request.part();
        let (mut first, mut second) = (Grant::new(&part), Grant::new(&part));
        for _ in 0..1_024 {
            first.take(2).unwrap();
            second.take(2).unwrap();
        }
        assert_eq!((request.used(), part.ahead()), (4_096, 0));
        assert!(!request.refused());
        assert!(first.take(1).is_err());
    }

    /// Spec (`measure`): a grant's items are a
    /// reservation's to a measurement, and its refills above are no one's: memory allocated
    /// for items it charged, inside a measurement, holds no more than they reserve.
    #[test]
    fn a_measured_operation_holds_what_its_grant_reserves() {
        if !crate::measure::alone() {
            return;
        }
        let request = Envelope::new(Some(64 << 20), None);
        let part = request.part();
        let ((), excess) = crate::measure::measure_within(&request, || {
            let mut grant = Grant::with_workers(&part, 1);
            grant.take(100 * std::mem::size_of::<Vec<u64>>()).unwrap();
            let mut items: Vec<Vec<u64>> = Vec::with_capacity(100);
            for _ in 0..100 {
                grant.take(100 * 8).unwrap();
                items.push(Vec::with_capacity(100));
            }
            assert!(part.ahead() > 0, "room ahead held");
            drop(items);
            drop(grant);
        });
        assert_eq!(excess, 0);
        assert_eq!(request.used(), 0);
    }

    const GIB: usize = 1 << 30;

    /// A request's credit is reserved at the server when taken, in the same charge: another
    /// request is refused what the credit holds, and a request larger than its credit still
    /// grows exactly up to the limit.
    #[test]
    fn a_requests_credit_is_reserved_at_the_server() {
        let server = SharedBudget::new(GIB);
        let credit = credit_cap(&server) / 2;
        assert_eq!(
            credit,
            8 << 10,
            "half the cap: 16 KiB, the 65,536th of 1 GiB"
        );
        let one = Envelope::new(None, Some(Arc::clone(&server)));
        one.charge(1).unwrap();
        assert_eq!(
            server.used(),
            1 + credit,
            "the credit charged with the first byte"
        );
        let other = Envelope::new(None, Some(Arc::clone(&server)));
        let left = GIB - 1 - credit;
        let err = other.charge(left + 1).unwrap_err();
        assert!(
            err.shared,
            "the server refuses what the credit holds: {err}"
        );
        other.charge(left).unwrap();
        assert_eq!(
            (server.used(), other.credit()),
            (GIB, 0),
            "the rest exactly, no credit"
        );
        assert!(other.charge(1).is_err());
        drop(one);
        assert_eq!(
            server.used(),
            left,
            "the first request's byte and credit returned"
        );
    }

    /// Requests charging and releasing at once: the server holds exactly what they hold,
    /// their credits included, never more than its limit, and nothing once they end.
    #[test]
    fn the_limit_holds_exactly_under_concurrent_requests() {
        let limit = 256 << 20;
        let server = SharedBudget::new(limit);
        assert!(credit_cap(&server) > 0, "credits in play");
        let requests: Vec<Envelope> = (0..8)
            .map(|_| Envelope::new(None, Some(Arc::clone(&server))))
            .collect();
        let barrier = std::sync::Barrier::new(requests.len());
        std::thread::scope(|scope| {
            for (i, request) in requests.iter().enumerate() {
                let (barrier, server) = (&barrier, &server);
                scope.spawn(move || {
                    barrier.wait();
                    let mut held = Vec::new();
                    for n in 0usize.. {
                        let bytes = 512 + (n * 7919 + i * 104_729) % (48 << 10);
                        if request.charge(bytes).is_err() {
                            break;
                        }
                        held.push(bytes);
                        assert!(server.used() <= limit, "over the limit");
                        if n % 3 == 0
                            && let Some(bytes) = held.pop()
                        {
                            request.release(bytes);
                        }
                    }
                    assert_eq!(request.used(), held.iter().sum::<usize>());
                });
            }
        });
        let held: usize = requests.iter().map(|r| r.used() + r.credit()).sum();
        assert_eq!(
            server.used(),
            held,
            "the server holds what the requests hold"
        );
        assert!(held <= limit);
        drop(requests);
        assert_eq!(server.used(), 0);
    }

    /// A request's credit goes back however the request ends: released, dropped holding (an
    /// error, a cancellation), after a refusal, its parts' grants and reservations dropped,
    /// and only when its last clone goes.
    #[test]
    fn a_requests_credit_is_returned_on_every_exit() {
        let server = SharedBudget::new(GIB);
        let request = || Envelope::new(None, Some(Arc::clone(&server)));
        let released = request();
        released.charge(100).unwrap();
        released.release(100);
        assert!(server.used() > 0, "credit held while it runs");
        drop(released);
        assert_eq!(server.used(), 0, "released, then ended");
        let holding = request();
        holding.charge(5_000).unwrap();
        drop(holding);
        assert_eq!(server.used(), 0, "ended holding");
        let refused = request();
        refused.charge(10).unwrap();
        assert!(refused.charge(GIB).is_err());
        assert_eq!(server.used(), 10, "a refusal returns the credit");
        refused.charge(5).unwrap();
        assert_eq!(
            server.used(),
            15,
            "and the request charges exactly from then on"
        );
        drop(refused);
        assert_eq!(server.used(), 0, "ended after a refusal");
        let parted = request();
        {
            let part = parted.part();
            let mut grant = Grant::with_workers(&part, 1);
            grant.take(3_000).unwrap();
            let mut kept = Reservation::new(&part);
            kept.charge(700).unwrap();
        }
        let clone = parted.clone();
        drop(parted);
        assert!(server.used() > 0, "a clone still runs");
        drop(clone);
        assert_eq!(server.used(), 0, "its parts ended, then it");
    }

    /// A lookup's charges and releases within its credit write the server's budget only
    /// when the credit is taken and when it is returned; under a 256 MiB limit every charge
    /// stays exact, as without a credit.
    #[test]
    fn a_request_writes_the_server_only_for_its_credit() {
        let server = SharedBudget::new(GIB);
        let request = Envelope::new(None, Some(Arc::clone(&server)));
        let before = writes::made();
        for _ in 0..1_000 {
            request.charge(200).unwrap();
            request.release(200);
        }
        assert_eq!(writes::made() - before, 1, "one charge took the credit");
        drop(request);
        assert_eq!(writes::made() - before, 2, "one release returned it");
        assert_eq!(server.used(), 0);
        let small = SharedBudget::new(32 << 20);
        let request = Envelope::new(None, Some(Arc::clone(&small)));
        request.charge(200).unwrap();
        assert_eq!(small.used(), 200, "exact under 256 MiB");
    }

    /// An exact envelope (one that lives as long as its store) takes no credit: the server
    /// holds exactly what it holds after every charge and release, each of which writes the
    /// server's budget.
    #[test]
    fn an_exact_envelope_writes_the_server_per_charge() {
        let server = SharedBudget::new(GIB);
        let kept = Envelope::exact(None, Some(Arc::clone(&server)));
        let before = writes::made();
        for n in 1..=10 {
            kept.charge(200).unwrap();
            assert_eq!(server.used(), 200, "exact after charge {n}");
            kept.release(200);
            assert_eq!(server.used(), 0, "exact after release {n}");
        }
        assert_eq!(
            writes::made() - before,
            20,
            "one write per charge and release"
        );
        assert_eq!(kept.credit(), 0);
    }

    /// The server's used counter, written by every request's charge and return, shares its
    /// 128 bytes (a pair of cache lines) with nothing else of the budget: not the limit every
    /// charge reads, not the peak.
    #[test]
    fn the_servers_used_counter_has_its_cache_lines_to_itself() {
        let server = SharedBudget::new(GIB);
        // A field's bytes, as addresses.
        fn bytes<T>(field: &T) -> std::ops::Range<usize> {
            let at = std::ptr::from_ref(field).addr();
            at..at + size_of_val(field)
        }
        let used = bytes(&*server.used);
        assert_eq!(used.start % 128, 0, "used starts its 128 bytes");
        // The 128-byte blocks used's bytes lie in.
        let blocks = used.start / 128 * 128..used.end.next_multiple_of(128);
        for (name, other) in [
            ("limit", bytes(&server.limit)),
            ("resolve", bytes(&server.resolve)),
            ("peak", bytes(&server.peak)),
            ("parent", bytes(&server.parent)),
        ] {
            let apart = other.end <= blocks.start || blocks.end <= other.start;
            assert!(apart, "{name} {other:x?} within used's {blocks:x?}");
        }
    }

    /// Every counter a budget's charges write (`used`, `peak`, `ahead`, `credit`) lies in
    /// 128-byte blocks that hold none of the words charges only read (`limit`, `parent`,
    /// `credit_cap`, `refused`, `optional`, `credits`, `beside`). Because
    /// `align_of::<Budget>() >= 128`, this holds for every allocation address, whether on the
    /// stack or inside an `Arc`.
    #[test]
    fn charges_write_counters_on_blocks_no_read_word_shares() {
        println!(
            "Budget layout: size={} align={}",
            size_of::<Budget>(),
            align_of::<Budget>()
        );

        // The 128-byte block indices covered by `[addr, addr + size_of_val)`.
        fn block_indices<T>(field: &T) -> std::collections::BTreeSet<usize> {
            let start = std::ptr::from_ref(field).addr();
            let end = start + size_of_val(field);
            assert!(start < end, "non-empty field");
            (start / 128..=(end - 1) / 128).collect()
        }

        let check = |label: &str, budget: &Budget| {
            let mut hot = std::collections::BTreeSet::new();
            hot.extend(block_indices(&budget.taken.used));
            hot.extend(block_indices(&budget.taken.peak));
            hot.extend(block_indices(&budget.taken.ahead));
            let credit_word: &AtomicUsize = &budget.credit;
            hot.extend(block_indices(credit_word));

            let mut cold = std::collections::BTreeSet::new();
            cold.extend(block_indices(&budget.limit));
            cold.extend(block_indices(&budget.parent));
            cold.extend(block_indices(&budget.credit_cap));
            cold.extend(block_indices(&budget.refused));
            cold.extend(block_indices(&budget.optional));
            cold.extend(block_indices(&budget.credits));
            cold.extend(block_indices(&budget.beside));

            assert!(
                hot.is_disjoint(&cold),
                "{label}: hot blocks {hot:?} share a 128-byte block with cold fields {cold:?}"
            );
            assert_eq!(
                std::ptr::from_ref(budget).addr() % 128,
                0,
                "{label}: Budget address is 128-byte aligned"
            );
        };

        let on_stack = Budget::new(1 << 20);
        check("value", &on_stack);

        let in_arc = Arc::new(Budget::new(1 << 20));
        check("Arc<Budget>", &in_arc);

        assert!(
            align_of::<Budget>() >= 128,
            "Budget alignment {} is under 128 bytes",
            align_of::<Budget>()
        );
    }

    /// Workers of one request that all find its credit empty take a new one at once: what
    /// they add settles at most at the cap, the rest returned to the server.
    #[test]
    fn concurrent_refills_of_one_request_keep_at_most_the_cap() {
        let server = SharedBudget::new(GIB);
        let cap = credit_cap(&server);
        let request = Envelope::new(None, Some(Arc::clone(&server)));
        let workers = 3;
        let barrier = Arc::new(std::sync::Barrier::new(workers));
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let (request, barrier) = (&request, Arc::clone(&barrier));
                scope.spawn(move || {
                    // Each holds before adding until all have charged a new credit.
                    seam::set(move || {
                        barrier.wait();
                    });
                    request.charge(1).unwrap();
                });
            }
        });
        assert!(
            request.credit() <= cap,
            "{} past the cap {cap}",
            request.credit()
        );
        assert_eq!(server.used(), request.used() + request.credit());
        drop(request);
        assert_eq!(server.used(), 0);
    }

    /// A request refused while a worker is about to add a new credit keeps none: the late
    /// addition is returned, and the server holds only what the request holds.
    #[test]
    fn a_refused_request_keeps_no_credit_added_late() {
        let server = SharedBudget::new(GIB);
        let request = Envelope::new(Some(2), Some(Arc::clone(&server)));
        let (at, arrived) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let request = &request;
            let worker = scope.spawn(move || {
                seam::set(move || {
                    at.send(()).unwrap();
                    wait.recv().unwrap();
                });
                request.charge(1).unwrap();
            });
            arrived.recv().unwrap();
            // Past its own limit: refused, its credit (still empty) returned.
            assert!(request.charge(2).is_err());
            go.send(()).unwrap();
            worker.join().unwrap();
        });
        assert!(request.refused());
        assert_eq!((request.credit(), server.used()), (0, 1));
    }

    /// A release that adds to the credit as the request is refused: returned too.
    #[test]
    fn a_release_into_a_refused_requests_credit_is_returned() {
        let server = SharedBudget::new(GIB);
        let request = Envelope::new(Some(2), Some(Arc::clone(&server)));
        request.charge(1).unwrap();
        assert!(request.credit() > 0, "a credit taken");
        let (at, arrived) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let request = &request;
            let worker = scope.spawn(move || {
                seam::set(move || {
                    at.send(()).unwrap();
                    wait.recv().unwrap();
                });
                request.release(1);
            });
            arrived.recv().unwrap();
            assert!(request.charge(3).is_err());
            go.send(()).unwrap();
            worker.join().unwrap();
        });
        assert!(request.refused());
        assert_eq!((request.credit(), server.used()), (0, 0));
    }

    /// An optional part charges on its request's credit like any part, and a refusal above
    /// it, at the server or at the request's own limit, leaves the request as it was: not
    /// refused, its credit neither spent nor returned, so the request's own charges still
    /// draw on the credit without writing the server. Only a refusal the request records
    /// returns the credit.
    #[test]
    fn an_optional_refusal_leaves_the_requests_credit_and_flag() {
        let server = SharedBudget::new(GIB);
        let request = Envelope::new(Some(1 << 20), Some(Arc::clone(&server)));
        request.charge(1).unwrap();
        let credit = credit_cap(&server) / 2;
        assert_eq!(
            request.credit(),
            credit,
            "a credit taken with the first byte"
        );
        let optional = request.optional_part();
        let mut held = Reservation::new(&optional);
        let before = writes::made();
        held.charge(credit / 2).unwrap();
        assert_eq!(
            writes::made(),
            before,
            "within the credit: the server unwritten"
        );
        let credit = credit - credit / 2;
        assert_eq!(request.credit(), credit);
        // Another request leaves the server no room.
        let other = Envelope::exact(None, Some(Arc::clone(&server)));
        other.charge(GIB - server.used()).unwrap();
        let err = held.charge(2 * credit).unwrap_err();
        assert!(err.shared, "the server's refusal: {err}");
        assert!(optional.refused() && !request.refused());
        assert_eq!(
            (request.credit(), server.used()),
            (credit, GIB),
            "the credit kept, nothing charged"
        );
        let err = held.charge(2 << 20).unwrap_err();
        assert!(
            !err.shared && err.limit == 1 << 20,
            "the request's limit: {err}"
        );
        assert!(!request.refused());
        assert_eq!(request.credit(), credit, "kept at the request's limit too");
        let before = writes::made();
        request.charge(credit).unwrap();
        assert_eq!(
            writes::made(),
            before,
            "the request's own charge on the credit"
        );
        assert_eq!(request.credit(), 0);
        // A refusal the request records returns what credit it holds.
        request.release(credit);
        assert_eq!(request.credit(), credit);
        assert!(request.charge(2 << 20).is_err());
        assert!(request.refused());
        assert_eq!(request.credit(), 0, "returned at the request's own refusal");
        drop(held);
        drop((optional, request, other));
        assert_eq!(server.used(), 0);
    }

    /// A credit an optional part's charge adds late, while a sibling is refused: kept when
    /// the refusal was the request's own optional one (unrecorded), returned when the
    /// request recorded it. Either way the server holds exactly what the request holds.
    #[test]
    fn a_credit_added_late_by_an_optional_part_follows_the_requests_refusal() {
        for recorded in [true, false] {
            let server = SharedBudget::new(GIB);
            let request = Envelope::new(Some(2), Some(Arc::clone(&server)));
            // Ends on this thread: its release adds no credit where the seam holds.
            let optional = request.optional_part();
            let (at, arrived) = std::sync::mpsc::channel();
            let (go, wait) = std::sync::mpsc::channel::<()>();
            std::thread::scope(|scope| {
                let (request, optional) = (&request, &optional);
                let worker = scope.spawn(move || {
                    seam::set(move || {
                        at.send(()).unwrap();
                        wait.recv().unwrap();
                    });
                    // Takes a new credit for the request, held before adding it.
                    optional.charge(1).unwrap();
                });
                arrived.recv().unwrap();
                // Past the request's own limit of 2: recorded by the request itself, not
                // above an optional part.
                let refused = match recorded {
                    true => request.charge(2),
                    false => request.optional_part().charge(2),
                };
                assert!(refused.is_err());
                go.send(()).unwrap();
                worker.join().unwrap();
            });
            assert_eq!(request.refused(), recorded);
            match recorded {
                true => assert_eq!(request.credit(), 0, "returned after the refusal"),
                false => assert!(request.credit() > 0, "kept: the request goes on"),
            }
            assert_eq!(server.used(), request.used() + request.credit());
            drop((optional, request));
            assert_eq!(server.used(), 0);
        }
    }

    /// Spec (`docs/architecture/contracts.md`, "The budget's resolution"): how early a
    /// request can be refused near a limit is the grants' spare and the envelopes' credit;
    /// a charge a level refuses isn't among them. So a charge the queries' pool refuses
    /// never refuses another at the process: with the process at 20 of 100 and the pool at
    /// 20 of 50, a query's 40 is refused at the pool, and a charge of 50 at the process fits
    /// in either order (after the refusal, or before it), so it is admitted while the
    /// query's charge is under way. It is charged where the pool reads its limit, found
    /// lazily here, so the order is exact, with no timing.
    #[test]
    fn a_charge_the_pool_refuses_never_refuses_another_at_the_process() {
        use std::cell::{Cell, RefCell};
        thread_local! {
            static PROCESS: RefCell<Option<Arc<SharedBudget>>> = const { RefCell::new(None) };
            static SECOND: Cell<Option<bool>> = const { Cell::new(None) };
        }
        /// The pool's limit, read during the query's charge: the second charge, there.
        fn capacity() -> Reading {
            PROCESS.with(|process| {
                if let Some(process) = process.borrow().as_ref() {
                    let admitted = process.charge(50).is_ok();
                    if admitted {
                        process.release(50);
                    }
                    SECOND.with(|second| second.set(Some(admitted)));
                }
            });
            Ok(u64::MAX)
        }
        let process = SharedBudget::new(100);
        process.charge(20).unwrap();
        let pool = SharedBudget {
            limit: AtomicUsize::new(UNRESOLVED),
            resolve: Some(Resolve {
                explicit: Some(50),
                capacity,
            }),
            used: Line(Held::new(20)),
            peak: AtomicUsize::new(20),
            parent: Some(Arc::clone(&process)),
        };
        PROCESS.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&process)));
        let query = pool.charge(40);
        PROCESS.with(|slot| *slot.borrow_mut() = None);
        // The premises: the second charge was made during the query's, and the pool
        // refused the query's 40.
        let second = SECOND
            .with(Cell::get)
            .expect("the pool's limit wasn't read");
        let refused = query.expect_err("the pool admitted 40 past its limit");
        assert_eq!((refused.limit, refused.used), (50, 20), "{refused:?}");
        assert!(
            second,
            "a charge of 50 at the process, room for it in either order, was refused"
        );
        assert_eq!((process.used(), pool.used()), (20, 20), "left charged");
    }

    /// Spec (as above): a charge the queries' pool refuses never holds room at the process,
    /// for any limit, given or found lazily; the process's recorded peak never shows it.
    /// With the process at 20 and the pool at 20 of 50, the pool's refusal of 40 leaves the
    /// process's peak at 20, and nothing charged.
    #[test]
    fn a_charge_the_pool_refuses_never_reaches_the_process() {
        let process = SharedBudget::new(100);
        let pool = SharedBudget::within(50, Arc::clone(&process));
        pool.charge(20).unwrap();
        // The premise: the pool refused the 40.
        let refused = pool
            .charge(40)
            .expect_err("the pool admitted 40 past its limit");
        assert_eq!((refused.limit, refused.used), (50, 20), "{refused:?}");
        assert_eq!(
            process.peak(),
            20,
            "the process held a charge the pool refused"
        );
        assert_eq!((process.used(), pool.used()), (20, 20), "left charged");
    }

    /// The pool at 20 of 50 within the process at 90 of 100.
    fn pool_within_a_full_process() -> (Arc<SharedBudget>, Arc<SharedBudget>) {
        let process = SharedBudget::new(100);
        let pool = SharedBudget::within(50, Arc::clone(&process));
        pool.charge(20).unwrap();
        process.charge(70).unwrap();
        (process, pool)
    }

    /// Another charge of `bytes` at `pool`, on a thread of its own, started where the next
    /// charge or refill on this thread has taken the pool's step and not the process's; that
    /// one goes on once the other waits on it or was decided (a deadline fails the test). Its
    /// handle: whether it was admitted (and then still held).
    fn other_charge_between_levels(
        pool: &Arc<SharedBudget>,
        bytes: usize,
    ) -> std::rc::Rc<std::cell::RefCell<Option<std::thread::JoinHandle<bool>>>> {
        use std::time::{Duration, Instant};
        let handle = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (pool, slot) = (Arc::clone(pool), std::rc::Rc::clone(&handle));
        seam::between_levels_once(move || {
            let other = Arc::clone(&pool);
            let thread = std::thread::spawn(move || other.charge(bytes).is_ok());
            let deadline = Instant::now() + Duration::from_secs(30);
            while pool.used.waiting.load(Ordering::SeqCst) == 0 && !thread.is_finished() {
                assert!(
                    Instant::now() < deadline,
                    "the other charge neither waited nor was decided"
                );
                std::thread::yield_now();
            }
            *slot.borrow_mut() = Some(thread);
        });
        handle
    }

    /// Spec (as above), the other way round: a charge the process refuses never refuses
    /// another at the queries' pool. With the process at 90 of 100 and the pool at 20 of 50,
    /// a query's 25 is refused at the process, and another's 10 fits both in either order
    /// (30 and 100 after the refusal; before it, the 25 refused all the same), so it is
    /// admitted, or made to wait until the 25 is decided. The other charge starts between
    /// the 25's steps at the pool and at the process, so the order is exact, with no timing.
    #[test]
    fn a_charge_the_process_refuses_never_refuses_another_at_the_pool() {
        let (process, pool) = pool_within_a_full_process();
        let other = other_charge_between_levels(&pool, 10);
        let query = pool.charge(25);
        // The premises: the other charge was made during the query's, and the process
        // refused the query's 25.
        let second = other
            .borrow_mut()
            .take()
            .expect("the query's charge didn't pass between the levels")
            .join()
            .expect("the other charge panicked");
        let refused = query.expect_err("the process admitted 25 past its limit");
        assert_eq!((refused.limit, refused.used), (100, 90), "{refused:?}");
        assert!(
            second,
            "a charge of 10 at the pool, room for it in either order, was refused"
        );
        assert_eq!(
            (process.used(), pool.used()),
            (100, 30),
            "the 10 held, the 25 not"
        );
    }

    /// Spec (as above): the pool's room, which a native join reads to size its work, is the
    /// room of a serial order: it never shows a charge under way that the process then
    /// refuses. With the process at 90 of 100 and the pool at 20 of 50, a query's 25 is
    /// refused at the process; read between its two steps, the pool's room is 10 (the
    /// process's), as before the 25 and after it.
    #[test]
    fn the_pools_room_never_shows_a_charge_the_process_refuses() {
        let (process, pool) = pool_within_a_full_process();
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let (reader, at) = (Arc::clone(&pool), std::rc::Rc::clone(&seen));
        seam::between_levels_once(move || at.set(Some(reader.remaining())));
        let query = pool.charge(25);
        // The premises: the room was read during the query's charge, which the process
        // refused.
        let room = seen
            .get()
            .expect("the query's charge didn't pass between the levels");
        let refused = query.expect_err("the process admitted 25 past its limit");
        assert_eq!((refused.limit, refused.used), (100, 90), "{refused:?}");
        assert_eq!(
            room, 10,
            "the pool's room showed a charge the process refused"
        );
        assert_eq!((process.used(), pool.used()), (90, 20), "left charged");
    }

    /// Spec (as above): a recorded peak holds only what every level admitted. A refill at
    /// the pool (20 of 50) takes at most half its room, 15; the process (90 of 100) grants
    /// half of its room, 5: the pool then holds 25, and its peak is 25, never the 35 the
    /// process didn't grant.
    #[test]
    fn a_refill_records_in_the_pools_peak_only_what_the_process_granted() {
        let (process, pool) = pool_within_a_full_process();
        let got = pool.take_up_to(15);
        // The premise: the process granted 5 of the 15.
        assert_eq!(
            (got, pool.used(), process.used()),
            (5, 25, 95),
            "the refill"
        );
        assert_eq!(
            pool.peak(),
            25,
            "the pool's peak holds what the process didn't grant"
        );
    }

    /// Spec (as above): a recorded peak is a level the budget held. The pool holds 20 of 50;
    /// a query's 25 is charged while those 20 are released between its steps at the pool
    /// and at the process: the pool held 20, then nothing, then 25, so its peak is 25, never
    /// the 45 of the 20 and the 25 together.
    #[test]
    fn a_charges_peak_is_a_level_the_pool_held() {
        let process = SharedBudget::new(100);
        let pool = SharedBudget::within(50, Arc::clone(&process));
        pool.charge(20).unwrap();
        let releaser = Arc::clone(&pool);
        seam::between_levels_once(move || releaser.release(20));
        pool.charge(25).unwrap();
        // The premise: the 20 were released and the 25 admitted.
        assert_eq!((pool.used(), process.used()), (25, 25), "the charges");
        assert_eq!(pool.peak(), 25, "the pool's peak is a level it never held");
    }

    /// Spec (`docs/limits.md`, budgets): the pool never holds more than its limit, however
    /// many charges arrive at once. With the pool at 20 of 50, a query's 25 fits; another's
    /// 10, made between the 25's steps, fits only if the 25 isn't: exactly one of the two is
    /// admitted, and the pool holds what it admitted, at most 50.
    #[test]
    fn charges_at_once_never_take_the_pool_past_its_limit() {
        let process = SharedBudget::new(100);
        let pool = SharedBudget::within(50, Arc::clone(&process));
        pool.charge(20).unwrap();
        let other = other_charge_between_levels(&pool, 10);
        let query = pool.charge(25).is_ok();
        let second = other
            .borrow_mut()
            .take()
            .expect("the query's charge didn't pass between the levels")
            .join()
            .expect("the other charge panicked");
        assert!(
            pool.used() <= 50,
            "the pool holds {} of its 50",
            pool.used()
        );
        assert!(query != second, "admitted: the 25 {query}, the 10 {second}");
        let admitted = if query { 25 } else { 10 };
        assert_eq!(
            (pool.used(), process.used()),
            (20 + admitted, 20 + admitted),
            "held beside what was admitted"
        );
    }

    /// A charge of `bytes` at `pool` on a thread of its own, held between its steps at the
    /// pool and at the level above (the pool's lock taken) until the sender is used or
    /// dropped. Its handle: whether it was admitted.
    fn charge_held_between_levels(
        pool: &Arc<SharedBudget>,
        bytes: usize,
    ) -> (std::thread::JoinHandle<bool>, std::sync::mpsc::Sender<()>) {
        use std::sync::mpsc;
        let (holding, held) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let holder = {
            let pool = Arc::clone(pool);
            std::thread::spawn(move || {
                seam::between_levels_once(move || {
                    holding.send(()).unwrap();
                    let _ = wait.recv();
                });
                pool.charge(bytes).is_ok()
            })
        };
        if held.recv_timeout(HANDSHAKE).is_err() {
            let _ = go.send(());
            panic!("the holder didn't pass between the levels");
        }
        (holder, go)
    }

    /// How long a contention test waits for any one step of another thread.
    const HANDSHAKE: std::time::Duration = std::time::Duration::from_secs(10);

    /// Waits until `done`, at most [`HANDSHAKE`]; else lets the holder go on (`go`), so no
    /// thread is left waiting on it, and fails the test with `what`.
    fn until_or_fail(done: impl Fn() -> bool, go: &std::sync::mpsc::Sender<()>, what: &str) {
        let deadline = std::time::Instant::now() + HANDSHAKE;
        while !done() {
            if std::time::Instant::now() >= deadline {
                let _ = go.send(());
                panic!("{what}");
            }
            std::thread::yield_now();
        }
    }

    /// Spec (this file: a refill "never refused" and "never waiting"): a refill may go
    /// without, so never waits for it. While another charge holds the pool between its
    /// steps, a refill at the pool returns at once with nothing taken.
    #[test]
    fn a_refill_never_waits_for_the_pool() {
        let process = SharedBudget::new(100);
        let pool = SharedBudget::within(50, Arc::clone(&process));
        let (holder, go) = charge_held_between_levels(&pool, 5);
        let refill = {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || pool.take_up_to(10))
        };
        until_or_fail(|| refill.is_finished(), &go, "a refill waited for the pool");
        let taken = refill.join().expect("the refill panicked");
        go.send(()).unwrap();
        until_or_fail(|| holder.is_finished(), &go, "the holder wasn't decided");
        // The premise: the holder's charge, held meanwhile, is then admitted.
        assert!(holder.join().expect("the holder panicked"), "the holder");
        assert_eq!(taken, 0, "taken while the pool was held");
        assert_eq!((pool.used(), process.used()), (5, 5), "left charged");
    }

    /// Spec (this file: an optional charge "never waits for room"; it may wait for a shared
    /// level's lock, held across two atomic steps): made while another charge holds the pool
    /// between its steps, an optional charge within the pool waits for the pool's lock, and
    /// once it frees takes its growth where there is room, rather than going without.
    #[test]
    fn an_optional_charge_waits_for_the_pools_lock_then_takes_its_growth() {
        let process = SharedBudget::new(100);
        let pool = SharedBudget::within(50, Arc::clone(&process));
        let (holder, go) = charge_held_between_levels(&pool, 5);
        let optional = {
            let (pool, process) = (Arc::clone(&pool), Arc::clone(&process));
            std::thread::spawn(move || {
                let budget = Budget::new(usize::MAX).within(Some(Arc::clone(&pool)));
                // Read while the growth is still held, before the budget releases it.
                (budget.try_take(4), pool.used(), process.used())
            })
        };
        let didnt_wait = "the optional charge didn't wait for the pool's lock";
        until_or_fail(
            || pool.used.waiting.load(Ordering::SeqCst) > 0 || optional.is_finished(),
            &go,
            didnt_wait,
        );
        if pool.used.waiting.load(Ordering::SeqCst) == 0 {
            let _ = go.send(());
            panic!("{didnt_wait}");
        }
        go.send(()).unwrap();
        until_or_fail(
            || optional.is_finished() && holder.is_finished(),
            &go,
            "the optional charge or the holder wasn't decided once the lock freed",
        );
        let taken = optional.join().expect("the optional charge panicked");
        // The premise: the holder's charge, held meanwhile, is then admitted.
        assert!(holder.join().expect("the holder panicked"), "the holder");
        assert_eq!(taken, (true, 9, 9), "the growth, taken once the lock freed");
        assert_eq!((pool.used(), process.used()), (5, 5), "left charged");
    }
}
