//! The whole-store assessment from raw asserted quads.

use super::*;

pub(super) fn decide_with_witness(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    evidence: Arc<dyn Evidence>,
    invalid: Option<TermId>,
    mut charge: BuildCharge,
    hub_degree: usize,
) -> StoreResult<QlAssessment> {
    #[cfg(test)]
    tests::note_build();
    check_stop(stop)?;
    let (ontology, statements) =
        source::read_ql_premise(snapshot, binding.budget, &Treatments::default(), stop)?;
    let decode = |id| snapshot.decode(id);
    let name = |term| match decode(TermId::from_raw(term)) {
        Some(RdfTerm::NamedNode(iri)) => iri.into_string(),
        Some(term) => term.to_string(),
        None => unreachable!("the ontology is read in this snapshot's vocabulary"),
    };
    let admit = admission::Admit {
        scratch: binding.budget,
        room: None,
    };
    let (mut reading, selected) =
        admission::read(&ontology, &name, stop, evidence.as_ref(), admit)?;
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
    let result = maintenance::State::compile(
        snapshot,
        guard,
        reading,
        binding.unresolved,
        Arc::clone(&evidence),
        &mut charge,
        None,
        stop,
        hub_degree,
        admit,
    );
    drop(charge);
    QlAssessment::with_kept_fallback(result.and_then(|(state, keys, certificate)| {
        state.assessment(
            keys,
            certificate,
            invalid,
            binding.unresolved.clone(),
            stop,
            |state, omissions| {
                let check = singleton::check(
                    &selected,
                    snapshot,
                    omissions,
                    evidence,
                    state.kept_budget(),
                    stop,
                )?;
                match check {
                    Ok(model) => {
                        let bound = model.model(snapshot.asserted_identity(), omissions);
                        state.model = Some(model);
                        Ok(bound)
                    }
                    Err(decline) => {
                        state.decline = Some(decline);
                        Ok(Err(decline))
                    }
                }
            },
        )
    }))
}

/// The whole-store reference starts from the original asserted quads.
#[cfg(test)]
pub(super) fn reference(
    at: &Snapshot,
    binding: Binding<'_>,
    config: &crate::StoreConfig,
    invalid: Option<Option<TermId>>,
) -> StoreResult<QlAssessment> {
    let stop = &|| false;
    let invalid = match invalid {
        Some(invalid) => invalid,
        None => query::ill_typed(at, stop).ok_or(StoreError::MaterialisationCancelled)?,
    };
    let charge =
        BuildCharge::start(at, Arc::new(Budget::unlimited()))?.expect("unlimited kept budget");
    decide_with_witness(
        at,
        binding,
        stop,
        Arc::new(OwlValues),
        invalid,
        charge,
        config.ql_hub_degree,
    )
}

impl QlAssessment {
    pub(super) fn assert_reference(&self, expected: &Self, at: &Snapshot) {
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

    pub(super) fn assert_questions(
        &self,
        expected: &Self,
        at: &Snapshot,
        questions: &[nrese_rdf::Triple],
    ) {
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
}

pub(super) fn decide_with_evidence(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    evidence: &(impl Evidence + Clone + 'static),
) -> StoreResult<QlAssessment> {
    check_stop(stop)?;
    let invalid = query::ill_typed(snapshot, stop).ok_or(StoreError::MaterialisationCancelled)?;
    let charge = BuildCharge::start(snapshot, Arc::new(Budget::unlimited()))?
        .expect("unlimited kept budget");
    decide_with_witness(
        snapshot,
        binding,
        stop,
        Arc::new(evidence.clone()),
        invalid,
        charge,
        crate::config::DEFAULT_QL_HUB_DEGREE,
    )
}
