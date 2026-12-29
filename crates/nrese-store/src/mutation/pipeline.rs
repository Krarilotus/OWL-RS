use std::sync::atomic::{AtomicU8, Ordering};
#[cfg(any(test, feature = "fault-points"))]
use std::sync::mpsc;
use std::sync::{Arc, RwLock};
#[cfg(any(test, feature = "fault-points"))]
use std::time::Duration;

use nrese_reasoner::ReasonerService;

use super::attribution::attribute_reject_delta;
use super::command::{MutationCommand, MutationCommitReport};
use super::disposition::Route;
use super::early::{EarlyRuns, Step, Stopped};
use super::error::{MutationError, RejectKind};
use super::evidence;
use super::prepare::{Preparation, cached, ground_key};
use super::record::ReasoningRunRecord;
use super::ticket::{MutationTicket, publishing};
use crate::config::ShaclGate;
use crate::delta::MutationDeltaPreview;
use crate::error::{StoreError, StoreResult};
use crate::graph_store::{GraphDeleteReport, GraphTarget, GraphWriteReport, GraphWriteRequest};
use crate::service::{ConsistencyReport, PublicationBasis, StoreService, severity};
use crate::update::{SparqlUpdateRequest, UpdateExecutionReport};

#[cfg(test)]
#[path = "../prepare_tests.rs"]
mod prepare_tests;

/// The single owner of write semantics: plan → validate → claim → commit.
///
/// 1. Open an engine transaction. Its writer slot serialises writers; readers never wait.
/// 2. Apply the command to the transaction. Nothing is visible yet, and the transaction's
///    exact delta *is* the preview: no copy of the dataset is made.
///    Under rules, a `WHERE` that reads what an earlier operation may have moved reads it as the
///    rules have it then ([`EarlyRuns`]).
/// 3. Reason: with reasoner v2, the delta executor updates the inferred stack in the same
///    transaction; a consistency violation rejects the mutation.
/// 4. Claim the commit through the [`MutationTicket`]; abort if the caller cancelled.
/// 5. Commit: WAL append (durable mode), then publish.
///
/// Cost: O(delta) with reasoning disabled. With reasoner v2 (`rdfs`, `owl2-rl`) the delta
/// executor maintains the inferred stack at a cost that follows the change (plus grounding
/// against the TBox).
///
/// Every public write of the store comes here: the commands of the protocols, and
/// [`MutationCommand::Delta`] for any other front-end ([`crate::DeltaPlanner`]). The
/// store's own writes outside it are crate-private (its system graphs, scratch stores);
/// bulk loads, rematerialisation and a replica's log are explicit operations of their own.
#[derive(Debug)]
pub struct MutationPipeline {
    store: Arc<StoreService>,
    reasoner: Arc<ReasonerService>,
    last_reasoning_run: RwLock<Option<ReasoningRunRecord>>,
    preparation: Arc<Preparation>,
    #[cfg(any(test, feature = "fault-points"))]
    holds: Arc<parking_lot::Mutex<[Option<HoldSite>; 4]>>,
}

impl Drop for MutationPipeline {
    fn drop(&mut self) {
        self.preparation.close();
    }
}

impl MutationPipeline {
    /// The write path of a store whose inferences are in line with `reasoner`'s rules already
    /// ([`Self::open`] brings them in line). Over another store, reads until its first write
    /// have the inferences as they are stored, `not-certified` unless the store's record
    /// vouches for them.
    pub fn new(store: Arc<StoreService>, reasoner: Arc<ReasonerService>) -> Self {
        let rules = reasoner
            .config()
            .materialised_program()
            .map(|rules| store.program(rules));
        store.use_reasoning_rules(rules.clone());
        store.use_dl(
            reasoner.config().mode().is_dl(),
            reasoner.config().rules.is_some(),
        );
        Self {
            preparation: Arc::new(Preparation::new(&store, rules)),
            store,
            reasoner,
            last_reasoning_run: RwLock::new(None),
            #[cfg(any(test, feature = "fault-points"))]
            holds: Arc::default(),
        }
    }

    /// The write path of `store` under `reasoner`'s rules, the inferences brought in line with
    /// them first ([`StoreService::settle_inferences`]): how a program that embeds the store
    /// opens it. After a write that didn't finish, or a change of rules, that is a rebuild, and
    /// its error (the process's memory limit, say) is returned. A store has one pipeline at a
    /// time: opening another replaces its rules and mode. Where the rules name a language string
    /// without its tag, the store is opened with [`crate::StoreConfig::rules_name_untagged`].
    pub fn open(store: Arc<StoreService>, reasoner: Arc<ReasonerService>) -> StoreResult<Self> {
        store.settle_inferences(reasoner.config())?;
        if reasoner.config().names_untagged() && store.untagged_language_strings() == 0 {
            let dir = store.config().data_dir.display();
            tracing::warn!(
                "the rules of the store in {dir} name a language string without a language, and the store holds none that is stated: one opened for writing without these rules has plain strings instead. Name the plain string in the rules"
            );
        }
        Ok(Self::new(store, reasoner))
    }

    pub(crate) fn prepare_from_start(self) -> Arc<Self> {
        self.preparation.register(&self.store);
        Arc::new(self)
    }

    pub fn store(&self) -> &Arc<StoreService> {
        &self.store
    }

    pub fn reasoner(&self) -> &Arc<ReasonerService> {
        &self.reasoner
    }

    /// The write program's state (0 none, 1 building, 2 ready, 3 failed), preparation
    /// attempts, and whole-store groundings on the commit path.
    pub fn write_program_metrics(&self) -> (u8, u64, u64) {
        let prep = &self.preparation;
        let key = ground_key(&self.store.engine().snapshot());
        let phase = match prep.rules.as_ref() {
            _ if self.store.config().replica || self.is_retired() => 0,
            None => 0,
            Some(rules) if !self.store.reasoning_is_current(rules) => 1,
            _ if self.store.engine().check_writable().is_err() => 1,
            _ if prep.covers(key) => 2,
            _ if *prep.failed.lock() == Some(key) => 3,
            _ => 1,
        };
        let ends = prep.builds.ends();
        let prepare = ends.kept + ends.empty + ends.later + ends.unkept + ends.abandoned;
        let commit = prep
            .commit_groundings
            .load(std::sync::atomic::Ordering::Relaxed);
        (phase, prepare, commit)
    }

