//! The records of the bad statements of a file parsed on one thread, made beside its parser: it
//! doesn't wait for them, but where many wait.

use std::collections::VecDeque;

use nrese_rdf_io::RdfSyntaxError;
use parking_lot::{Mutex, MutexGuard};

use crate::error::{StoreError, StoreResult};

/// How many bad statements a task of the pool is started for. A start wakes threads that then look
/// for more work: about 130 microseconds of their time, measured with sixteen threads, where a
/// record takes a few.
const TOGETHER: usize = 128;
/// How many may wait: then the parser records them itself.
const MOST: usize = 512;
/// The bytes of messages and contexts that may wait: past them, too.
const BYTES: usize = 1 << 20;

/// Bad statements on their way to `record`, one after another in their order.
pub(crate) struct Aside<F> {
    record: F,
    waiting: Mutex<Waiting>,
    /// Held by who records: a task, or the parser.
    recording: Mutex<()>,
}

#[derive(Default)]
struct Waiting {
    errors: VecDeque<RdfSyntaxError>,
    bytes: usize,
    /// A task is started and hasn't ended.
    started: bool,
    /// Why one couldn't be recorded: the load ends with it.
    failed: Option<StoreError>,
}

impl<F: Fn(&RdfSyntaxError) -> StoreResult<()> + Sync> Aside<F> {
    pub(crate) fn new(record: F) -> Self {
        Self {
            record,
            waiting: Mutex::default(),
            recording: Mutex::default(),
        }
    }

    /// Has the statement of `error` recorded after those before it, on `scope` or, where too much
    /// waits, here. Fails where an earlier one couldn't be.
    pub(crate) fn add<'scope>(
        &'scope self,
        scope: &rayon::Scope<'scope>,
        error: RdfSyntaxError,
    ) -> StoreResult<()> {
        let size = held(&error);
        if self.waiting.lock().bytes + size > BYTES {
            self.record_all();
        }
        let mut waiting = self.waiting.lock();
        if let Some(failed) = waiting.failed.take() {
            return Err(failed);
        }
        waiting.bytes += size;
        waiting.errors.push_back(error);
        let count = waiting.errors.len();
        if count >= MOST || waiting.bytes > BYTES {
            drop(waiting);
            self.record_all();
            return self.failed();
        }
        if count >= TOGETHER && !std::mem::replace(&mut waiting.started, true) {
            drop(waiting);
            scope.spawn(move |_| {
                // Held, the parser records, all that waits.
                if let Some(recording) = self.recording.try_lock() {
                    self.record_waiting(recording);
                }
                self.waiting.lock().started = false;
            });
        }
        Ok(())
    }

    /// Why a statement couldn't be recorded, if one couldn't: told once.
    pub(crate) fn failed(&self) -> StoreResult<()> {
        self.waiting.lock().failed.take().map_or(Ok(()), Err)
    }

    /// Records what still waits, at the end of the file. A failure is of a statement before that end,
    /// so it is told in place of `parsed`.
    pub(crate) fn end<T>(&self, parsed: StoreResult<T>) -> StoreResult<T> {
        self.record_all();
        self.failed()?;
        parsed
    }

    /// Records what waits, on this thread: after a task that is at it, which ends without this one.
    fn record_all(&self) {
        self.record_waiting(self.recording.lock());
    }

    fn record_waiting(&self, _recording: MutexGuard<'_, ()>) {
        loop {
            let mut waiting = self.waiting.lock();
            let Some(error) = waiting.errors.pop_front() else {
                return;
            };
            waiting.bytes -= held(&error);
            drop(waiting);
            if let Err(failed) = (self.record)(&error) {
                // Nothing waits after it, and `add` takes nothing more: it is the one told.
                let mut waiting = self.waiting.lock();
                waiting.errors.clear();
                waiting.bytes = 0;
                waiting.failed = Some(failed);
                return;
            }
        }
    }
}

/// The bytes `error` holds that grow with the document.
fn held(error: &RdfSyntaxError) -> usize {
    error.message().len() + error.statement().map_or(0, |s| s.context.len())
}
