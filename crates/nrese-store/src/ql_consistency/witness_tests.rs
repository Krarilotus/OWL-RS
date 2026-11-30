use super::*;

impl DataChecks {
    pub(in crate::ql_consistency) fn read(
        &self,
        reading: &mut Reading,
        facts: Vec<DataAssertion>,
        name: &dyn Fn(Term) -> String,
        stop: &dyn Fn() -> bool,
        evidence: &dyn Evidence,
    ) -> crate::StoreResult<()> {
        let mut sources = BTreeMap::<String, Vec<DataAssertion>>::new();
        for assertion in facts {
            sources
                .entry(assertion.source.clone())
                .or_default()
                .push(assertion);
        }
        for (source, facts) in sources {
            crate::ql_consistency::check_stop(stop)?;
            self.at_source(reading, &source, facts, evidence, name);
        }
        Ok(())
    }
}