    /// The most recent reasoning gate run, rejected or not.
    pub fn last_reasoning_run(&self) -> Option<ReasoningRunRecord> {
        self.last_reasoning_run
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// Retires this pipeline: another one with other rules takes over its store, and this
    /// one's writes are refused ([`MutationError::Retired`]) from now on.
    pub fn retire(&self) {
        self.preparation.retire(false);
    }

    /// [`Self::retire`] of a removed repository's pipeline: no other takes over its store, so a
    /// write that has stopped looking and hasn't claimed its commit is refused too. Waits for a
    /// commit already claimed to be published. The reasoning kept for later reads ends too.
    pub(crate) fn retire_removed(&self) {
        self.store.dl().bounds.end();
        self.preparation.retire(true);
    }

    /// Whether [`Self::retire`] was called.
    pub fn is_retired(&self) -> bool {
        self.preparation.is_retired()
    }

    /// Arms a one-shot hold on this pipeline just before delta reasoning starts.
    #[cfg(any(test, feature = "fault-points"))]
    pub fn hold_before_delta_reasoning(&self) -> DeltaReasoningHold {
        self.arm_hold(HoldPoint::DeltaReasoning)
    }

    /// Arms a one-shot hold on this pipeline before the rule/QL rejection follow-up.
    #[cfg(any(test, feature = "fault-points"))]
    pub fn hold_before_rejection_followup(&self) -> DeltaReasoningHold {
        self.arm_hold(HoldPoint::RejectionFollowup)
    }

    /// Arms a one-shot hold on this pipeline after delta reasoning's retirement check and
    /// before the OWL 2 DL bounds and consistency gate.
    #[cfg(any(test, feature = "fault-points"))]
    pub fn hold_before_dl_gate(&self) -> DeltaReasoningHold {
        self.arm_hold(HoldPoint::DlGate)
    }

    /// Arms a one-shot hold on this pipeline just before the reasoned commit claim.
    #[cfg(any(test, feature = "fault-points"))]
    pub fn hold_before_commit_claim(&self) -> DeltaReasoningHold {
        self.arm_hold(HoldPoint::CommitClaim)
    }

    #[cfg(any(test, feature = "fault-points"))]
    fn arm_hold(&self, point: HoldPoint) -> DeltaReasoningHold {
        let (reached, wait) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let (end, ended) = mpsc::sync_channel(1);
        let site = HoldSite {
            reached,
            released,
            ended: end,
        };
        assert!(
            self.holds.lock()[point as usize].replace(site).is_none(),
            "pipeline hold {point:?} already armed"
        );
        DeltaReasoningHold {
            holds: Arc::clone(&self.holds),
            point,
            reached: wait,
            release: Some(release),
            ended,
        }
    }

    #[cfg(any(test, feature = "fault-points"))]
    fn wait_hold(&self, point: HoldPoint) {
        let held = self.holds.lock()[point as usize].take();
        if let Some(held) = held {
            held.wait();
        }
    }

    /// Applies `command` as the store's owner ([`crate::Requester::all`]: every graph)
    /// through every gate, to the end (no ticket cancels it): what an embedding
    /// application, a tool or a test writes with. A user's request goes through
    /// [`Self::apply`] with its requester and ticket.
    pub fn apply_as_owner(
        &self,
        command: MutationCommand,
    ) -> Result<MutationCommitReport, MutationError> {
        self.apply(command, &crate::Requester::all(), &MutationTicket::new())
    }

    /// A SPARQL update, as [`Self::apply_as_owner`].
    pub fn execute_update(
        &self,
        request: &SparqlUpdateRequest,
    ) -> Result<UpdateExecutionReport, MutationError> {
        match self.apply_as_owner(MutationCommand::Update(request.clone()))? {
            MutationCommitReport::Applied { revision } => Ok(UpdateExecutionReport {
                applied: true,
                revision,
            }),
            other => unreachable!("update produced {other:?}"),
        }
    }

    /// [`Self::execute_update`] of the update's text.
    pub fn execute_update_str(&self, update: &str) -> Result<UpdateExecutionReport, MutationError> {
        self.execute_update(&SparqlUpdateRequest::new(update))
    }

    /// A Graph Store write, as [`Self::apply_as_owner`].
    pub fn execute_graph_write(
        &self,
        request: &GraphWriteRequest,
    ) -> Result<GraphWriteReport, MutationError> {
        match self.apply_as_owner(MutationCommand::GraphWrite(request.clone()))? {
            MutationCommitReport::GraphWrite(report) => Ok(report),
            other => unreachable!("graph write produced {other:?}"),
        }
    }

    /// A Graph Store delete, as [`Self::apply_as_owner`].
    pub fn execute_graph_delete(
        &self,
        target: &GraphTarget,
    ) -> Result<GraphDeleteReport, MutationError> {
        match self.apply_as_owner(MutationCommand::GraphDelete(target.clone()))? {
            MutationCommitReport::GraphDelete(report) => Ok(report),
            other => unreachable!("graph delete produced {other:?}"),
        }
    }

    /// Applies `command` for `requester` unless a gate rejects it or `ticket` is cancelled
    /// before the commit starts. Blocking; call it from a blocking context.
    pub fn apply(
        &self,
        command: MutationCommand,
        requester: &crate::Requester,
        ticket: &MutationTicket,
    ) -> Result<MutationCommitReport, MutationError> {
        ticket.claim(command.kind())?;
        self.apply_noted(command, requester, ticket, None)
    }

    /// [`Self::apply`], its commit noted in a journal beside the store's log by `note`
    /// ([`nrese_engine::Transaction::note_commit`]): a quarantine readmission's resolution.
    pub(crate) fn apply_noted<'p>(
        &'p self,
        command: MutationCommand,
        requester: &crate::Requester,
        ticket: &MutationTicket,
        note: Option<nrese_engine::CommitNote<'p>>,
    ) -> Result<MutationCommitReport, MutationError> {
        let kind = command.kind();
        let write_stop = WriteStop::new(self, ticket);
        let result = self.apply_noted_inner(command, requester, ticket, note, &write_stop);
        ticket.told(kind, write_stop.finish(result))
    }

