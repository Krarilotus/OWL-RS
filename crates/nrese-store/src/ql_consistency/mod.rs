//! OWL 2 QL admission and consistency over an asserted snapshot.

mod admission;
mod atom_counts;
mod datatype;
mod folded;
mod kept;
mod kernel;
mod maintenance;
mod singleton;
mod sources;
mod stop;
#[cfg(test)]
mod stored;
mod witness;

#[cfg(test)]
mod folded_tests;
#[cfg(test)]
mod retention_tests;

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
pub(crate) use stop::AssessmentStop;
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
#[cfg(test)]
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
pub(crate) struct ClashCertificate {
    pub keys: BTreeSet<ClashKey>,
    pub supports: KeySupports,
    state: maintenance::State,
    at: Arc<Snapshot>,
}

type CertificateEvidence = (BTreeSet<Statement>, BTreeSet<ValueRead>);

impl ClashCertificate {
    fn new(supports: KeySupports, state: maintenance::State, at: &Snapshot) -> StoreResult<Self> {
        assert!(!supports.is_empty(), "a clash certificate requires a proof");
        // An unpublished view shares the asserted runs without retaining the
        // certificate already attached to the source version.
        let at = at
            .stored()
            .with_inferred_added_within(&[], state.kept_budget())?;
        Ok(Self {
            keys: supports.keys().cloned().collect(),
            supports,
            state,
            at: Arc::new(at),
        })
    }

    fn evidence(&self) -> CertificateEvidence {
        self.state
            .certificate_evidence(&self.at, self.keys.first().expect("a clash certificate"))
    }

    fn statements(&self) -> BTreeSet<Statement> {
        self.evidence().0
    }

    #[cfg(test)]
    fn value_reads(&self) -> BTreeSet<ValueRead> {
        self.evidence().1
    }
}

impl PartialEq for ClashCertificate {
    fn eq(&self, other: &Self) -> bool {
        self.supports == other.supports && self.evidence() == other.evidence()
    }
}

impl Eq for ClashCertificate {}

