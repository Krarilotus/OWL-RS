use std::sync::{Arc, RwLock};

use nrese_reasoner::ReasonerService;

use super::attribution::attribute_reject_delta;
use super::command::{MutationCommand, MutationCommitReport};
use super::disposition::Route;
use super::error::{MutationError, RejectKind};
use super::evidence;
use super::prepare::{Preparation, cached, ground_key};
use super::record::ReasoningRunRecord;
use super::ticket::{MutationTicket, publishing};
use crate::config::{GateSeverity, ShaclGate};
use crate::delta::MutationDeltaPreview;
use crate::error::StoreError;
use crate::graph_store::{GraphDeleteReport, GraphTarget, GraphWriteReport, GraphWriteRequest};
use crate::service::{ReadBasis, StoreService};
use crate::update::{SparqlUpdateRequest, UpdateExecutionReport};

#[cfg(test)]
#[path = "../prepare_tests.rs"]
mod prepare_tests;

/// The single owner of write semantics: plan → validate → claim → commit.
///
/// 1. Open an engine transaction. Its writer slot serialises writers; readers never wait.
/// 2. Apply the command to the transaction. Nothing is visible yet, and the transaction's
///    exact delta *is* the preview: no copy of the dataset is made.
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
}

impl Drop for MutationPipeline {
    fn drop(&mut self) {
        self.preparation.close();
    }
}