    fn apply_noted_inner<'p>(
        &'p self,
        command: MutationCommand,
        requester: &crate::Requester,
        ticket: &MutationTicket,
        note: Option<nrese_engine::CommitNote<'p>>,
        write_stop: &WriteStop<'_>,
    ) -> Result<MutationCommitReport, MutationError> {
        let kind = command.kind();
        let known_error = |error| ticket.end_error(error);
        // Every store refusal of this write as its writer may be told it, the SHACL gate's
        // and the preflight's included (`ReadScope::told_refusal`).
        let store_error = |source| {
            // A write's envelope has no limit of its own ([`StoreService::envelope`]).
            let source = requester
                .read
                .told_refusal(source, &self.store.envelope(None));
            known_error(MutationError::Store { kind, source })
        };
        write_stop.check_entry()?;
        // A read replica's content is its primary's: refused before anything is interned.
        if let Err(refused) = self.store.refuse_on_replica() {
            return Err(store_error(refused));
        }

        // Reasoner v2 maintains the inferred stack from a correct one: materialise it first
        // if nothing records that it is current (a fresh or preloaded store). A retired
        // pipeline must not: its rules are no longer the store's, and the store's closure
        // belongs to the pipeline that took over. Retirement is part of the stop condition,
        // which the rematerialisation checks a last time under the writer slot before it
        // commits, so retiring during this preflight changes nothing either.
        //
        // The check that decides is the one under the transaction's writer slot:
        // a write that doesn't maintain the closure (a bulk load, `clear_inferred`) may clear
        // the certificate between the preflight and the slot. Then the slot goes back, the
        // closure is rematerialised, and the transaction is taken again.
        let preparation = &self.preparation;
        let rules = preparation.rules.clone();
        let trace_ql = tracing::enabled!(tracing::Level::DEBUG)
            && rules.as_ref().is_some_and(|rules| {
                rules.base() == Some(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
            });
        let (mut tx, entry, held_since) = loop {
            if let Some(rules) = &rules
                && !self.store.reasoning_is_current(rules)
            {
                let stop = || write_stop.stopped();
                match self.store.rematerialise_until(rules, &stop) {
                    Ok(_) => {}
                    Err(error) => return Err(write_stop.materialisation(error, store_error)),
                }
            }
            #[cfg(test)]
            crate::service::hooks::run(&crate::service::hooks::AFTER_PREFLIGHT);
            let tx = (self.store.engine().try_transaction())
                .map_err(|error| store_error(error.into()))?;
            let held_since = trace_ql.then(std::time::Instant::now);
            let Some(rules) = &rules else {
                break (tx, None, held_since);
            };
            let writer = tx.writer().expect("a transaction holds the writer slot");
            if !self.store.reasoning_is_current_held(writer, rules) {
                continue;
            }
            let entry = preparation.entry.lock();
            let covered = cached(&entry, ground_key(tx.base())).is_some();
            if covered || self.store.config().replica || rayon::current_thread_index().is_some() {
                break (tx, Some(entry), held_since);
            }
            drop(entry);
            drop(tx);
            let joined = preparation.join(&self.store, &|| write_stop.stopped());
            write_stop.check_after_work()?;
            joined.map_err(store_error)?;
        };
        if let Some(note) = note {
            tx.note_commit(note);
        }
        // Checked with the writer slot held: a pipeline that took over the store
        // rematerialises after retiring this one, so a write that got the slot before
        // commits first and is recomputed, and one after is refused here.
        write_stop.check_after_slot()?;
        // The request's one envelope: its WHERE clauses and its DL gate draw from it, and so
        // does what a transfer reserves of the pending changes, for as long as they live.
        let envelope = self.store.envelope(None);
        tx.charge_pending_to(Arc::new(envelope.part()))
            .map_err(|error| store_error(error.into()))?;
        let context = self
            .store
            .update_context(envelope.clone(), ticket.evaluation_token());
        let memory = self.store.memory_stop();
        let caller = || write_stop.stopped();
        let stop = || caller() || memory.exceeded();
        let room = || memory.room();
        let operation = nrese_reasoner::eval::OperationStop::new(&stop)
            .within(&room)
            .counting_groundings(&preparation.commit_groundings);
        // A rebuild's own report judges only over a base its record assessed consistent.
        let replica = self.store.config().replica;
        let base_consistent = rules.is_some()
            && matches!(
                crate::service::Certificate::assessment(tx.base(), replica).rules,
                crate::ConsistencyStatus::Consistent
            );
        let refused = |stopped| match stopped {
            Stopped::Reasoning(why) => write_stop.interrupted(&memory, why, store_error),
            Stopped::Refused(error) => store_error(error.into()),
        };
        let ground = entry
            .as_ref()
            .and_then(|entry| cached(entry, ground_key(tx.base())).cloned());
        let mut early = EarlyRuns::new(ground);
        let mut early_error = None;
        let applied = command.apply(&mut tx, requester, &context, &mut |tx, budget, pattern| {
            let Some(rules) = &rules else { return Ok(()) };
            let brought = (preparation.compiled(&self.store, rules, tx))
                .map_err(store_error)
                .and_then(|program| {
                    let step = Step {
                        program,
                        operation: &operation,
                        memory: &Arc::new(envelope.part()),
                        base_consistent,
                    };
                    early.before(&step, tx, budget, pattern).map_err(refused)
                });
            brought.map_err(|error| {
                early_error = Some(error);
                nrese_sparql::UpdateError::Cancelled
            })
        });
        if let Some(error) = early_error {
            return Err(error);
        }
        let report = applied.map_err(store_error)?;

        if let Some(rules) = rules {
            // Reasoner v2: the closure goes into the inferred stack, in this transaction.
            let program = preparation
                .compiled(&self.store, &rules, &tx)
                .map_err(store_error)?;
            // The commit's stack is read as the program keeps it, installed with it: expanded
            // over representatives from the commit that brings the store's first `owl:sameAs`.
            let reading = program.stored_equality();
            tx.read_equality_as(reading);
            let base_key = ground_key(tx.base());
            let mut ground = entry.expect("reasoning holds the write program entry");
            let ground_before = cached(&ground, base_key).map(Arc::as_ref);
            // A cancelled request stops the reasoning; dropping `tx` then discards both
            // the asserted and the inferred changes, and releases the writer.
            // So does the process's memory limit: the commit is refused, not the machine.
            // The violations' list draws on the request's envelope: past it, the list stops
            // and the commit is still rejected (the change is inconsistent either way).
            let report_memory = Arc::new(envelope.part());
            #[cfg(any(test, feature = "fault-points"))]
            self.wait_hold(HoldPoint::DeltaReasoning);
            let (violations, mut materialisation, changed, literal_equality) = early
                .finish(
                    &Step {
                        program,
                        operation: &operation,
                        memory: &report_memory,
                        base_consistent,
                    },
                    ground_before,
                    &mut tx,
                )
                .map_err(refused)?;
            let rule_violation = !violations.consistent();
            write_stop.check_after_work()?;
            let memory_exceeded = || memory.exceeded();
            #[cfg(feature = "fault-points")]
            let before_ql = report_memory.peak();
            let ql_assessment = self
                .store
                .ql_candidate(rules.base(), &tx, &report_memory, || {
                    crate::ql_consistency::AssessmentStop::new(
                        &caller,
                        &memory_exceeded,
                        memory.watch(),
                    )
                })
                .map_err(|error| write_stop.materialisation(error, store_error))?;
            #[cfg(feature = "fault-points")]
            crate::ql_consistency::witness_skipped(
                "write budget peak",
                before_ql == report_memory.peak(),
            );
            let ql = ql_assessment.as_deref();
            if ql.is_some_and(|ql| ql.stopped_for_memory()) {
                nrese_engine::memory::release_between_rounds();
                #[cfg(test)]
                crate::service::hooks::run(&crate::service::hooks::AFTER_QL_MEMORY_RELEASE);
                let current_memory = self.store.memory_stop();
                if current_memory.exceeded()
                    && let Some(error) =
                        current_memory.error(nrese_reasoner::delta::Interrupted::default())
                {
                    return Err(store_error(error));
                }
            }
            if let Some(ql) = ql {
                materialisation.consistency = ql.report().clone();
            } else if rules.base() == Some(nrese_reasoner::rulesets::Ruleset::Owl2Ql)
                && !self.store.assesses_ql("owl2-ql")
                && !replica
                && !self.store.dl().active()
            {
                let status = if rule_violation {
                    crate::ConsistencyStatus::Inconsistent {
                        violations: violations.at_least(),
                    }
                } else {
                    crate::ConsistencyStatus::Consistent
                };
                materialisation.consistency =
                    ConsistencyReport::of(status.without_ql_assessment(false), Vec::new());
            }
            let ql_refusal = ql.and_then(|candidate| {
                let base = PublicationBasis::ql_at(tx.base()).map(AsRef::as_ref);
                self.store
                    .dispose(Route::QlCommit {
                        base,
                        candidate,
                        rule_violation,
                    })
                    .refusal()
            });
            if rule_violation || ql_refusal.is_some() {
                ticket.claim_error()?;
            }
            tracing::debug!(?materialisation, "commit-path materialisation");
            // Whether the closure the commit leaves leaves out a list axiom: its program's
            // whole list diagnostics (the report's are only the new ones). With no program at
            // hand (an update with no reasoning delta, on a pipeline that caches none: a
            // fresh one, a reopened store's), asked of its base and of the pending version.
            let lists_left_out = match changed.as_deref().or(ground_before) {
                Some(p) => !p.list_diagnostics.is_empty(),
                None => {
                    self.store.lists_left_out(tx.base())
                        || self.store.lists_left_out(&tx.pending_snapshot())
                }
            };
            crate::reasoning::log_diagnostics(
                &materialisation.diagnostics,
                materialisation.diagnostics_total,
                "the commit leaves an ontology axiom unusable",
            );
            // What a committer that may read only some graphs is told, whichever gate
            // rejects ([`evidence`]): its view's reasons; the OWL 2 DL one on the DL gate's
            // budget where the gate didn't run.
            let resources = context.resources();
            let dl_own_budget = |view: &evidence::EvidenceView<'_, '_>| {
                crate::dl::gate::view_reason_on_its_budget(
                    self.store.dl().active(),
                    &self.store.config().dl,
                    view,
                    &stop,
                    &envelope,
                )
            };
            if rule_violation || ql_refusal.is_some() {
                #[cfg(any(test, feature = "fault-points"))]
                self.wait_hold(HoldPoint::RejectionFollowup);
                // A list that stopped at its budget before its first entry has none to
                // explain; the change is rejected all the same. The operator's record
                // holds the whole first violation, whoever committed.
                let rule_explanation = if operation.fired() {
                    None
                } else {
                    violations.first().map(|violation| {
                        nrese_reasoner::engine::explain_violation_until(
                            program,
                            &violation,
                            &tx,
                            None,
                            changed.as_deref().or(ground_before),
                            &|| operation.fired(),
                        )
                    })
                };
                let attribute = |explanation: &nrese_reasoner::RejectExplanation| {
                    (!operation.fired())
                        .then(|| {
                            attribute_reject_delta(explanation, &MutationDeltaPreview::of(&tx))
                        })
                        .flatten()
                };
                let owl_explanation = (ql_refusal == Some(RejectKind::Inconsistent))
                    .then(|| ql.and_then(|ql| ql.explanation(&|id| tx.decode(id))))
                    .flatten();
                let rule_reject = owl_explanation.as_ref().and_then(|_| {
                    rule_explanation
                        .as_ref()
                        .map(|rule| (rule.clone(), attribute(rule)))
                });
                let explanation = owl_explanation.or(rule_explanation);
                let attribution = explanation.as_ref().and_then(attribute);
                let mut run = ReasoningRunRecord::from_report(
                    &materialisation,
                    true,
                    explanation.clone(),
                    attribution.clone(),
                );
                run.rule_reject = rule_reject.clone();
                self.record_run(run);
                // Under `owl2-dl`, where OWL 2 DL may read the data otherwise, the rules'
                // clash isn't stated as an inconsistency (`WhyUndecided`).
                let dl = self.store.dl();
                let treatments = &self.store.config().dl.treatments;
                let deadline = nrese_dl::limits::Deadline::after(self.store.config().dl.timeout);
                let read_stop = || stop() || deadline.passed();
                let undecided = (ql.is_none() && dl.active())
                    .then(|| dl.undecided_after(&tx, lists_left_out, treatments, &read_stop))
                    .flatten();
                let full = || {
                    let count = match violations.complete() {
                        true => violations.at_least().to_string(),
                        false => format!("at least {}", violations.at_least()),
                    };
                    let mut detail = match (ql_refusal, undecided, &explanation) {
                        (Some(RejectKind::Inconsistent), _, _) => {
                            "the asserted data are inconsistent under OWL 2 QL".to_owned()
                        }
                        (
                            Some(RejectKind::Undecided(super::UndecidedCause::IndeterminateRepair)),
                            _,
                            _,
                        ) => "the certification of a surviving OWL 2 QL repair key changed"
                            .to_owned(),
                        (Some(RejectKind::Undecided(_)), _, _)
                            if ql.is_some_and(|ql| ql.stopped_for_memory()) =>
                        {
                            "consistency under OWL 2 QL is undecided (assessment-memory). Raise \
                             budgets.total_query_memory (NRESE_MAX_TOTAL_QUERY_MEMORY_BYTES) or, \
                             if the process limit is binding, budgets.process_memory \
                             (NRESE_PROCESS_MEMORY_BYTES). Then reopen or rebuild to assess the store."
                                .to_owned()
                        }
                        (Some(RejectKind::Undecided(_)), _, _) => {
                            let causes = ql.map_or_else(Vec::new, |ql| ql.report().causes.clone());
                            format!(
                                "consistency under OWL 2 QL is undecided ({})",
                                causes.join(", ")
                            )
                        }
                        (_, Some(why), _) => {
                            format!("{}; the write is refused.", why.text(violations.at_least()))
                        }
                        (_, None, Some(explanation)) => format!(
                            "mutation violates {count} consistency check(s); first: {}",
                            explanation.summary
                        ),
                        (_, None, None) => {
                            format!("mutation violates {count} consistency check(s)")
                        }
                    };
                    if !violations.complete() {
                        detail.push_str(
                            " (the list of violations stopped at the request's memory budget)",
                        );
                    }
                    detail.push_str(&evidence::trigger(attribution.as_ref()));
                    evidence::Draft {
                        kind: ql_refusal.unwrap_or_else(|| {
                            undecided.map_or(RejectKind::Inconsistent, |_| {
                                self.store
                                    .dispose(Route::DlCommit)
                                    .refusal()
                                    .expect("an unsettled DL clash is refused")
                            })
                        }),
                        detail,
                        explanation,
                        attribution,
                        shacl: None,
                    }
                };
                let view = evidence::EvidenceView::new(&requester.read, &tx);
                let mut reject = view.reject(full, |view| {
                    if ql.is_some() {
                        evidence::nothing_shown()
                    } else {
                        self.view_reason(view, None, &dl_own_budget, &resources)
                    }
                });
                if ql.is_some() && !view.restricted() {
                    reject.consistency = Some(materialisation.consistency);
                    reject.rule_reject = rule_reject;
                }
                return Err(MutationError::Rejected(Box::new(reject)));
            }
            self.record_run(ReasoningRunRecord::from_report(
                &materialisation,
                false,
                None,
                None,
            ));
            // The owl2-dl mode: the state the commit leaves, under OWL 2 DL.
            #[cfg(any(test, feature = "fault-points"))]
            self.wait_hold(HoldPoint::DlGate);
            let dl = if self.store.dl().active() {
                let mut bounds = crate::dl::bounds::prepare_with_memory(
                    &self.store,
                    &tx,
                    &caller,
                    &memory,
                    lists_left_out,
                );
                let mut gate = crate::dl::gate::check_commit_with_memory(
                    &self.store,
                    &tx,
                    &caller,
                    &memory,
                    &mut bounds,
                    &evidence::EvidenceView::new(&requester.read, &tx),
                    &|view, dl_gate_budget| {
                        self.view_reason(view, None, dl_gate_budget, &resources)
                    },
                    &envelope,
                );
                if let Some(error) = gate.memory_stop.take() {
                    return Err(store_error(error));
                }
                if let Some(reject) = gate.reject.take() {
                    return Err(known_error(MutationError::Rejected(Box::new(reject))));
                }
                // The gate or bounds supply the premise's omission record. The rules route
                // records no omission. A delta carries its base's record. Other unread
                // premises have no record.
                let record = bounds.left_out.take().or_else(|| match &bounds.prepared {
                    crate::dl::bounds::Prepared::Rules(_) => Some(None),
                    crate::dl::bounds::Prepared::Delta(_) => {
                        crate::service::PublicationBasis::left_out(tx.base())
                    }
                    crate::dl::bounds::Prepared::Rebuilt(_)
                    | crate::dl::bounds::Prepared::Unavailable => None,
                });
                Some((gate, bounds, record))
            } else {
                None
            };
            let shacl_view = evidence::EvidenceView::new(&requester.read, &tx);
            // The view's OWL 2 DL reason is looked for even where the whole data is
            // consistent: the RDF mapping isn't monotone (an annotation property declared in
            // another graph changes what the view's statements say).
            let (receipt, shapes) = self.store.shacl_gate(
                &tx,
                ticket,
                &resources,
                store_error,
                &shacl_view,
                |view, after| self.view_reason(view, Some(after), &dl_own_budget, &resources),
            )?;
            // The new record shares the gate's witness. Where the gate did not ask for one,
            // judge it under the writer slot before taking the commit's rights.
            let witness = dl.as_ref().and_then(|(gate, _, _)| gate.ill_typed);
            let dl_status = dl.as_ref().and_then(|(gate, _, left_out)| {
                gate.record_verdict.then(|| crate::dl::DlStatus {
                    revision: tx.base().revision() + 1,
                    consistency: gate.checked.clone(),
                    left_out: left_out.clone(),
                })
            });
            let dl_upper = dl
                .as_ref()
                .map(|(_, bounds, _)| bounds.published(&self.store, tx.base()));
            let left_out = dl.as_ref().and_then(|(_, _, note)| note.clone());
            debug_assert!(ql.is_none() || dl.is_none());
            let certificate = self.store.successor(
                &tx,
                (literal_equality, witness),
                dl_status,
                dl_upper.clone(),
                left_out,
                ql_assessment,
                receipt,
                &memory,
            );
            #[cfg(any(test, feature = "fault-points"))]
            self.wait_hold(HoldPoint::CommitClaim);
            let claimed = write_stop.begin_commit()?;
            // What the commit touched, for the support graph sets kept for readers under
            // graph access (only while there are any).
            let supports = self.store.supports();
            let touched = supports.wants_commits().then(|| supports.touched(&tx));
            let before = tx.base().revision();
            // Nothing pending publishes no version: keep the one the DL gate checked, only then.
            let unchanged = dl.as_ref().is_some_and(|(gate, _, _)| gate.record_verdict)
                && tx.pending() == (0, 0)
                && tx.inferred_pending() == (0, 0);
            let base = unchanged.then(|| tx.base().clone());
            // Its rights hold from here through the publication (contracts.md, lock order).
            let rights = ticket.hold_rights()?;
            // In quarantine (the base's record holds the rules' hold) the commit checks only its
            // own facts: its record carries the hold, not assessed, and the marker goes before
            // the commit publishes: a removal that fails fails the write.
            let writer = tx.writer().expect("a transaction holds the writer slot");
            let quarantined = crate::service::Certificate::assessment(tx.base(), replica).held;
            if quarantined {
                self.store.forget_marker(writer).map_err(store_error)?;
            } else if literal_equality {
                let marked = self.store.literals_equated(writer, tx.base());
                marked.map_err(store_error)?;
            }
            // The commit's membership changes are noted in the rewriting its publication gets,
            // the store's, before it publishes; a publication without one notes nothing.
            let rewriting = certificate
                .as_ref()
                .and_then(crate::service::Certificate::rewriting_in);
            if let Some(certificate) = certificate {
                tx.vouch(certificate);
            }
            if let Some(shapes) = shapes {
                tx.keep_watched(Arc::new(shapes));
            }
            let tagging = preparation.tagging.lock();
            let committed = match rewriting {
                Some(ql) => publishing(ticket, report, tx, receipt, |tx| ql.commit(tx)),
                None => publishing(ticket, report, tx, receipt, |tx| tx.commit()),
            };
            if let Some(held_since) = held_since {
                tracing::debug!(
                    writer_us = held_since.elapsed().as_micros() as u64,
                    "OWL 2 QL commit released writer"
                );
            }
            drop(tagging);
            drop(claimed);
            #[cfg(test)]
            if committed.is_err() {
                crate::service::hooks::run(&crate::service::hooks::AFTER_FAILED_COMMIT);
            }
            let (summary, report) = committed.map_err(|error| MutationError::Store {
                kind,
                source: StoreError::Engine(error),
            })?;
            drop(rights);
            #[cfg(test)]
            crate::service::hooks::run(&crate::service::hooks::AFTER_WRITE_PUBLICATION);
            if let Some(touched) = touched {
                supports.note_commit(before, summary.revision, touched);
            }
            // Known to leave none out, by rules that read lists, the version isn't scanned for one
            // at its first read.
            let known = rules.has_list_rules() && !lists_left_out;
            let published = self.store.engine().snapshot();
            if known && published.revision() == summary.revision {
                let facts = crate::reader_facts::ReaderFacts::of_every_graph(&published);
                let _ = facts.list_left_out.set(false);
            }
            if let Some((gate, bounds, left_out)) = dl {
                crate::dl::bounds::install(
                    &self.store,
                    bounds,
                    dl_upper.expect("DL publication").compiled(),
                    summary.revision,
                );
                if gate.record_verdict {
                    let status = crate::dl::DlStatus {
                        revision: summary.revision,
                        consistency: gate.checked,
                        left_out,
                    };
                    // Nothing published: the verdict is the checked version's, not a newer one's.
                    if let Some(base) = base.as_ref().filter(|_| summary.revision == before) {
                        PublicationBasis::record_dl(base, status.clone());
                    }
                    self.store.dl().record(status);
                }
            }
            // A no-op keeps its base. A commit that changed the reading cannot keep a program
            // grounded under the previous reading.
            let next_key = if summary.revision == base_key.0 {
                base_key
            } else {
                (summary.revision, reading)
            };
            if next_key.1 != base_key.1 {
                *ground = None;
            } else if let Some(program) = changed {
                *ground = Some((next_key, program));
            } else if let Some((at, _)) = ground.as_mut().filter(|(at, _)| *at == base_key) {
                *at = next_key;
            }
            let covered = cached(&ground, ground_key(&self.store.engine().snapshot())).is_some();
            drop(ground);
            if !covered {
                self.store.engine().notify_publication();
            }
            #[cfg(test)]
            crate::service::hooks::run(&crate::service::hooks::BEFORE_REVALIDATION);
            // In quarantine the commit checked only its own facts: revalidate everything, so
            // the store leaves quarantine once the data is repaired. The commit itself stands:
            // where this fails, its caller got what it asked for, the store says whether it is
            // still in quarantine, and the log says why.
            if quarantined
                && let Err(error) = self
                    .store
                    .rematerialise_until(&rules, &|| self.is_retired())
                && !(matches!(error, StoreError::MaterialisationCancelled) && self.is_retired())
            {
                tracing::error!(%error, "revalidation after a commit in quarantine failed");
            }
            return Ok(report);
        }

        // Without reasoning, commits don't maintain the inferred stack, and no rules' hold is
        // carried: the rules don't run.
        let shacl_view = evidence::EvidenceView::new(&requester.read, &tx);
        // No OWL 2 reasoning: no OWL 2 reason to look for.
        let resources = context.resources();
        let (receipt, shapes) = self.store.shacl_gate(
            &tx,
            ticket,
            &resources,
            store_error,
            &shacl_view,
            |view, after| self.view_reason(view, Some(after), &|_| None, &resources),
        )?;
        let claimed = write_stop.begin_commit()?;
        let rights = ticket.hold_rights()?;
        if tx.pending() != (0, 0) || tx.inferred_pending() != (0, 0) {
            self.store
                .forget_marker(tx.writer().expect("a transaction holds the writer slot"))
                .map_err(store_error)?;
        }
        tx.vouch(self.store.unreasoned_basis(receipt));
        if let Some(shapes) = shapes {
            tx.keep_watched(Arc::new(shapes));
        }
        let (_, report) =
            publishing(ticket, report, tx, receipt, |tx| tx.commit()).map_err(|error| {
                MutationError::Store {
                    kind,
                    source: StoreError::Engine(error),
                }
            })?;
        drop(claimed);
        drop(rights);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_WRITE_PUBLICATION);
        Ok(report)
    }

    /// What a committer that may read only some graphs is told of a rejection, whichever
    /// gate rejected ([`evidence`]): the first reason its own view shows, in the gates'
    /// order. `dl`: the view's OWL 2 DL reason (`None` without the DL gate). Its OWL 2 RL
    /// reason isn't looked for yet: that needs a bounded, charged ground program of its view
    /// (Q07 S1b), so it is told the DL or SHACL reason its view shows, or none.
    fn view_reason(
        &self,
        view: &evidence::EvidenceView<'_, '_>,
        pending: Option<&nrese_engine::Snapshot>,
        dl: &dyn Fn(&evidence::EvidenceView<'_, '_>) -> Option<evidence::Draft>,
        resources: &nrese_sparql::Resources,
    ) -> evidence::Draft {
        if resources.check().is_err() {
            return evidence::nothing_shown();
        }
        dl(view).unwrap_or_else(|| self.view_reason_after_dl(view, pending, resources))
    }

    /// What a restricted committer is told after the OWL 2 DL reason ([`evidence`]): the
    /// SHACL reason its view shows, where the gate rejects on one, else that its view shows
    /// none.
    fn view_reason_after_dl(
        &self,
        view: &evidence::EvidenceView<'_, '_>,
        pending: Option<&nrese_engine::Snapshot>,
        resources: &nrese_sparql::Resources,
    ) -> evidence::Draft {
        if resources.check().is_err() {
            return evidence::nothing_shown();
        }
        let ShaclGate::Enforce(least) = self.store.config().shacl_gate else {
            return evidence::nothing_shown();
        };
        let rejects =
            |result: &nrese_shacl::ValidationResult| severity(result.severity.as_str()) >= least;
        crate::shacl::view_reason(
            view,
            pending,
            &self.store.config().shapes_graph,
            rejects,
            self.store.config().shacl_reject_results,
            resources,
        )
        .unwrap_or_else(evidence::nothing_shown)
    }

    fn record_run(&self, run: ReasoningRunRecord) {
        if let Ok(mut slot) = self.last_reasoning_run.write() {
            *slot = Some(run);
        }
    }
}

