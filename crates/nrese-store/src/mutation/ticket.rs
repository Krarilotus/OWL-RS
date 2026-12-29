use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use nrese_engine::{CommitSummary, EngineError, Outcome, Transaction};
use nrese_sparql::CancellationToken;

use super::{MutationCommitReport, MutationError, MutationKind};
use crate::{Receipt, RecordPublication, StoreError, WriteEffect};

type RightsHeld<'a> = std::sync::RwLockReadGuard<'a, Arc<crate::access::AccessState>>;

const PENDING: u8 = 0;
const COMMITTING: u8 = 1;
const CANCELLED: u8 = 2;
const ENTERED: u8 = 3;
const ENDED: u8 = 4;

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
    /// What became of the commit, once it is entered.
    publication: RecordPublication,
    /// A write has it ([`MutationTicket::claim`]).
    used: AtomicBool,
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

    /// The record at this instant, readable without taking a lock. What became of an entered commit is
    /// the engine's to say; one it left with nothing kept has ended, once its work has.
    fn state(&self) -> MutationState {
        match self.record.state.load(Ordering::Acquire) {
            PENDING => MutationState::Pending,
            CANCELLED => MutationState::Cancelled,
            COMMITTING => MutationState::Committing,
            ENTERED => match self.record.publication.outcome() {
                Outcome::Installed { .. } | Outcome::Unchanged { .. } => MutationState::Published,
                Outcome::NotApplied => MutationState::Ended,
                Outcome::Unknown | Outcome::StoredUnserved { .. } => MutationState::Entered,
            },
            _ => MutationState::Ended,
        }
    }

    /// The original report, including the revision published by this mutation.
    pub fn published(&self) -> Option<MutationCommitReport> {
        let revision = self.record.publication.outcome().served()?;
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
        let Some(revision) = self.record.publication.read().revision() else {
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
        self.record.publication.effect()
    }
}

/// The caller holds the commit claim. The report is there before the engine is entered: whoever
/// asks finds it with what the engine says.
pub(super) fn publishing<'e>(
    ticket: &MutationTicket,
    report: MutationCommitReport,
    mut tx: Transaction<'e>,
    receipt: Receipt,
    commit: impl FnOnce(Transaction<'e>) -> Result<CommitSummary, EngineError>,
) -> Result<(CommitSummary, MutationCommitReport), EngineError> {
    let report = ticket.record.report.get_or_init(|| report);
    tx.tell(ticket.record.publication.cell(receipt));
    ticket.record.state.store(ENTERED, Ordering::Release);
    let summary = commit(tx)?;
    Ok((summary, report.clone().committed(summary.revision)))
}

#[cfg(test)]
mod tests {
    use super::{MutationState, MutationTicket};

    fn statement() -> nrese_rdf::Quad {
        let node = || nrese_rdf::NamedNode::new_unchecked("http://example.org/a");
        let graph = nrese_rdf::GraphName::DefaultGraph;
        nrese_rdf::Quad::new(node(), node(), node(), graph)
    }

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

    /// Spec (docs/ops/http-api.md, "whether it was applied is unknown"): a commit the engine refused
    /// with nothing of it kept has ended, and isn't told as one whose outcome is unknown.
    #[test]
    fn a_commit_refused_with_nothing_kept_has_ended_and_one_that_may_be_kept_is_unknown() {
        use nrese_engine::NoteError::{Refused, Unknown};
        type Noted = fn() -> Result<(), nrese_engine::NoteError>;
        let rows: [(Noted, MutationState, Option<u64>); 3] = [
            (
                || Err(Refused(std::io::Error::other("a test's"))),
                MutationState::Ended,
                None,
            ),
            (
                || Err(Unknown(std::io::Error::other("a test's"))),
                MutationState::Entered,
                None,
            ),
            (|| Ok(()), MutationState::Published, Some(1)),
        ];
        for (noted, state, revision) in rows {
            let dir = tempfile::tempdir().unwrap();
            let store = crate::StoreService::new(crate::StoreConfig::on_disk(dir.path())).unwrap();
            let ticket = MutationTicket::new();
            assert!(ticket.begin_commit());
            let mut tx = store.engine().transaction();
            tx.insert(statement().as_ref());
            tx.note_commit(Box::new(move |_| noted()));
            let report = super::MutationCommitReport::Applied { revision: 0 };
            let done = super::publishing(&ticket, report, tx, store.published_receipt(), |tx| {
                tx.commit()
            });
            assert_eq!(done.is_ok(), revision.is_some());
            assert_eq!(ticket.end_pending(), state);
            assert_eq!(ticket.write_effect().revision(), revision);
            assert_eq!(ticket.published().is_some(), revision.is_some());
            let _ = ticket.told(crate::MutationKind::Update, Ok(()));
        }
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
            let mut tx = store.engine().transaction();
            tx.insert(statement().as_ref());
            super::publishing(ticket, report, tx, receipt, |tx| tx.commit()).unwrap();
        });
        let forgets = forgets.unwrap_or_default();
        assert!(forgets.contains("never read its record"), "{forgets:?}");
    }
}