impl MutationPipeline {
    pub fn new(store: Arc<StoreService>, reasoner: Arc<ReasonerService>) -> Self {
        let rules = reasoner.config().materialised_program();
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
        }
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
        let prepare = ends.kept + ends.empty + ends.later + ends.abandoned;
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
        *self.preparation.retired.lock() = true;
    }

    /// Whether [`Self::retire`] was called.
    pub fn is_retired(&self) -> bool {
        *self.preparation.retired.lock()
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
        let known_error = |error| ticket.end_error(error);
        let store_error = |source| known_error(MutationError::Store { kind, source });
        if ticket.is_cancelled() {
            return Err(MutationError::Cancelled);
        }
        if self.is_retired() {
            return Err(known_error(MutationError::Retired));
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
                let stop = || ticket.stop_requested() || self.is_retired();
                match self.store.rematerialise_until(rules, &stop) {
                    Ok(_) => {}
                    Err(StoreError::MaterialisationCancelled) if self.is_retired() => {
                        return Err(known_error(MutationError::Retired));
                    }
                    Err(StoreError::MaterialisationCancelled) => {
                        return Err(known_error(MutationError::Cancelled));
                    }
                    Err(error) => return Err(store_error(error)),
                }
            }
            #[cfg(test)]
            crate::service::hooks::run(&crate::service::hooks::AFTER_PREFLIGHT);
            let tx = self.store.engine().transaction();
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
            if !covered {
                self.store
                    .engine()
                    .check_writable()
                    .map_err(|error| store_error(error.into()))?;
            }
            if covered || self.store.config().replica || rayon::current_thread_index().is_some() {
                break (tx, Some(entry), held_since);
            }
            drop(entry);
            drop(tx);
            let joined = preparation.join(&self.store, ticket);
            if self.is_retired() {
                return Err(known_error(MutationError::Retired));
            }
            if ticket.stop_requested() {
                return Err(MutationError::Cancelled);
            }
            joined.map_err(store_error)?;
        };
        if let Some(note) = note {
            tx.note_commit(note);
        }
        // Checked with the writer slot held: a pipeline that took over the store
        // rematerialises after retiring this one, so a write that got the slot before
        // commits first and is recomputed, and one after is refused here.
        if self.is_retired() {
            return Err(known_error(MutationError::Retired));
        }
        if ticket.is_cancelled() {
            return Err(MutationError::Cancelled);
        }
        // The request's one envelope: its WHERE clauses and its DL gate draw from it, and so
        // does what a transfer reserves of the pending changes, for as long as they live.
        let envelope = self.store.envelope(None);
        tx.charge_pending_to(Arc::new(envelope.part()))
            .map_err(|error| store_error(error.into()))?;
        let context = self
            .store
            .update_context(envelope.clone(), ticket.evaluation_token());
        let report = command
            .apply(&mut tx, requester, &context)
            .map_err(store_error)?;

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
            let memory = self.store.memory_stop();
            let stop = || ticket.stop_requested() || memory.exceeded();
            let room = || memory.room();
            let operation = nrese_reasoner::eval::OperationStop::new(&stop)
                .within(&room)
                .counting_groundings(&preparation.commit_groundings);
            // The violations' list draws on the request's envelope: past it, the list stops
            // and the commit is still rejected (the change is inconsistent either way).
            let report_memory = Arc::new(envelope.part());
            let working_memory = || self.store.operation_memory();
            // A rebuild's own report judges only over a base its record assessed consistent.
            let replica = self.store.config().replica;
            let base_consistent = matches!(
                crate::service::Certificate::assessment(tx.base(), replica).rules,
                crate::ConsistencyStatus::Consistent
            );
            let (violations, mut materialisation, changed, literal_equality) =
                crate::reasoning::apply_delta(
                    program,
                    ground_before,
                    &mut tx,
                    &operation,
                    &report_memory,
                    &working_memory,
                    base_consistent,
                )
                .map_err(|interrupted| {
                    memory
                        .error(interrupted)
                        .map_or_else(|| known_error(MutationError::Cancelled), &store_error)
                })?;
            let rule_violation = !violations.consistent();
            let ql_basis = self
                .store
                .ql_successor(&tx, literal_equality, &report_memory, &stop)
                .map_err(|error| match error {
                    StoreError::MaterialisationCancelled => memory
                        .error(nrese_reasoner::delta::Interrupted::default())
                        .map_or_else(|| known_error(MutationError::Cancelled), &store_error),
                    error => store_error(error),
                })?;
            let ql = ql_basis.as_ref().and_then(|basis| basis.ql.as_deref());
            if let Some(ql) = ql {
                materialisation.consistency = ql.report().clone();
            }
            let ql_refusal = ql.and_then(|candidate| {
                let base = ReadBasis::of(tx.base()).and_then(|basis| basis.ql.as_deref());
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
            // fresh one, a reopened store's), the store's record of the pending version.
            let lists_left_out = match changed.as_ref().or(ground_before) {
                Some(p) => !p.list_diagnostics.is_empty(),
                None => self.store.lists_left_out(&tx.pending_snapshot()),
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
                            changed.as_ref().or(ground_before),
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
                let undecided = (ql.is_none() && dl.active())
                    .then(|| dl.undecided_after(&tx, lists_left_out, treatments))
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
                        (Some(RejectKind::RulePolicy), _, _) => {
                            format!("mutation violates {count} user rule check(s)")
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
            let dl = if self.store.dl().active() {
                let mut bounds =
                    crate::dl::bounds::prepare(&self.store, &tx, &stop, lists_left_out);
                let mut gate = crate::dl::gate::check_commit(
                    &self.store,
                    &tx,
                    &stop,
                    &mut bounds,
                    &evidence::EvidenceView::new(&requester.read, &tx),
                    &|view, dl_gate_budget| {
                        self.view_reason(view, None, dl_gate_budget, &resources)
                    },
                    &envelope,
                );
                if let Some(reject) = gate.reject.take() {
                    return Err(known_error(MutationError::Rejected(Box::new(reject))));
                }
                // What the premise of the rules' closure tells at the revision, named from the
                // transaction once, here: of the ontology the gate or the bounds read; on the
                // RL route nothing (the route holds only where the premise does); after a
                // delta, its base's record (the delta keeps what the reader reads); else no
                // record, never "nothing".
                let name = |t| crate::dl::consistency::named(&tx, t);
                bounds.record_gate_anonymous();
                let read = bounds
                    .ontology
                    .take()
                    .map(|o| crate::dl::query::left_out(&o, &name));
                let record = read.or_else(|| match &bounds.prepared {
                    crate::dl::bounds::Prepared::Rules(_) => Some(None),
                    crate::dl::bounds::Prepared::Delta(_) => {
                        crate::service::ReadBasis::left_out(tx.base())
                    }
                    crate::dl::bounds::Prepared::Rebuilt(_)
                    | crate::dl::bounds::Prepared::Unavailable => None,
                });
                Some((gate, bounds, record))
            } else {
                None
            };
            let shapes = crate::shacl::check_shapes(
                &tx,
                &self.store.config().shapes_graph,
                ticket,
                &evidence::EvidenceView::new(&requester.read, &tx),
            )
            .map_err(store_error)?;
            // The view's OWL 2 DL reason is looked for even where the whole data is
            // consistent: the RDF mapping isn't monotone (an annotation property declared in
            // another graph changes what the view's statements say).
            self.shacl_gate(
                &tx,
                ticket,
                &resources,
                store_error,
                &evidence::EvidenceView::new(&requester.read, &tx),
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
            debug_assert!(ql_basis.is_none() || dl.is_none());
            let certificate = ql_basis.or_else(|| {
                self.store.successor(
                    &tx,
                    literal_equality,
                    witness,
                    dl_status,
                    dl_upper.clone(),
                    left_out,
                    None,
                )
            });
            if !ticket.begin_commit() {
                return Err(MutationError::Cancelled);
            }
            // What the commit touched, for the support graph sets kept for readers under
            // graph access (only while there are any).
            let supports = self.store.supports();
            let touched = supports.wants_commits().then(|| supports.touched(&tx));
            let before = tx.base().revision();
            // Its rights hold from here through the publication (contracts.md, lock order).
            let rights = ticket.hold_rights()?;
            // In quarantine (the base's record holds the rules' hold) the commit checks only its
            // own facts: its record carries the hold, not assessed, and the marker goes before
            // the commit publishes: a removal that fails fails the write.
            let writer = tx.writer().expect("a transaction holds the writer slot");
            let quarantined = crate::service::Certificate::assessment(tx.base(), replica).held;
            if quarantined {
                self.store.forget_marker(writer).map_err(store_error)?;
            }
            if let Some(certificate) = certificate {
                tx.vouch(certificate);
            }
            if let Some(shapes) = shapes {
                tx.keep_watched(Arc::new(crate::shacl::ShapesCounted(Ok(shapes))));
            }
            let tagging = preparation.tagging.lock();
            let committed = publishing(ticket, report, tx, |tx| tx.commit());
            if let Some(held_since) = held_since {
                tracing::debug!(
                    writer_us = held_since.elapsed().as_micros() as u64,
                    "OWL 2 QL commit released writer"
                );
            }
            drop(tagging);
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
            (self.store.lists).commit(before, summary.revision, lists_left_out);
            if let Some((gate, bounds, left_out)) = dl {
                crate::dl::bounds::install(
                    &self.store,
                    bounds,
                    dl_upper.expect("DL publication").compiled(),
                    summary.revision,
                );
                if gate.record_verdict {
                    self.store.dl().record(crate::dl::DlStatus {
                        revision: summary.revision,
                        consistency: gate.checked,
                        left_out,
                    });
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
                *ground = Some((next_key, Arc::new(program)));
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
            // the store leaves quarantine once the data is repaired. The commit itself stands.
            if quarantined && let Err(error) = self.store.rematerialise(&rules) {
                tracing::error!(%error, "revalidation after a commit in quarantine failed");
            }
            return Ok(report);
        }

        // Without reasoning, commits don't maintain the inferred stack, and no rules' hold is
        // carried: the rules don't run.
        self.store
            .forget_marker(tx.writer().expect("a transaction holds the writer slot"))
            .map_err(store_error)?;
        let shapes = crate::shacl::check_shapes(
            &tx,
            &self.store.config().shapes_graph,
            ticket,
            &evidence::EvidenceView::new(&requester.read, &tx),
        )
        .map_err(store_error)?;
        // No OWL 2 reasoning: no OWL 2 reason to look for.
        let resources = context.resources();
        self.shacl_gate(
            &tx,
            ticket,
            &resources,
            store_error,
            &evidence::EvidenceView::new(&requester.read, &tx),
            |view, after| self.view_reason(view, Some(after), &|_| None, &resources),
        )?;
        if !ticket.begin_commit() {
            return Err(MutationError::Cancelled);
        }
        let rights = ticket.hold_rights()?;
        tx.vouch(self.store.unreasoned_basis());
        if let Some(shapes) = shapes {
            tx.keep_watched(Arc::new(crate::shacl::ShapesCounted(Ok(shapes))));
        }
        let (_, report) = publishing(ticket, report, tx, |tx| tx.commit()).map_err(|error| {
            MutationError::Store {
                kind,
                source: StoreError::Engine(error),
            }
        })?;
        drop(rights);
        #[cfg(test)]
        crate::service::hooks::run(&crate::service::hooks::AFTER_WRITE_PUBLICATION);
        Ok(report)
    }

    /// The SHACL commit gate (C2): validates what the transaction's changes can affect,
    /// after reasoning, and rejects the commit if the policy says so. It runs on the write's
    /// `resources` (its cancellation and envelope). A validation they stop fails the write
    /// as `stopped` maps it, under every policy: it is no verdict on the data, so neither a
    /// rejection nor a warning to commit past.
    ///
    /// A restricted committer is told what `restricted` tells of its view ([`evidence`]).
    fn shacl_gate(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        ticket: &MutationTicket,
        resources: &nrese_sparql::Resources,
        stopped: impl FnOnce(StoreError) -> MutationError,
        view: &evidence::EvidenceView<'_, '_>,
        restricted: impl FnOnce(
            &evidence::EvidenceView<'_, '_>,
            &nrese_engine::Snapshot,
        ) -> evidence::Draft,
    ) -> Result<(), MutationError> {
        let gate = self.store.config().shacl_gate;
        if gate == ShaclGate::Off {
            return Ok(());
        }
        let shapes_graph = &self.store.config().shapes_graph;
        let report = match crate::shacl::introduced(tx, shapes_graph, resources, ticket) {
            Ok(report) => report,
            Err(error @ StoreError::SparqlEvaluation(_)) => return Err(stopped(error)),
            Err(error) => {
                ticket.claim_error()?;
                return Err(match view.shapes_error(shapes_graph, error) {
                    StoreError::ShaclShapes(problems) => {
                        MutationError::ShaclShapesUnusable(problems)
                    }
                    error => MutationError::Gate(error.to_string()),
                });
            }
        };
        let Some((report, pending)) = report else {
            return Ok(());
        };
        if report.results.is_empty() && report.failures.is_empty() {
            return Ok(());
        }
        let rejects = |result: &nrese_shacl::ValidationResult| matches!(gate, ShaclGate::Enforce(least) if severity(result.severity.as_str()) >= least);
        if matches!(gate, ShaclGate::Enforce(_))
            && (!report.failures.is_empty() || report.results.iter().any(rejects))
        {
            ticket.claim_error()?;
            let full = || {
                crate::shacl::refusal(
                    report,
                    rejects,
                    self.store.config().shacl_reject_results,
                    &resources.memory,
                    false,
                    || true,
                )
                .expect("the gate rejected a result or a validation failure")
            };
            let reject = view.reject(full, |view| restricted(view, &pending));
            Err(MutationError::Rejected(Box::new(reject)))
        } else {
            tracing::warn!(
                "{} (SHACL gate: not rejected)",
                crate::shacl::reported(report)
            );
            Ok(())
        }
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

/// A SHACL result's severity, as the gate's policy ranks it (a shape's own severity IRI
/// ranks as a violation).
fn severity(iri: &str) -> GateSeverity {
    match iri {
        "http://www.w3.org/ns/shacl#Info" => GateSeverity::Info,
        "http://www.w3.org/ns/shacl#Warning" => GateSeverity::Warning,
        _ => GateSeverity::Violation,
    }
}