const STOP_NONE: u8 = 0;
const STOP_TICKET: u8 = 1;
const STOP_RETIRED: u8 = 2;

/// The single stop predicate and stop-to-error mapping for one write in
/// [`MutationPipeline::apply_noted`].
///
/// The first stop that fires latches its cause (retirement wins if both hold). A write cut
/// short by retirement always ends [`MutationError::Retired`] rather than committing or
/// returning a partial rejection, while a write during which no stop fired still commits
/// if it reaches the commit claim, unless its store was removed.
struct WriteStop<'a> {
    pipeline: &'a MutationPipeline,
    ticket: &'a MutationTicket,
    cause: AtomicU8,
}

impl<'a> WriteStop<'a> {
    fn new(pipeline: &'a MutationPipeline, ticket: &'a MutationTicket) -> Self {
        Self {
            pipeline,
            ticket,
            cause: AtomicU8::new(STOP_NONE),
        }
    }

    fn record(&self, cause: u8) {
        let _ = self
            .cause
            .compare_exchange(STOP_NONE, cause, Ordering::AcqRel, Ordering::Acquire);
    }

    /// The single stop predicate for this write: retired pipeline or cancelled ticket.
    /// Records which cause first fired; retirement wins if both hold.
    fn stopped(&self) -> bool {
        if self.pipeline.is_retired() {
            self.record(STOP_RETIRED);
            true
        } else if self.ticket.stop_requested() {
            self.record(STOP_TICKET);
            true
        } else {
            false
        }
    }

