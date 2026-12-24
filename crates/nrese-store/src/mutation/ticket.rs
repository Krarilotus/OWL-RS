use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use nrese_engine::{CommitSummary, EngineError, Transaction};
use nrese_sparql::CancellationToken;

use super::{MutationCommitReport, MutationError, MutationKind};
use crate::{Receipt, StoreError, WriteEffect};

type RightsHeld<'a> = std::sync::RwLockReadGuard<'a, Arc<crate::access::AccessState>>;

const PENDING: u8 = 0;
const COMMITTING: u8 = 1;
const CANCELLED: u8 = 2;
const ENTERED: u8 = 3;
const ENDED: u8 = 4;
const PUBLISHED: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationState {
    Pending,
    Cancelled,
    Committing,
    Entered,
    Published,
    Ended,
}

#[derive(Default)]
struct Record {
    state: AtomicU8,
    report: OnceLock<MutationCommitReport>,
    revision: AtomicU64,
    publication: OnceLock<(u64, Receipt)>,
    /// A write has it ([`MutationTicket::claim`]).
    used: AtomicBool,
    /// The pipeline told its result ([`MutationTicket::told`]).
    told: AtomicBool,
}

/// As a publication record's: a commit whose route never told its result by this record fails
/// any test that runs it.
impl Drop for Record {
    fn drop(&mut self) {
        debug_assert!(
            self.state.load(Ordering::Relaxed) != PUBLISHED
                || self.told.load(Ordering::Relaxed)
                || std::thread::panicking(),
            "a write route committed and never read its ticket"
        );
    }
}

/// Serves one write: another call with it, or with a clone, is refused.
///
/// Records the race between a cancellation, a known error and the claim to commit,
/// and records publication before the pipeline starts its post-commit work.
///
/// The evaluation token is the separate stop flag. Even a losing cancel stops work
/// that still polls it, such as the evidence for a known refusal.
#[derive(Clone, Default)]
pub struct MutationTicket {
    record: Arc<Record>,
    evaluation: CancellationToken,
    /// The write's rights, checked again where it publishes (none: the store's owner's).
    rights: Option<crate::access::RightsCheck>,
}

impl std::fmt::Debug for MutationTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MutationTicket")
            .field("state", &self.state())
            .finish()
    }
}

impl MutationTicket {
    pub fn new() -> Self {
        Self::default()
    }

    /// The ticket of a write that publishes only while `rights` still hold.
    pub fn checking(rights: Option<crate::access::RightsCheck>) -> Self {
        Self {
            rights,
            ..Self::default()
        }
    }

    /// Takes the ticket for one write, before that write reads anything: what the ticket
    /// records is that write's alone.
    pub(crate) fn claim(&self, kind: MutationKind) -> Result<(), MutationError> {
        let source = StoreError::TicketUsed;
        match self.record.used.swap(true, Ordering::AcqRel) {
            true => Err(MutationError::Store { kind, source }),
            false => Ok(()),
        }
    }