impl Heap for ClashCertificate {
    fn heap(&self) -> usize {
        self.keys.heap() + self.supports.heap() + size_of::<Snapshot>() + 2 * size_of::<usize>()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Exact(ExactBasis),
    Singleton(singleton::BoundModel),
    Inconsistent(ClashCertificate),
    Undecided(UndecidedBasis),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExactBasis(BTreeSet<StoreReading>);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UndecidedBasis {
    AssessmentMemory,
    NoCheckedModel(singleton::Decline),
    BindingMismatch,
}

impl Heap for Decision {
    fn heap(&self) -> usize {
        match self {
            Self::Exact(basis) => basis.0.heap(),
            Self::Inconsistent(proof) => proof.heap(),
            Self::Singleton(_) | Self::Undecided(_) => 0,
        }
    }
}

#[derive(Debug)]
pub(crate) struct QlAssessment {
    pub decision: Decision,
    shared: Arc<Assessment>,
    _rebind: Option<Reservation>,
}

#[derive(Debug)]
pub(crate) struct Assessment {
    pub omissions: Omissions,
    pub unresolved: BTreeSet<TermId>,
    pub keys: BTreeSet<ClashKey>,
    pub supports: KeySupports,
    state: Option<maintenance::State>,
    pub invalid: Option<TermId>,
    report: crate::service::ConsistencyReport,
    _kept: Option<Reservation>,
}

impl std::ops::Deref for QlAssessment {
    type Target = Assessment;

    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub(crate) enum Refutation {
    Clash(nrese_reasoner::RejectExplanation),
    NoClash,
    Outside,
}

impl QlAssessment {
    /// The QL base and whether a separate user rule program contributes to the reading.
    pub(crate) fn ruleset(ruleset: &str) -> Option<bool> {
        let (base, custom) = ruleset
            .split_once("+custom:")
            .map_or((ruleset, false), |(base, _)| (base, true));
        (base == "owl2-ql").then_some(custom)
    }

    /// A completed assessment can follow the same asserted reading into a new
    /// publication. The writer supplies its current full view separately from
    /// the view being checked, since a scoped view can share its asserted identity.
    pub(crate) fn reuse_at(
        self: &Arc<Self>,
        assessed: nrese_engine::AssertedIdentity,
        at: &Snapshot,
        full: &Snapshot,
        before: &str,
        after: &str,
    ) -> StoreResult<Option<Arc<Self>>> {
        let identity = at.asserted_identity();
        let Some(reading) = Self::ruleset(after) else {
            return Ok(None);
        };
        if assessed != identity
            || at.identity().content != full.identity().content
            || Self::ruleset(before) != Some(reading)
            || self.state.is_none()
            || !self.is_for(identity)
        {
            return Ok(None);
        }
        self.for_publication(identity).map(Some)
    }

    pub(crate) fn assessment_memory_stop() -> Self {
        Self::without_state(UndecidedBasis::AssessmentMemory, Cause::AssessmentMemory)
    }

    pub(crate) fn mismatched_binding() -> &'static Arc<Self> {
        static MISMATCH: std::sync::OnceLock<Arc<QlAssessment>> = std::sync::OnceLock::new();
        MISMATCH.get_or_init(|| {
            Arc::new(Self::without_state(
                UndecidedBasis::BindingMismatch,
                Cause::Unsupported,
            ))
        })
    }

    fn without_state(blocker: UndecidedBasis, cause: Cause) -> Self {
        let mut omissions = Omissions::default();
        omissions.note(cause);
        Self {
            decision: Decision::Undecided(blocker),
            shared: Arc::new(Assessment {
                omissions,
                unresolved: Default::default(),
                keys: Default::default(),
                supports: Default::default(),
                state: None,
                invalid: None,
                report: Default::default(),
                _kept: None,
            }),
            _rebind: None,
        }
        .with_report()
    }

    pub(crate) fn stopped_for_memory(&self) -> bool {
        self.decision == Decision::Undecided(UndecidedBasis::AssessmentMemory)
    }

    #[cfg(test)]
    fn verdict(&self) -> Verdict {
        match self.decision {
            Decision::Exact(_) | Decision::Singleton(_) => Verdict::Consistent,
            Decision::Inconsistent(_) => Verdict::Inconsistent,
            Decision::Undecided(_) => Verdict::Undecided,
        }
    }

    #[cfg(test)]
    fn exact_readings(&self) -> Option<&BTreeSet<StoreReading>> {
        match &self.decision {
            Decision::Exact(basis) => Some(&basis.0),
            _ => None,
        }
    }

    pub(crate) fn clash(&self) -> Option<&ClashCertificate> {
        match &self.decision {
            Decision::Inconsistent(proof) => Some(proof),
            _ => None,
        }
    }

    pub(crate) fn bind(&mut self, publication: nrese_engine::AssertedIdentity) {
        if let Decision::Singleton(model) = &mut self.decision {
            model.bind(publication);
        }
    }

    pub(crate) fn is_for(&self, publication: nrese_engine::AssertedIdentity) -> bool {
        match &self.decision {
            Decision::Singleton(model) => model.is_at(publication),
            _ => true,
        }
    }

    pub(crate) fn for_publication(
        self: &Arc<Self>,
        publication: nrese_engine::AssertedIdentity,
    ) -> StoreResult<Arc<Self>> {
        let Decision::Singleton(bound) = &self.decision else {
            return Ok(Arc::clone(self));
        };
        if bound.is_at(publication) {
            return Ok(Arc::clone(self));
        }
        let mut bound = bound.clone();
        bound.bind(publication);
        let budget = self.state.as_ref().expect("a kept singleton").kept_budget();
        Self::with_kept_fallback(kept::reserve(budget, size_of::<Self>()).map(|charge| Self {
            decision: Decision::Singleton(bound),
            shared: Arc::clone(&self.shared),
            _rebind: Some(charge),
        }))
        .map(Arc::new)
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
        publication: nrese_engine::AssertedIdentity,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<Self>> {
        let Some(state) = &self.state else {
            return Ok(None);
        };
        match state.advance(self, tx, publication, stop) {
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
        if self.clash().is_some()
            && (tx.inserted().next().is_some() || tx.deleted().next().is_some())
        {
            return Ok(false);
        }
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
        assert_eq!(self.decision, fresh.decision, "QL decision and evidence");
        assert_eq!(self.omissions, fresh.omissions, "QL causes and gaps");
        assert_eq!(self.unresolved, fresh.unresolved, "QL imports");
        assert_eq!(self.keys, fresh.keys, "QL repair keys");
        assert_eq!(self.supports, fresh.supports, "QL repair key supports");
    }

    #[cfg(test)]
    fn assert_reference(&self, expected: &Self, at: &Snapshot) {
        self.assert_fresh(expected);
        assert_eq!(self.invalid, expected.invalid, "QL lexical witness");
        if let (Some(actual), Some(expected)) = (self.clash(), expected.clash()) {
            assert_eq!(actual.keys, expected.keys, "QL proof keys");
            for key in &actual.keys {
                assert_eq!(
                    actual.state.certificate_evidence(&actual.at, key),
                    expected.state.certificate_evidence(&expected.at, key),
                    "QL certificate evidence for {key:?}"
                );
            }
        }
        if let (Some(actual), Some(expected)) = (&self.state, &expected.state) {
            actual.assert_inputs(expected);
            actual.assert_hub_records(expected, at);
        }
    }

    #[cfg(test)]
    fn assert_questions(&self, expected: &Self, at: &Snapshot, questions: &[nrese_rdf::Triple]) {
        for triple in questions {
            assert_eq!(
                self.named_class(at, triple, &|| false).unwrap(),
                expected.named_class(at, triple, &|| false).unwrap(),
                "positive answer for {triple}"
            );
            assert_eq!(
                self.refute(at, triple, &|| false).unwrap(),
                expected.refute(at, triple, &|| false).unwrap(),
                "refutation for {triple}"
            );
        }
    }

    pub(crate) fn status(&self) -> crate::ConsistencyStatus {
        use crate::ConsistencyStatus;
        match &self.decision {
            Decision::Exact(_) | Decision::Singleton(_) => ConsistencyStatus::Consistent,
            Decision::Inconsistent(proof) => ConsistencyStatus::Inconsistent {
                violations: proof.keys.len(),
            },
            Decision::Undecided(_) => ConsistencyStatus::Undecided {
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
        let report = crate::service::ConsistencyReport::of(self.status(), causes);
        Arc::get_mut(&mut self.shared)
            .expect("a new assessment")
            .report = report;
        self
    }

    pub(crate) fn report(&self) -> &crate::service::ConsistencyReport {
        &self.report
    }

    pub(crate) fn named_class(
        &self,
        at: &Snapshot,
        triple: &nrese_rdf::Triple,
        stop: &dyn Fn() -> bool,
    ) -> StoreResult<Option<bool>> {
        self.state
            .as_ref()
            .map_or(Ok(None), |state| state.positive(at, triple, stop))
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
        match self.decision {
            Decision::Exact(_) | Decision::Singleton(_) => return,
            Decision::Inconsistent(_) => status.incomplete(
                "consistency",
                "the asserted data are inconsistent under OWL 2 QL".to_owned(),
            ),
            Decision::Undecided(_) => status.incomplete(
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
        let proof = self.clash()?;
        let key = proof.keys.first().expect("a clash certificate");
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
    decide_kept(
        snapshot,
        binding,
        stop,
        None,
        Arc::new(Budget::unlimited()),
        crate::config::DEFAULT_QL_HUB_DEGREE,
    )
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
        crate::config::DEFAULT_QL_HUB_DEGREE,
    )
}

#[cfg(test)]
fn decide_with_config(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    config: &crate::StoreConfig,
    invalid: Option<Option<TermId>>,
) -> StoreResult<QlAssessment> {
    decide_kept(
        snapshot,
        binding,
        &|| false,
        invalid,
        Arc::new(Budget::unlimited()),
        config.ql_hub_degree,
    )
}

pub(crate) fn decide_kept(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    invalid: Option<Option<TermId>>,
    budget: Arc<Budget>,
    hub_degree: usize,
) -> StoreResult<QlAssessment> {
    #[cfg(test)]
    tests::note_attempt();
    check_stop(stop)?;
    let Some(charge) = BuildCharge::start(snapshot, budget)? else {
        return Ok(QlAssessment::assessment_memory_stop());
    };
    let invalid = match invalid {
        Some(invalid) => invalid,
        None => query::ill_typed(snapshot, stop).ok_or(StoreError::MaterialisationCancelled)?,
    };
    QlAssessment::with_kept_fallback(folded::decide_with_witness(
        snapshot, binding, stop, invalid, charge, hub_degree,
    ))
}

#[cfg(test)]
fn decide_with_evidence(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    evidence: &(impl Evidence + Clone + 'static),
) -> StoreResult<QlAssessment> {
    check_stop(stop)?;
    let invalid = query::ill_typed(snapshot, stop).ok_or(StoreError::MaterialisationCancelled)?;
    let charge = BuildCharge::start(snapshot, Arc::new(Budget::unlimited()))?
        .expect("unlimited kept budget");
    stored::decide_with_witness(
        snapshot,
        binding,
        stop,
        Arc::new(evidence.clone()),
        invalid,
        charge,
        crate::config::DEFAULT_QL_HUB_DEGREE,
    )
}

#[cfg(test)]
mod sequence_tests;
#[cfg(test)]
mod tests;