    fn retired_fired(&self) -> bool {
        self.cause.load(Ordering::Acquire) == STOP_RETIRED
    }

    fn retired_error(&self) -> MutationError {
        self.ticket.end_error(MutationError::Retired)
    }

    fn cancelled_error(&self) -> MutationError {
        self.ticket.end_error(MutationError::Cancelled)
    }

    fn caller_error(&self) -> MutationError {
        match self.cause.load(Ordering::Acquire) {
            STOP_RETIRED => self.retired_error(),
            STOP_TICKET => self.cancelled_error(),
            _ if self.pipeline.is_retired() => self.retired_error(),
            _ => self.cancelled_error(),
        }
    }

    fn interrupted(
        &self,
        memory: &crate::service::MemoryStop,
        interrupted: nrese_reasoner::delta::Interrupted,
        store_error: impl FnOnce(StoreError) -> MutationError,
    ) -> MutationError {
        memory
            .error(interrupted)
            .map_or_else(|| self.caller_error(), store_error)
    }

    fn materialisation(
        &self,
        error: StoreError,
        store_error: impl FnOnce(StoreError) -> MutationError,
    ) -> MutationError {
        match error {
            StoreError::MaterialisationCancelled => self.caller_error(),
            // The rebuild's install, not this write's.
            StoreError::Installed { cause, .. } => store_error(*cause),
            error => store_error(error),
        }
    }

