use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nrese_engine::engine::PublicationListener;
use nrese_engine::{Snapshot, TermId, Transaction};
use nrese_exec::cell::{Build, BuildCell, Claim, End, Ended, Joined, Kind};
use nrese_exec::memory::MemoryStopCause;
use nrese_exec::terminal::{Guard, STOP_POLL, terminal};
use nrese_reasoner::RuleProgram;
use nrese_reasoner::delta::Interrupted;
use nrese_reasoner::eval::{GroundProgram, OperationStop};
use parking_lot::{Mutex, ReentrantMutex};

use crate::reasoning::Program;
use crate::{StoreError, StoreService};

pub(super) type GroundKey = (u64, Option<TermId>);
type Entry = Option<(GroundKey, Arc<GroundProgram>)>;

pub(super) fn ground_key(snapshot: &Snapshot) -> GroundKey {
    let identity = snapshot.identity();
    (identity.revision, identity.equality)
}

pub(super) fn cached(entry: &Entry, key: GroundKey) -> Option<&Arc<GroundProgram>> {
    entry.as_ref().filter(|(at, _)| *at == key).map(|(_, p)| p)
}

/// How a build ended, as the writes that waited on it are told: each reads its own build's.
pub(super) enum Built {
    /// The program, kept in the entry.
    Program,
    /// Stopped for memory: past the limit, or the memory unread.
    Stopped(MemoryStopCause),
}

/// The end of a build the memory stop `error` ended, with its cause, which a waiting
/// write's refusal ([`StoreService::interruption_refusal`]) names; empty for any other.
fn stopped(error: Option<&StoreError>) -> End<Built> {
    let cause = match error {
        Some(StoreError::MemoryUnreadable { .. }) => MemoryStopCause::Unread,
        Some(StoreError::ProcessMemoryLimit { .. }) => MemoryStopCause::OverLimit,
        _ => return End::Empty,
    };
    End::Unkept(Some(Arc::new(Built::Stopped(cause))))
}

#[derive(Clone)]
enum Handoff {
    Covered,
    Joined(Arc<Build<Built>>),
    Failed,
    Retired,
}

pub(super) struct Preparation {
    // The pipeline clears this before releasing its last store reference.
    store: Mutex<Weak<StoreService>>,
    pub(super) rules: Option<RuleProgram>,
    program: OnceLock<Program>,
    pub(super) entry: Mutex<Entry>,
    pub(super) failed: Mutex<Option<GroundKey>>,
    pub(super) commit_groundings: AtomicU64,
    pub(super) builds: BuildCell<(), Built>,
    retired: AtomicBool,
    // Keep retiring exclusive with installing prepared work, and with a commit from its
    // claim until it is published. True once the store is removed: no commit is claimed.
    pub(super) installation: Mutex<bool>,
    // Only this thread defers its own commit notification until its entry is tagged.
    pub(super) tagging: ReentrantMutex<()>,
}

impl std::fmt::Debug for Preparation {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("Preparation").finish_non_exhaustive()
    }
}

impl Preparation {
    pub(super) fn new(store: &Arc<StoreService>, rules: Option<RuleProgram>) -> Self {
        Self {
            store: Mutex::new(Arc::downgrade(store)),
            rules,
            program: OnceLock::new(),
            entry: Mutex::default(),
            failed: Mutex::default(),
            commit_groundings: AtomicU64::default(),
            builds: BuildCell::default(),
            retired: AtomicBool::default(),
            installation: Mutex::default(),
            tagging: ReentrantMutex::default(),
        }
    }

    pub(super) fn close(&self) {
        *self.store.lock() = Weak::new();
    }

    pub(super) fn retire(&self, removed: bool) {
        let mut installation = self.installation.lock();
        *installation |= removed;
        self.retired.store(true, Ordering::Release);
    }

    pub(super) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn with_store<T>(&self, run: impl FnOnce(&StoreService) -> T) -> Option<T> {
        let store = self.store.lock();
        store.upgrade().as_deref().map(run)
    }

    pub(super) fn register(self: &Arc<Self>, store: &StoreService) {
        if self.rules.is_some() && !store.config().replica {
            let listener: Arc<dyn PublicationListener> = self.clone();
            store.engine().listen_publications(&listener);
            self.wake();
        }
    }