    /// The access state's read guard while the write's rights hold, for its publication.
    pub(crate) fn hold_rights(&self) -> Result<Option<RightsHeld<'_>>, super::MutationError> {
        self.rights
            .as_ref()
            .map(|rights| rights.hold().ok_or(super::MutationError::RightsChanged))
            .transpose()
    }

    /// Cancels a pending mutation. A previous cancellation stays in force.
    /// Returns `true` if the mutation is (now) guaranteed not to be committed.
    pub fn cancel(&self) -> bool {
        let cancelled = match self.record.state.compare_exchange(
            PENDING,
            CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(current) => current == CANCELLED,
        };
        self.evaluation.cancel();
        cancelled
    }

    pub(crate) fn stop_requested(&self) -> bool {
        self.evaluation.is_cancelled()
    }

    /// Token checked by the SPARQL evaluator while the mutation is planned.
    pub(crate) fn evaluation_token(&self) -> &CancellationToken {
        &self.evaluation
    }

    pub fn is_cancelled(&self) -> bool {
        self.record.state.load(Ordering::Acquire) == CANCELLED
    }

    /// Claims the right to commit. Returns `false` if the ticket is no longer pending.
    pub(crate) fn begin_commit(&self) -> bool {
        self.record
            .state
            .compare_exchange(PENDING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn claim_error(&self) -> Result<(), MutationError> {
        if self.end_pending() == MutationState::Cancelled {
            Err(MutationError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub(super) fn end_error(&self, error: MutationError) -> MutationError {
        self.claim_error().err().unwrap_or(error)
    }

    /// Settles a known failure or a fallback that could not have published. Returns
    /// the state that determines the answer, including a cancel that settled it first.
    pub fn end_pending(&self) -> MutationState {
        if self
            .record
            .state
            .compare_exchange(PENDING, ENDED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            MutationState::Pending
        } else {
            self.state()
        }
    }

    /// The record at this instant, readable without taking a lock.
    fn state(&self) -> MutationState {
        match self.record.state.load(Ordering::Acquire) {
            PENDING => MutationState::Pending,
            CANCELLED => MutationState::Cancelled,
            COMMITTING => MutationState::Committing,
            ENTERED => MutationState::Entered,
            PUBLISHED => MutationState::Published,
            _ => MutationState::Ended,
        }
    }

    /// The original report, including the revision published by this mutation.
    pub fn published(&self) -> Option<MutationCommitReport> {
        if self.record.state.load(Ordering::Acquire) != PUBLISHED {
            return None;
        }
        let revision = self.record.revision.load(Ordering::Relaxed);
        self.record
            .report
            .get()
            .cloned()
            .map(|report| report.committed(revision))
    }

    /// `result` as the pipeline tells it, called once at its end: an error after the commit was
    /// installed says so, whatever its kind.
    pub(super) fn told<T>(
        &self,
        kind: MutationKind,
        result: Result<T, MutationError>,
    ) -> Result<T, MutationError> {
        self.record.told.store(true, Ordering::Relaxed);
        let Some(revision) = self.write_effect().revision() else {
            return result;
        };
        result.map_err(|error| {
            let cause = match error {
                MutationError::Store { source, .. } => source,
                error => StoreError::Io(std::io::Error::other(error)),
            };
            let source = StoreError::installed(revision, cause);
            MutationError::Store { kind, source }
        })
    }

    pub fn write_effect(&self) -> WriteEffect {
        if self.state() == MutationState::Published
            && let Some(&(before, receipt)) = self.record.publication.get()
        {
            let revision = self.record.revision.load(Ordering::Relaxed);
            if revision != before {
                return WriteEffect::Published { revision, receipt };
            }
        }
        WriteEffect::NothingPublished
    }
}

/// The caller holds the commit claim. Prepare the report before entering the engine so
/// the publication note only has to store the revision and state.
pub(super) fn publishing<'e>(
    ticket: &MutationTicket,
    report: MutationCommitReport,
    mut tx: Transaction<'e>,
    receipt: Receipt,
    commit: impl FnOnce(Transaction<'e>) -> Result<CommitSummary, EngineError>,
) -> Result<(CommitSummary, MutationCommitReport), EngineError> {
    let report = ticket.record.report.get_or_init(|| report);
    let record = Arc::clone(&ticket.record);
    record
        .publication
        .get_or_init(|| (tx.base().revision(), receipt));
    tx.note_publication(Box::new(move |revision| {
        record.revision.store(revision, Ordering::Relaxed);
        record.state.store(PUBLISHED, Ordering::Release);
    }));
    ticket.record.state.store(ENTERED, Ordering::Release);
    let summary = commit(tx)?;
    Ok((summary, report.clone().committed(summary.revision)))
}

#[cfg(test)]
mod tests {
    use super::{MutationState, MutationTicket};

    #[test]
    fn cancel_before_commit_wins() {
        let ticket = MutationTicket::new();
        assert!(ticket.cancel());
        assert!(!ticket.begin_commit());
        assert!(ticket.cancel(), "cancel stays idempotent");
    }

    #[test]
    fn commit_before_cancel_wins() {
        let ticket = MutationTicket::new();
        assert!(ticket.begin_commit());
        assert!(!ticket.cancel());
        assert!(!ticket.is_cancelled());
    }

    // Spec: lifecycle rule 3 says a cancel and a claim have exactly one winner.
    #[test]
    fn cancel_and_commit_racing_have_one_winner() {
        let ticket = MutationTicket::new();
        let gate = std::sync::Barrier::new(2);
        let (claimed, cancelled) = std::thread::scope(|threads| {
            let cancel = threads.spawn(|| {
                gate.wait();
                ticket.cancel()
            });
            gate.wait();
            (ticket.begin_commit(), cancel.join().unwrap())
        });
        assert_ne!(claimed, cancelled);
    }

    // Spec: lifecycle rule 3 says a fallback and a racing cancel agree on the recorded end.
    #[test]
    fn pending_fallback_and_cancel_agree_on_the_winner() {
        let ticket = MutationTicket::new();
        let gate = std::sync::Barrier::new(2);
        let (state, cancelled) = std::thread::scope(|threads| {
            let cancel = threads.spawn(|| {
                gate.wait();
                ticket.cancel()
            });
            gate.wait();
            (ticket.end_pending(), cancel.join().unwrap())
        });
        assert_eq!(
            state,
            if cancelled {
                MutationState::Cancelled
            } else {
                MutationState::Pending
            }
        );
    }

    /// A pipeline route that commits and never tells its result by its ticket would tell a
    /// later failure as if nothing had changed: any test that runs such a route fails.
    #[cfg(debug_assertions)]
    #[test]
    fn a_commit_whose_ticket_is_never_read_fails_the_test_that_runs_it() {
        let store = crate::StoreService::new(crate::StoreConfig::in_memory()).unwrap();
        let receipt = store.published_receipt();
        let forgets = crate::write_effect_tests::panic_text(|| {
            let ticket = &MutationTicket::new();
            let report = super::MutationCommitReport::Applied { revision: 0 };
            let tx = store.engine().transaction();
            super::publishing(ticket, report, tx, receipt, |tx| tx.commit()).unwrap();
        });
        let forgets = forgets.unwrap_or_default();
        assert!(forgets.contains("never read its ticket"), "{forgets:?}");
    }
}