    fn check_entry(&self) -> Result<(), MutationError> {
        if self.ticket.is_cancelled() {
            return Err(MutationError::Cancelled);
        }
        if self.pipeline.is_retired() {
            return Err(self.retired_error());
        }
        Ok(())
    }

    fn check_after_work(&self) -> Result<(), MutationError> {
        match self.cause.load(Ordering::Acquire) {
            STOP_RETIRED => return Err(self.retired_error()),
            STOP_TICKET => return Err(self.cancelled_error()),
            _ => {}
        }
        if self.pipeline.is_retired() {
            return Err(self.retired_error());
        }
        if self.ticket.stop_requested() {
            return Err(self.cancelled_error());
        }
        Ok(())
    }

    fn check_after_slot(&self) -> Result<(), MutationError> {
        if self.pipeline.is_retired() {
            return Err(self.retired_error());
        }
        if self.ticket.is_cancelled() {
            return Err(MutationError::Cancelled);
        }
        Ok(())
    }

    /// Claims the commit. No removal comes between the claim and the drop of what this
    /// returns, which the caller keeps until the commit is published.
    fn begin_commit(&self) -> Result<parking_lot::MutexGuard<'a, bool>, MutationError> {
        let removed = self.pipeline.preparation.installation.lock();
        if *removed || self.retired_fired() {
            return Err(self.retired_error());
        }
        if !self.ticket.begin_commit() {
            return Err(MutationError::Cancelled);
        }
        Ok(removed)
    }

    fn finish(
        &self,
        result: Result<MutationCommitReport, MutationError>,
    ) -> Result<MutationCommitReport, MutationError> {
        match result {
            Err(error)
                if self.retired_fired()
                    && !matches!(
                        &error,
                        MutationError::Store { source, .. }
                            if source.process_memory_stop().is_some()
                    ) =>
            {
                Err(self.retired_error())
            }
            other => other,
        }
    }
}

