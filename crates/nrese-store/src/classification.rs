//! Classification and realisation of the store's asserted statements (all graphs), on
//! request, by the OWL 2 DL engines ([`crate::dl::classification`]): complete for OWL 2
//! DL within `dl.timeout`, and saying so when a budget or an unsupported construct leaves
//! a result incomplete (what it contains is entailed either way). Where role automata (an
//! irregular role hierarchy, or one their construction can't take) are all they leave out,
//! the EL classifier answers if it is complete for the
//! ontology ([`crate::dl::classification::el_answer`]); stopped, it says so, and the DL
//! engines' answer stands.

use std::time::Instant;

use nrese_engine::{Snapshot, TermId};
use nrese_reasoner::eval::Stop;

use crate::dl::Verdict;
use crate::{StoreResult, StoreService};

/// The class hierarchy of the store's asserted ontology. An inconsistent ontology lists
/// nothing: every class is unsatisfiable then, and "this class can have no instance"
/// describes a consistent ontology only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassificationReport {
    /// `(sub, super)` IRIs, sorted; equivalent classes both ways; `owl:Thing` left out.
    pub subsumptions: Vec<(String, String)>,
    /// Classes that can have no instance.
    pub unsatisfiable: Vec<String>,
    /// Classes equivalent to `owl:Thing`.
    pub equivalent_to_thing: Vec<String>,
    /// Whether the ontology has a model; `Unknown`: what is listed holds either way, where the
    /// claim is sound.
    pub consistency: Verdict,
    /// The engine that classified: `context-core` (the Horn stage took the ontology),
    /// `tableau` (the hypertableau driver) or `el` (the EL classifier, where role automata
    /// are all the DL engines left out: `dl::classification::el_answer`).
    pub engine: &'static str,
    /// Why the hierarchy may lack subsumptions (empty: it is complete).
    pub incomplete: Vec<String>,
    /// Set where a procedure answered past what the DL engines left out (`el`): what they
    /// left out, and what its answer guarantees and what not.
    pub outside: Option<nrese_sparql::Outside>,
    pub claim: crate::Claim,
    pub micros: u64,
}

impl ClassificationReport {
    /// Nothing left out, and the consistency decided.
    pub fn complete(&self) -> bool {
        self.claim.complete
    }
}

/// The named individuals' types under the store's asserted ontology; none for an
/// inconsistent one (as [`ClassificationReport`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealisationReport {
    /// Per named individual (IRI, sorted): every named class it is an instance of.
    pub types: Vec<(String, Vec<String>)>,
    pub consistency: Verdict,
    /// The engine that classified (as [`ClassificationReport::engine`]).
    pub engine: &'static str,
    /// Why types may be missing (empty: complete).
    pub incomplete: Vec<String>,
    pub claim: crate::Claim,
    pub micros: u64,
}

impl RealisationReport {
    /// Nothing left out, and the consistency decided.
    pub fn complete(&self) -> bool {
        self.claim.complete
    }
}

/// An IRI's text; `None` for any other term.
pub(crate) fn iri(snapshot: &Snapshot, id: u64) -> Option<String> {
    match snapshot.decode(TermId::from_raw(id)) {
        Some(nrese_rdf::Term::NamedNode(n)) => Some(n.into_string()),
        _ => None,
    }
}

/// A report's reasons: the engines', and an undecided verdict's own where they list none,
/// so an answer without a verdict never reads as complete in any form.
fn reasons(consistency: &Verdict, mut incomplete: Vec<String>) -> Vec<String> {
    if let Some(why) = consistency.reason()
        && incomplete.is_empty()
    {
        incomplete.push(format!("consistency not decided: {why}"));
    }
    incomplete
}

/// `incomplete`, and an import that isn't loaded, whose axioms may add to a list; but not where
/// the ontology has no model: everything follows from it already.
fn beside_imports(
    snapshot: &Snapshot,
    consistency: &Verdict,
    mut incomplete: Vec<String>,
) -> Vec<String> {
    if *consistency != Verdict::Inconsistent {
        incomplete.extend(crate::dl::query::import_reason(snapshot, None));
    }
    incomplete
}

