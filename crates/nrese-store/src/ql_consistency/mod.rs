//! OWL 2 QL admission and consistency over an asserted snapshot.

mod admission;
mod datatype;
mod facts;
mod kept;
mod kernel;
mod maintenance;
mod sources;
mod witness;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nrese_engine::{Snapshot, TermId};
use nrese_exec::{Budget, Reservation};
use nrese_owl::{Statement, Term, Treatments};
use nrese_rdf::Term as RdfTerm;

use crate::dl::{query, source};
use crate::{StoreError, StoreResult};

use kept::{BuildCharge, Heap};
use kernel::{ClashKey, KeySupports};
use witness::{Evidence, OwlValues, ValueRead};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Cause {
    /// The omitted reading imposes no negation of its own. Consistency still
    /// requires a model of the full reading alongside the admitted constraints.
    OmittedPositive,
    OmittedNegative,
    Residue,
    TwoKinds,
    GlobalRestriction,
    UnknownDatatype,
    Unsupported,
    InvalidLiteral,
    Unresolved,
    CustomRules,
    AssessmentMemory,
}

impl Cause {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::OmittedPositive => "omitted-positive",
            Self::OmittedNegative => "omitted-negative",
            Self::Residue => "residue",
            Self::TwoKinds => "two-kinds",
            Self::GlobalRestriction => "global-restriction",
            Self::UnknownDatatype => "unknown-datatype",
            Self::Unsupported => "unsupported",
            Self::InvalidLiteral => "invalid-literal",
            Self::Unresolved => "unresolved",
            Self::CustomRules => "custom-rules",
            Self::AssessmentMemory => "assessment-memory",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Omissions {
    pub causes: BTreeSet<Cause>,
    pub values: BTreeMap<Term, BTreeSet<Cause>>,
}

impl Omissions {
    fn note(&mut self, cause: Cause) {
        self.causes.insert(cause);
    }

    fn value_gap(&mut self, term: Term, cause: Cause) {
        self.note(cause);
        self.values.entry(term).or_default().insert(cause);
    }
}

/// The assertion set belongs to the snapshot. Import resolution and the rule program
/// are determined by the caller for that same snapshot.
pub(crate) struct Binding<'a> {
    pub budget: &'a Budget,
    pub unresolved: &'a BTreeSet<TermId>,
    pub custom_rules: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Consistent,
    Inconsistent,
    Undecided,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StoreReading {
    UndeclaredProperty(String),
    RepeatedOperand(Statement),
}

#[derive(Debug)]
pub(crate) struct Certificate {
    pub keys: BTreeSet<ClashKey>,
    pub supports: KeySupports,
    state: maintenance::State,
}

type CertificateEvidence = (BTreeSet<Statement>, BTreeSet<ValueRead>);

impl Certificate {
    fn new(supports: KeySupports, state: maintenance::State) -> Self {
        Self {
            keys: supports.keys().cloned().collect(),
            supports,
            state,
        }
    }

    fn evidence(&self) -> CertificateEvidence {
        self.state
            .certificate_evidence(self.keys.first().expect("a clash certificate"))
    }

    fn statements(&self) -> BTreeSet<Statement> {
        self.evidence().0
    }

    #[cfg(test)]
    fn value_reads(&self) -> BTreeSet<ValueRead> {
        self.evidence().1
    }
}

impl PartialEq for Certificate {
    fn eq(&self, other: &Self) -> bool {
        self.supports == other.supports && self.evidence() == other.evidence()
    }
}

impl Eq for Certificate {}

impl Heap for Certificate {
    fn heap(&self) -> usize {
        self.keys.heap() + self.supports.heap()
    }
}

#[derive(Debug)]
pub(crate) struct QlAssessment {
    pub verdict: Verdict,
    pub basis: BTreeSet<StoreReading>,
    pub omissions: Omissions,
    pub unresolved: BTreeSet<TermId>,
    pub keys: BTreeSet<ClashKey>,
    pub supports: KeySupports,
    pub certificate: Option<Certificate>,
    state: Option<maintenance::State>,
    pub invalid: Option<TermId>,
    report: crate::service::ConsistencyReport,
    _kept: Option<Reservation>,
}

pub(crate) enum Refutation {
    Clash(nrese_reasoner::RejectExplanation),
    NoClash,
    Outside,
}

impl QlAssessment {
    pub(crate) fn assessment_memory_stop() -> Self {
        let mut omissions = Omissions::default();
        omissions.note(Cause::AssessmentMemory);
        Self {
            verdict: Verdict::Undecided,
            omissions,
            basis: Default::default(),
            unresolved: Default::default(),
            keys: Default::default(),
            supports: Default::default(),
            certificate: None,
            state: None,
            invalid: None,
            report: Default::default(),
            _kept: None,
        }
        .with_report()
    }