    pub(super) fn compiled(
        &self,
        store: &StoreService,
        rules: &RuleProgram,
        tx: &Transaction<'_>,
    ) -> Result<&Program, StoreError> {
        if let Some(program) = self.program.get() {
            return Ok(program);
        }
        let config = store.config();
        let program = Program::compile(rules, &|term| tx.intern(term))
            .hiding_unnamed_classes(config.hide_unnamed_classes)
            .map_err(|error| store.interruption_refusal(error))?
            .by_representatives(config.equality_by_representatives)
            .storing_representatives(config.equality_compact);
        Ok(self.program.get_or_init(|| program))
    }

    pub(super) fn join(
        self: &Arc<Self>,
        store: &StoreService,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), StoreError> {
        let (handoff, reply) = terminal(|| Handoff::Failed);
        #[cfg(any(test, feature = "fault-points"))]
        let told = super::write_program_hooks::take_own(super::write_program_hooks::Stage::Told);
        self.launch(Some(reply))?;
        let outcome = handoff.wait_stopped(stop);
        let build = match outcome {
            Some(Handoff::Joined(build)) => build,
            Some(Handoff::Failed) => {
                store.engine().check_writable()?;
                return Err(abandoned());
            }
            Some(Handoff::Covered | Handoff::Retired) | None => return Ok(()),
        };
        let joined = build.join(None, stop);
        #[cfg(any(test, feature = "fault-points"))]
        if let Some(told) = told {
            told();
        }
        match joined {
            Joined::Told(Ended::End(End::Unkept(Some(built)))) => match *built {
                Built::Stopped(cause) => Err(store.interruption_refusal(Interrupted {
                    memory: Some(cause),
                })),
                Built::Program => Ok(()),
            },
            // No cause known: the server's fault, never the limit's promise of a retry.
            Joined::Told(Ended::End(End::Empty) | Ended::Abandoned) => Err(abandoned()),
            _ => Ok(()),
        }
    }

    fn launch(self: &Arc<Self>, reply: Option<Guard<Handoff>>) -> std::io::Result<()> {
        let prep = Arc::clone(self);
        #[cfg(any(test, feature = "fault-points"))]
        let hooks = super::write_program_hooks::take();
        std::thread::Builder::new()
            .name("nrese-write-program".into())
            .spawn(move || {
                #[cfg(any(test, feature = "fault-points"))]
                super::write_program_hooks::install(hooks);
                prep.run(reply);
                #[cfg(any(test, feature = "fault-points"))]
                super::write_program_hooks::run(super::write_program_hooks::Stage::Returned);
            })
            .map(drop)
    }

    fn run(&self, mut reply: Option<Guard<Handoff>>) {
        #[cfg(any(test, feature = "fault-points"))]
        super::write_program_hooks::run(super::write_program_hooks::Stage::BeforeClaim);
        let requested = reply.is_some();
        let rules = self.rules.as_ref().expect("preparation requires rules");
        while !self.is_retired() {
            let Some((key, current)) = self.with_store(|store| {
                (
                    ground_key(&store.engine().snapshot()),
                    store.engine().check_writable().is_ok()
                        && (requested || store.reasoning_is_current(rules)),
                )
            }) else {
                break;
            };
            #[cfg(any(test, feature = "fault-points"))]
            super::write_program_hooks::run(super::write_program_hooks::Stage::BeforeLookup);
            if cached(&self.entry.lock(), key).is_some() {
                if let Some(reply) = reply {
                    reply.finish(Handoff::Covered);
                }
                return;
            }
            // A write that committed since the head was read moved the entry to its own
            // head: look that one up.
            if self.with_store(|store| ground_key(&store.engine().snapshot())) != Some(key) {
                continue;
            }
            if !current || (!requested && *self.failed.lock() == Some(key)) {
                return;
            }
            let (build, owner) = match self.builds.claim((), Kind::Opaque, || {
                let entry = self.entry.try_lock()?;
                cached(&entry, key).map(|_| Some(Arc::new(Built::Program)))
            }) {
                Claim::Wait(build) => (build, None),
                Claim::Build(builder) => (builder.handle(), Some(builder)),
            };
            if let Some(reply) = reply.take() {
                reply.finish(Handoff::Joined(build.clone()));
            }
            if let Some(owner) = owner {
                let mut pinned = key;
                // The cell reports abandonment. Retain its key before releasing the claim.
                let end = catch_unwind(AssertUnwindSafe(|| self.build(&mut pinned, requested)));
                if matches!(end, Ok(End::Empty | End::Unkept(_)) | Err(_)) {
                    *self.failed.lock() = Some(pinned);
                }
                if let Ok(end) = end {
                    owner.end(end);
                }
            }
            if requested || matches!(build.join(None, &|| self.is_retired()), Joined::Left) {
                return;
            }
        }
        if let Some(reply) = reply {
            reply.finish(Handoff::Retired);
        }
    }

