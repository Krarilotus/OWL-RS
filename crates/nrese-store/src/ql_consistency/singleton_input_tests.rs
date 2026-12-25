use super::*;

impl Checked {
    pub(in crate::ql_consistency) fn assert_rows(&self, fresh: &Self) {
        let actual = self.rows.iter().map(|(p, row)| (p, &row.supports));
        let expected = fresh.rows.iter().map(|(p, row)| (p, &row.supports));
        assert!(actual.eq(expected), "singleton value and lexical supports");
        assert_eq!(self.plan.recipe, fresh.plan.recipe, "singleton recipe");
        assert_eq!(self.plan.bounds, fresh.plan.bounds, "singleton bounds");
        assert_eq!(
            self.plan.witnesses, fresh.plan.witnesses,
            "singleton witnesses"
        );
        assert_eq!(self.failures, fresh.failures, "singleton range failures");
        assert_eq!(
            self.exceeded_bounds, fresh.exceeded_bounds,
            "singleton bound failures"
        );
        assert_eq!(
            self.missing_identity, fresh.missing_identity,
            "singleton identity gaps"
        );
        assert_eq!(
            self.difference_supports, fresh.difference_supports,
            "singleton differences"
        );
    }

    pub(in crate::ql_consistency) fn bounded_values(&self, property: Term) -> BTreeSet<Value> {
        self.rows
            .get(&property)
            .into_iter()
            .flat_map(|row| row.supports.keys().cloned())
            .collect()
    }
}

pub(in crate::ql_consistency) fn check(
    selected: &crate::ql_consistency::admission::Selected<'_>,
    snapshot: &Snapshot,
    omissions: &Omissions,
    evidence: Arc<dyn Evidence>,
    budget: &Arc<Budget>,
    stop: &dyn Fn() -> bool,
) -> StoreResult<Result<Checked, Decline>> {
    if !eligible(omissions) {
        return Ok(Err(Decline::Ineligible));
    }
    let draft = match prepare(selected, snapshot, evidence.as_ref(), stop) {
        Ok(draft) => draft,
        Err(decline) => {
            check_stop(stop)?;
            return Ok(Err(decline));
        }
    };
    retain(draft, evidence, budget, stop).map(Ok)
}

fn prepare(
    selected: &crate::ql_consistency::admission::Selected<'_>,
    snapshot: &Snapshot,
    evidence: &dyn Evidence,
    stop: &dyn Fn() -> bool,
) -> Result<Draft, Decline> {
    let ontology = selected.ontology;
    let mut reduction = Reduction::new(ontology, snapshot, evidence, stop)?;
    for fact in &selected.data {
        if stop() {
            return Err(Decline::Assertion);
        }
        let Axiom::DataPropertyAssertion(property, _, term) = ontology.axioms[fact.axiom] else {
            unreachable!("admission selects the data assertions");
        };
        reduction.assertion(
            property,
            term,
            fact.value.as_ref(),
            ontology.sources[fact.axiom].len(),
            evidence,
        )?;
    }
    reduction.finish(ontology, snapshot)
}