#[cfg(any(test, feature = "fault-points"))]
const DELTA_HOLD_LIMIT: Duration = Duration::from_secs(60);

/// A point where a test can hold a write, just before the step each variant names.
#[cfg(any(test, feature = "fault-points"))]
#[derive(Clone, Copy, Debug)]
enum HoldPoint {
    DeltaReasoning = 0,
    RejectionFollowup = 1,
    DlGate = 2,
    CommitClaim = 3,
}

#[cfg(any(test, feature = "fault-points"))]
#[derive(Debug)]
struct HoldSite {
    reached: mpsc::SyncSender<()>,
    released: mpsc::Receiver<()>,
    ended: mpsc::SyncSender<bool>,
}

#[cfg(any(test, feature = "fault-points"))]
impl HoldSite {
    fn wait(self) {
        let _ = self.reached.try_send(());
        let by_release =
            self.released.recv_timeout(DELTA_HOLD_LIMIT) != Err(mpsc::RecvTimeoutError::Timeout);
        let _ = self.ended.try_send(by_release);
    }
}

/// A one-shot hold in [`MutationPipeline::apply`] at a named stage: the write holds
/// the engine's writer slot and waits until the hold is released or dropped (at most
/// 60 seconds).
#[cfg(any(test, feature = "fault-points"))]
pub struct DeltaReasoningHold {
    holds: Arc<parking_lot::Mutex<[Option<HoldSite>; 4]>>,
    point: HoldPoint,
    reached: mpsc::Receiver<()>,
    release: Option<mpsc::SyncSender<()>>,
    ended: mpsc::Receiver<bool>,
}

#[cfg(any(test, feature = "fault-points"))]
impl DeltaReasoningHold {
    /// Waits until the write has reached the hold, with the writer slot held.
    pub fn wait(&self, deadline: Duration) {
        self.reached
            .recv_timeout(deadline)
            .unwrap_or_else(|_| panic!("the write did not reach {:?}", self.point));
    }

    /// Releases the held write and waits until it has resumed; `false` if it went on by
    /// itself at the hold limit first or did not resume in time.
    pub fn release(mut self, deadline: Duration) -> bool {
        self.release.take();
        self.ended.recv_timeout(deadline) == Ok(true)
    }
}

#[cfg(any(test, feature = "fault-points"))]
impl Drop for DeltaReasoningHold {
    fn drop(&mut self) {
        self.holds.lock()[self.point as usize] = None;
    }
}
