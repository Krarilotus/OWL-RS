//! OWL 2 QL admission and consistency over an asserted snapshot.

mod admission;
mod datatype;
mod kernel;
mod witness;

use std::collections::{BTreeMap, BTreeSet};

use nrese_engine::{Snapshot, TermId};
use nrese_exec::Budget;
use nrese_owl::{Axiom, Ontology, Statement, Term, Treatments};
use nrese_rdf::Term as RdfTerm;

use crate::dl::{query, source};
use crate::{StoreError, StoreResult};

use kernel::{ClashKey, KeySupports};
use witness::{Evidence, OwlValues, Premise, ValueRead};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Cause {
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
}

#[derive(Debug, Default)]
pub(crate) struct Omissions {
    pub causes: BTreeSet<Cause>,
    pub constructs: BTreeMap<Cause, BTreeSet<String>>,
    pub values: BTreeMap<Term, BTreeSet<Cause>>,
}

impl Omissions {
    fn note(&mut self, cause: Cause) {
        self.causes.insert(cause);
    }

    fn construct(&mut self, ontology: &Ontology, axiom: &Axiom, cause: Cause) {
        let form = ontology.functional(axiom, &|_| "_".to_owned());
        let name = form.split_once('(').map_or(form.as_str(), |(name, _)| name);
        self.constructs
            .entry(cause)
            .or_default()
            .insert(name.to_owned());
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

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StoreReading {
    UndeclaredProperty(String),
    RepeatedOperand(Statement),
}

#[derive(Debug)]
pub(crate) struct Certificate {
    pub keys: BTreeSet<ClashKey>,
    pub supports: KeySupports,
    pub statements: BTreeSet<Statement>,
    pub value_reads: BTreeSet<ValueRead>,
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
}

fn check_stop(stop: &dyn Fn() -> bool) -> StoreResult<()> {
    if stop() {
        return Err(StoreError::MaterialisationCancelled);
    }
    Ok(())
}

/// Decide from assertions and the evidence bound to this snapshot.
pub(crate) fn decide(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
) -> StoreResult<QlAssessment> {
    decide_with_evidence(snapshot, binding, stop, &OwlValues)
}

fn decide_with_evidence(
    snapshot: &Snapshot,
    binding: Binding<'_>,
    stop: &dyn Fn() -> bool,
    evidence: &dyn Evidence,
) -> StoreResult<QlAssessment> {
    check_stop(stop)?;
    let invalid = query::ill_typed(snapshot, stop).ok_or(StoreError::MaterialisationCancelled)?;
    let ontology = source::read_snapshot(snapshot, binding.budget, &Treatments::default())?;
    let name = |term| match snapshot.decode(TermId::from_raw(term)) {
        Some(RdfTerm::NamedNode(iri)) => iri.into_string(),
        Some(term) => term.to_string(),
        None => unreachable!("the ontology is read in this snapshot's vocabulary"),
    };
    let admission::Reading {
        premises,
        mut omissions,
        basis,
        deferred_assertions,
    } = admission::read(&ontology, &name, stop, evidence)?;
    if let Some(term) = invalid {
        omissions.value_gap(term.raw(), Cause::InvalidLiteral);
    }
    if !binding.unresolved.is_empty() {
        omissions.note(Cause::Unresolved);
    }
    if binding.custom_rules {
        omissions.note(Cause::CustomRules);
    }
    let clauses = premises.iter().flat_map(|p| &p.clauses).collect::<Vec<_>>();
    let compiled = kernel::Compiled::new(&clauses, stop)?;
    let supports = compiled.keys(&clauses, stop)?;
    if !deferred_assertions.is_empty() {
        let background = compiled.clash(&compiled.t0);
        for (class, axioms) in deferred_assertions {
            check_stop(stop)?;
            // Test the class by itself so an unrelated assertion or a schema
            // clash does not supply the consequence.
            let denials = compiled.clash(&compiled.cl([class]));
            let cause = if denials
                .keys()
                .any(|denial| !background.contains_key(denial))
            {
                Cause::OmittedNegative
            } else {
                Cause::OmittedPositive
            };
            omissions.note(cause);
            for axiom in axioms {
                omissions.construct(&ontology, &ontology.axioms[axiom], cause);
            }
        }
    }
    drop(compiled);
    let certificate = if supports.is_empty() {
        None
    } else {
        let eligible = |p: &&Premise| p.sound && (p.local || binding.unresolved.is_empty());
        let proof = premises.iter().filter(eligible).collect::<Vec<_>>();
        let proof_supports = if proof.len() == premises.len() {
            supports.clone()
        } else {
            let clauses = proof.iter().flat_map(|p| &p.clauses).collect::<Vec<_>>();
            kernel::all_keys(&clauses, stop)?
        };
        (!proof_supports.is_empty()).then(|| Certificate {
            keys: proof_supports.keys().cloned().collect(),
            supports: proof_supports,
            statements: proof
                .iter()
                .flat_map(|p| p.support.iter().copied())
                .collect(),
            value_reads: proof
                .iter()
                .flat_map(|p| p.evidence.iter().cloned())
                .collect(),
        })
    };
    check_stop(stop)?;
    let verdict = if certificate.is_some() {
        Verdict::Inconsistent
    } else if supports.is_empty() && omissions.causes.is_empty() {
        Verdict::Consistent
    } else {
        Verdict::Undecided
    };
    Ok(QlAssessment {
        verdict,
        basis: if verdict == Verdict::Consistent {
            basis
        } else {
            BTreeSet::new()
        },
        omissions,
        unresolved: binding.unresolved.clone(),
        keys: supports.keys().cloned().collect(),
        supports,
        certificate,
    })
}

#[cfg(test)]
mod tests;
