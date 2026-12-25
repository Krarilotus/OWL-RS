use nrese_reasoner::ReasonerRunStatus;
use nrese_reasoner::RejectExplanation;

use super::attribution::RejectAttribution;
use crate::reasoning::{MaterialisationReport, OntologyDiagnostic};

/// One commit-path reasoning run (reasoner v2), kept for operator diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningRunRecord {
    pub revision: u64,
    pub status: ReasonerRunStatus,
    pub ruleset: String,
    /// Inferred statements after the run, and those it added and removed.
    pub inferred_triples: u64,
    pub inferred_inserted: u64,
    pub inferred_deleted: u64,
    pub consistency_violations: u64,
    pub consistency: crate::service::ConsistencyReport,
    /// Their list stopped at its memory budget: `consistency_violations` is a lower bound.
    pub consistency_violations_at_least: bool,
    pub rounds: usize,
    pub elapsed_micros: u64,
    pub primary_reject: Option<RejectExplanation>,
    pub commit_attribution: Option<RejectAttribution>,
    pub rule_reject: Option<(RejectExplanation, Option<RejectAttribution>)>,
    /// Ontology axioms the commit made unusable (at most
    /// [`crate::reasoning::MAX_REPORTED_DIAGNOSTICS`]), and how many there are.
    pub diagnostics: Vec<OntologyDiagnostic>,
    pub diagnostics_total: usize,
    /// What the maintenance did, in counts.
    pub work: nrese_reasoner::delta::policy::Counts,
}

impl ReasoningRunRecord {
    pub fn from_report(
        report: &MaterialisationReport,
        refused: bool,
        primary_reject: Option<RejectExplanation>,
        commit_attribution: Option<RejectAttribution>,
    ) -> Self {
        Self {
            revision: report.revision,
            status: if refused {
                ReasonerRunStatus::Rejected
            } else {
                ReasonerRunStatus::Completed
            },
            ruleset: report.ruleset.clone(),
            inferred_triples: report.inferred,
            inferred_inserted: report.inferred_inserted,
            inferred_deleted: report.inferred_deleted,
            consistency_violations: report.violations as u64,
            consistency: report.consistency.clone(),
            consistency_violations_at_least: report.violations_at_least,
            rounds: report.rounds,
            elapsed_micros: u64::try_from(report.elapsed.as_micros()).unwrap_or(u64::MAX),
            primary_reject,
            commit_attribution,
            rule_reject: None,
            diagnostics: report.diagnostics.clone(),
            diagnostics_total: report.diagnostics_total,
            work: report.work.clone(),
        }
    }

    pub fn likely_commit_trigger(&self) -> Option<(String, String, String)> {
        self.commit_attribution
            .as_ref()
            .and_then(RejectAttribution::likely_commit_trigger)
    }

    pub fn primary_reject_reason(&self) -> Option<String> {
        self.primary_reject
            .as_ref()
            .map(|reject| reject.summary.clone())
    }
}