fn sorted_iris(snapshot: &Snapshot, ids: &[u64]) -> Vec<String> {
    let mut out: Vec<String> = ids.iter().filter_map(|&c| iri(snapshot, c)).collect();
    out.sort();
    out
}

impl StoreService {
    /// `engines`, but unknown beside a literal of no value, which they need not read: one an axiom
    /// holds (`in_an_axiom`, as the reading they had says), and under a certified `owl2-dl` one the
    /// store holds anywhere (`Certificate::ill_typed`).
    pub(crate) fn judged(
        &self,
        at: &Snapshot,
        engines: Verdict,
        in_an_axiom: bool,
        stop: Stop<'_>,
    ) -> Verdict {
        if engines != Verdict::Consistent {
            return engines;
        }
        if in_an_axiom {
            return Verdict::Unknown(crate::dl::gate::ILL_TYPED.to_owned());
        }
        match crate::service::Certificate::of(at) {
            None => engines,
            Some(_) => {
                crate::dl::gate::consistent_beside(crate::dl::bounds::ill_typed(self, at, stop))
            }
        }
    }

    /// Classifies the asserted statements of every graph under OWL 2 DL; for a scope that
    /// reads every graph.
    pub fn classify(&self, scope: &crate::ReadScope) -> StoreResult<ClassificationReport> {
        self.classify_until(scope, nrese_reasoner::eval::NEVER)
    }

    /// [`Self::classify`], given up when `stop` fires while it waits for another request's
    /// computation of this revision: then
    /// [`ClassificationCancelled`](crate::StoreError::ClassificationCancelled); that
    /// computation runs to its end. One it runs itself stops at `stop` and answers
    /// incomplete, saying why. The EL route stops at `stop`, `dl.timeout` or the memory
    /// watch.
    pub fn classify_until(
        &self,
        scope: &crate::ReadScope,
        stop: nrese_reasoner::eval::Stop<'_>,
    ) -> StoreResult<ClassificationReport> {
        scope.require_all("classification")?;
        let started = Instant::now();
        let snapshot = self.engine().snapshot();
        use crate::dl::classification::{self as dl, ElRoute};
        // An EL answer kept for this revision: neither engine runs again.
        let answer = match dl::kept_el(self, &snapshot) {
            Some(el) => Ok(el),
            None => {
                let taxonomy = dl::taxonomy(self, &snapshot, stop)
                    .ok_or(crate::StoreError::ClassificationCancelled)?;
                match dl::el_answer(self, &snapshot, &taxonomy, started, stop) {
                    Some(ElRoute::Answered(el)) => Ok(el),
                    None => Err((taxonomy, None)),
                    Some(ElRoute::Cancelled) => {
                        let why = "the EL classifier was stopped".to_owned();
                        Err((taxonomy, Some(why)))
                    }
                    Some(ElRoute::Stopped(memory)) => {
                        let why = memory
                            .map_or_else(|| "`dl.timeout` passed".to_owned(), |e| e.to_string());
                        Err((taxonomy, Some(format!("the EL classifier stopped: {why}"))))
                    }
                }
            }
        };
        let ((pairs, unsatisfiable, top), consistency, engine, incomplete) = match &answer {
            Ok(el) => {
                let c = &el.classification;
                let lists = (&c.subsumptions[..], &c.unsatisfiable[..], &c.top[..]);
                (
                    lists,
                    &el.consistency,
                    "el",
                    el.unproven.iter().cloned().collect(),
                )
            }
            Err((taxonomy, stopped)) => {
                let c = &taxonomy.classification;
                let lists = (&c.subsumptions[..], &c.unsatisfiable[..], &c.top[..]);
                let mut why = taxonomy.incomplete.clone();
                why.extend(stopped.clone());
                (lists, &c.consistency, taxonomy.profile.path, why)
            }
        };
        let in_an_axiom = (answer.as_ref().err()).is_some_and(|(t, _)| t.left_out.ill_typed);
        let consistency = &self.judged(&snapshot, consistency.clone(), in_an_axiom, stop);
        let listed = *consistency != Verdict::Inconsistent;
        let mut subsumptions: Vec<(String, String)> = pairs
            .iter()
            .filter(|_| listed)
            .filter_map(|&(a, b)| Some((iri(&snapshot, a)?, iri(&snapshot, b)?)))
            .collect();
        subsumptions.sort();
        let list = |ids: &[u64]| match listed {
            true => sorted_iris(&snapshot, ids),
            false => Vec::new(),
        };
        let joined = (answer.as_ref().err()).and_then(|(t, _)| t.left_out.joined_kinds.clone());
        let consistency = &joined.clone().map_or(consistency.clone(), Verdict::Unknown);
        let incomplete = beside_imports(&snapshot, consistency, reasons(consistency, incomplete));
        let outside = answer.as_ref().ok().map(|el| el.outside.clone());
        let claim = self.assess(
            crate::dl::query::Revision::Committed(&snapshot),
            crate::service::Evidence::Classification {
                incomplete: &incomplete,
                verdict: consistency.clone(),
                outside: outside.clone(),
                joined_kinds: joined,
            },
        );
        Ok(ClassificationReport {
            subsumptions,
            unsatisfiable: list(unsatisfiable),
            equivalent_to_thing: list(top),
            consistency: consistency.clone(),
            engine,
            incomplete,
            outside,
            claim,
            micros: started.elapsed().as_micros() as u64,
        })
    }