    fn build(&self, pinned: &mut GroundKey, requested: bool) -> End<Built> {
        let rules = self.rules.as_ref().expect("preparation requires rules");
        let mut pin = |store: &StoreService| {
            // Asked first: a log that takes no more writes has no idle slot to wait for.
            if store.engine().check_writable().is_err() {
                return Err(Some(End::Later));
            }
            let tx = store.engine().transaction_if_idle().ok_or(None)?;
            if self.is_retired()
                || !store.reasoning_is_current_held(tx.writer().expect("writer"), rules)
            {
                return Err(Some(End::Later));
            }
            let base = tx.base();
            *pinned = ground_key(base);
            if cached(&self.entry.lock(), *pinned).is_some() {
                return Err(Some(End::Kept(Arc::new(Built::Program))));
            }
            if *self.failed.lock() == Some(*pinned) {
                if !requested {
                    // Not retried unasked; a write that joined prepares for itself.
                    return Err(Some(End::Later));
                }
                *self.failed.lock() = None;
            }
            let program = match self.compiled(store, rules, &tx) {
                Ok(program) => program,
                Err(error) => return Err(Some(stopped(Some(&error)))),
            };
            Ok((base.clone(), program, store.memory_stop()))
        };
        let (base, program, memory) = loop {
            match self.with_store(&mut pin) {
                Some(Ok(pinned)) => break pinned,
                Some(Err(Some(end))) => return end,
                Some(Err(None)) if !self.is_retired() => {
                    #[cfg(test)]
                    super::write_program_hooks::run(
                        super::write_program_hooks::Stage::WaitingForWriter,
                    );
                    std::thread::sleep(STOP_POLL);
                }
                _ => return End::Later,
            }
        };
        let key = *pinned;
        let head = || self.with_store(|store| ground_key(&store.engine().snapshot()));
        let moved = || head() != Some(key);
        let stop = || {
            #[cfg(any(test, feature = "fault-points"))]
            super::write_program_hooks::run(super::write_program_hooks::Stage::DuringGrounding);
            self.is_retired() || moved() || memory.exceeded()
        };
        let room = || memory.room();
        let operation = OperationStop::new(&stop).within(&room);
        let built = program.ground_program_until(&base, &|| operation.fired());
        #[cfg(any(test, feature = "fault-points"))]
        super::write_program_hooks::run(super::write_program_hooks::Stage::BeforeInstall);
        let mut entry = self.entry.lock();
        let _installation = self.installation.lock();
        if self.is_retired() || moved() {
            return End::Later;
        }
        let Ok(built) = built else {
            return stopped(memory.error(operation.interrupted()).as_ref());
        };
        *entry = Some((key, Arc::new(built)));
        End::Kept(Arc::new(Built::Program))
    }

    fn wake(self: &Arc<Self>) {
        if let Err(error) = self.launch(None) {
            tracing::error!(%error, "starting write program preparation failed");
        }
    }

    pub(super) fn covers(&self, key: GroundKey) -> bool {
        self.entry
            .try_lock()
            .is_some_and(|entry| cached(&entry, key).is_some())
    }
}

impl PublicationListener for Preparation {
    fn published(self: Arc<Self>, revision: u64, reading: Option<TermId>) {
        if !self.tagging.is_owned_by_current_thread()
            && !self.is_retired()
            && !self.covers((revision, reading))
        {
            self.wake();
        }
    }
}

fn abandoned() -> StoreError {
    std::io::Error::other("write program preparation ended without a result").into()
}