    pub(crate) fn stopped_for_memory(&self) -> bool {
        self.omissions.causes.contains(&Cause::AssessmentMemory)
    }

    fn with_kept_fallback(result: StoreResult<Self>) -> StoreResult<Self> {
        match result {
            Err(error) if error.memory_refusal().is_some() => Ok(Self::assessment_memory_stop()),
            result => result,
        }
    }

    pub(crate) fn maintain(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<Self>> {
        let Some(state) = &self.state else {
            return Ok(None);
        };
        match state.advance(self, tx, stop) {
            Err(error) if error.memory_refusal().is_some() => {
                Ok(Some(Self::assessment_memory_stop()))
            }
            result => result,
        }
    }

    pub(crate) fn unchanged(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<bool> {
        self.state
            .as_ref()
            .map_or(Ok(false), |state| state.unchanged(tx, stop))
    }

    pub(crate) fn invalid_after(
        &self,
        tx: &nrese_engine::Transaction<'_>,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<Option<TermId>>> {
        if self.state.is_none() {
            return Ok(None);
        }
        let invalid = query::ill_typed_after(tx, self.invalid, stop)
            .ok_or(StoreError::MaterialisationCancelled)?;
        // The lexical report names the first bad literal of the final view.
        // A newly asserted invalid term could change which witness that is.
        let new_invalid = invalid.is_some()
            && tx
                .inserted()
                .any(|quad| stop() || query::is_ill_typed(quad.object, &|id| tx.decode(id)));
        check_stop(stop)?;
        Ok((!new_invalid).then_some(invalid))
    }

    #[cfg(any(debug_assertions, test))]
    pub(crate) fn assert_fresh(&self, fresh: &Self) {
        assert_eq!(self.verdict, fresh.verdict, "QL verdict");
        assert_eq!(self.omissions, fresh.omissions, "QL causes and gaps");
        assert_eq!(self.unresolved, fresh.unresolved, "QL imports");
        assert_eq!(self.basis, fresh.basis, "QL admission evidence");
        assert_eq!(self.keys, fresh.keys, "QL repair keys");
        assert_eq!(self.supports, fresh.supports, "QL repair key supports");
        assert_eq!(self.certificate, fresh.certificate, "QL clash certificate");
    }

    pub(crate) fn status(&self) -> crate::ConsistencyStatus {
        use crate::ConsistencyStatus;
        match self.verdict {
            Verdict::Consistent => ConsistencyStatus::Consistent,
            Verdict::Inconsistent => ConsistencyStatus::Inconsistent {
                violations: self
                    .certificate
                    .as_ref()
                    .map_or(0, |proof| proof.keys.len()),
            },
            Verdict::Undecided => ConsistencyStatus::Undecided {
                violations: 0,
                why: crate::WhyUndecided::OutsideQl,
            },
        }
    }

    fn with_report(mut self) -> Self {
        let causes = self
            .omissions
            .causes
            .iter()
            .map(|cause| cause.as_str())
            .collect();
        self.report = crate::service::ConsistencyReport::of(self.status(), causes);
        self
    }

    pub(crate) fn report(&self) -> &crate::service::ConsistencyReport {
        &self.report
    }

    pub(crate) fn named_class(
        &self,
        triple: &nrese_rdf::Triple,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<bool>> {
        self.state
            .as_ref()
            .map_or(Ok(None), |state| state.positive(triple, stop))
    }

    pub(crate) fn refute(
        &self,
        at: &Snapshot,
        triple: &nrese_rdf::Triple,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Refutation> {
        self.state
            .as_ref()
            .map_or(Ok(Refutation::Outside), |state| {
                state.refute(at, triple, stop)
            })
    }

    pub(crate) fn mark(
        &self,
        snapshot: &Snapshot,
        status: &mut nrese_sparql::Completeness,
        reads: (&nrese_sparql_syntax::Query, &query::Reads),
    ) {
        match self.verdict {
            Verdict::Consistent => return,
            Verdict::Inconsistent => status.incomplete(
                "consistency",
                "the asserted data are inconsistent under OWL 2 QL".to_owned(),
            ),
            Verdict::Undecided => status.incomplete(
                "consistency",
                format!(
                    "consistency under OWL 2 QL is undecided ({})",
                    self.report.causes.join(", ")
                ),
            ),
        }
        if let Some(&target) = self.unresolved.first() {
            let target = snapshot
                .decode(target)
                .map_or_else(|| format!("term {}", target.raw()), |term| term.to_string());
            status.incomplete(
                "rules",
                format!("the store holds owl:imports {target}, and no ontology with that IRI is loaded: its axioms take no part in reasoning"),
            );
        }
        query::negation_rule(status, reads, "consistency");
    }

    pub(crate) fn explanation(
        &self,
        decode: &dyn Fn(TermId) -> Option<RdfTerm>,
    ) -> Option<nrese_reasoner::RejectExplanation> {
        let proof = self.certificate.as_ref()?;
        let key = proof.keys.first()?;
        Some(nrese_reasoner::RejectExplanation {
            summary: format!("OWL 2 QL clash: {}", key.denial),
            violated_constraint: key.denial.clone(),
            focus_resource: key.individuals.join(", "),
            evidence: explain_statements(&proof.statements(), decode),
        })
    }
}

fn explain_statements(
    statements: &BTreeSet<Statement>,
    decode: &dyn Fn(TermId) -> Option<RdfTerm>,
) -> Vec<nrese_reasoner::RejectEvidence> {
    statements
        .iter()
        .filter_map(|statement| {
            let [subject, predicate, object] =
                statement.triple.map(|id| decode(TermId::from_raw(id)));
            Some(nrese_reasoner::RejectEvidence {
                role: "premise",
                subject: subject?.to_string(),
                predicate: predicate?.to_string(),
                object: object?.to_string(),
                origin: "asserted".to_owned(),
            })
        })
        .collect()
}

fn check_stop(stop: &dyn Fn() -> bool) -> StoreResult<()> {
    if stop() {
        return Err(StoreError::MaterialisationCancelled);
    }
    Ok(())
}

/// Decide from assertions and the evidence bound to this snapshot.
#[cfg(test)]
pub(crate) fn decide(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
) -> StoreResult<QlAssessment> {
    decide_with_evidence(snapshot, binding, stop, &OwlValues)
}

#[cfg(test)]
pub(crate) fn decide_from_witness(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    invalid: Option<TermId>,
) -> StoreResult<QlAssessment> {
    decide_kept(
        snapshot,
        binding,
        stop,
        Some(invalid),
        Arc::new(Budget::unlimited()),
    )
}

pub(crate) fn decide_kept(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    invalid: Option<Option<TermId>>,
    budget: Arc<Budget>,
) -> StoreResult<QlAssessment> {
    #[cfg(test)]
    tests::note_attempt();
    check_stop(stop)?;
    let Some(charge) = BuildCharge::start(snapshot, budget, stop)? else {
        return Ok(QlAssessment::assessment_memory_stop());
    };
    let invalid = match invalid {
        Some(invalid) => invalid,
        None => query::ill_typed(snapshot, stop).ok_or(StoreError::MaterialisationCancelled)?,
    };
    decide_with_witness(snapshot, binding, stop, &OwlValues, invalid, charge)
}

#[cfg(test)]
fn decide_with_evidence(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    evidence: &dyn Evidence,
) -> StoreResult<QlAssessment> {
    check_stop(stop)?;
    let invalid = query::ill_typed(snapshot, stop).ok_or(StoreError::MaterialisationCancelled)?;
    let charge = BuildCharge::start(snapshot, Arc::new(Budget::unlimited()), stop)?
        .expect("unlimited kept budget");
    decide_with_witness(snapshot, binding, stop, evidence, invalid, charge)
}

fn decide_with_witness(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    evidence: &dyn Evidence,
    invalid: Option<TermId>,
    mut charge: BuildCharge,
) -> StoreResult<QlAssessment> {
    #[cfg(test)]
    tests::note_build();
    check_stop(stop)?;
    let (ontology, statements) =
        source::read_premise(snapshot, binding.budget, &Treatments::default(), true)?;
    let decode = |id| snapshot.decode(id);
    let name = |term| match decode(TermId::from_raw(term)) {
        Some(RdfTerm::NamedNode(iri)) => iri.into_string(),
        Some(term) => term.to_string(),
        None => unreachable!("the ontology is read in this snapshot's vocabulary"),
    };
    let mut reading = admission::read(&ontology, &name, stop, evidence)?;
    if let Some(term) = invalid {
        reading
            .omissions
            .value_gap(term.raw(), Cause::InvalidLiteral);
    }
    if !binding.unresolved.is_empty() {
        reading.omissions.note(Cause::Unresolved);
    }
    if binding.custom_rules {
        reading.omissions.note(Cause::CustomRules);
    }
    let guard = maintenance::Guard::new(
        &ontology,
        &statements,
        std::mem::take(&mut reading.unstable),
        &decode,
        |name| snapshot.lookup(name.into()),
    );
    let result = maintenance::State::compile(guard, reading, binding.unresolved, &mut charge, stop);
    drop(charge);
    QlAssessment::with_kept_fallback(result.and_then(|(state, keys, certificate)| {
        state.assessment(keys, certificate, invalid, binding.unresolved.clone(), stop)
    }))
}

#[cfg(test)]
mod sequence_tests;
#[cfg(test)]
mod tests;