    /// Realises the asserted statements of every graph under OWL 2 DL: each named
    /// individual's types; for a scope that reads every graph.
    pub fn realise(&self, scope: &crate::ReadScope) -> StoreResult<RealisationReport> {
        self.realise_until(scope, nrese_reasoner::eval::NEVER)
    }

    /// [`Self::realise`], given up as [`Self::classify_until`] is.
    pub fn realise_until(
        &self,
        scope: &crate::ReadScope,
        stop: nrese_reasoner::eval::Stop<'_>,
    ) -> StoreResult<RealisationReport> {
        scope.require_all("realisation")?;
        let started = Instant::now();
        let snapshot = self.engine().snapshot();
        let r = crate::dl::classification::realisation(self, &snapshot, stop)
            .ok_or(crate::StoreError::ClassificationCancelled)?;
        let engines = r.taxonomy.classification.consistency.clone();
        let in_an_axiom = r.taxonomy.left_out.ill_typed;
        let consistency = self.judged(&snapshot, engines, in_an_axiom, stop);
        let mut types: Vec<(String, Vec<String>)> = r
            .individuals
            .iter()
            .zip(&r.types)
            .filter(|_| consistency != Verdict::Inconsistent)
            .filter_map(|(&a, classes)| Some((iri(&snapshot, a)?, sorted_iris(&snapshot, classes))))
            .collect();
        types.sort();
        let mut incomplete = r.taxonomy.incomplete.clone();
        incomplete.extend(r.incomplete.iter().cloned());
        let joined = r.taxonomy.left_out.joined_kinds.clone();
        let consistency = joined.clone().map_or(consistency, Verdict::Unknown);
        let incomplete = beside_imports(&snapshot, &consistency, reasons(&consistency, incomplete));
        let claim = self.assess(
            crate::dl::query::Revision::Committed(&snapshot),
            crate::service::Evidence::Classification {
                incomplete: &incomplete,
                verdict: consistency.clone(),
                outside: None,
                joined_kinds: joined,
            },
        );
        Ok(RealisationReport {
            types,
            incomplete,
            consistency,
            claim,
            engine: r.taxonomy.profile.path,
            micros: started.elapsed().as_micros() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report's reasons are never empty while its verdict is undecided: the verdict's
    /// own reason stands in where the engines listed none (N4 design, G4-1: every form
    /// carries the verdict or its absence).
    #[test]
    fn an_undecided_verdict_always_carries_a_reason() {
        let budget = Verdict::Unknown("gave up: the node budget".to_owned());
        assert_eq!(
            reasons(&budget, Vec::new()),
            ["consistency not decided: gave up: the node budget"]
        );
        let listed = vec!["consistency not decided (unsupported): x".to_owned()];
        assert_eq!(reasons(&budget, listed.clone()), listed);
        for decided in [Verdict::Consistent, Verdict::Inconsistent] {
            assert!(reasons(&decided, Vec::new()).is_empty());
        }
    }
}
