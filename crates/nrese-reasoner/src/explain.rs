//! Why an inferred fact holds: a derivation of it from asserted facts, step by step, each
//! step naming the rule and the premises it used (G3 of the gap plan; GraphDB's and
//! Stardog's "explain inference").
//!
//! The rules are grounded on the materialised state ([`super::delta::program`]), and the
//! one-step derivations of the fact are collected backwards ([`GroundProgram::named_derivations`]),
//! then those of their inferred premises, up to a budget. A forward pass then proves facts
//! from the asserted ones: a fact is proved by the first derivation whose premises are all
//! proved, so the proof is well-founded (no fact is its own premise) however cyclic the
//! derivations are. The fact's explanation is the proof of it, shared premises once.

use hashbrown::HashMap;

use nrese_owl::ProofGraph;

use super::delta::{Base, Rules, TableSource};
use super::eval::{
    GroundProgram, Grounding, NEVER, Poller, Probe, Seg, Stop, Stopped, Visit, Visits,
};
use super::ir::Triple;

/// One step of an [`Explanation`]: a fact, how it holds, and its premises (indexes of
/// steps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub fact: Triple,
    /// The rule that derives it; `None` for an asserted fact, `Some("axiom")` for a fact
    /// of the ruleset or a rule instance without a body.
    pub rule: Option<String>,
    pub premises: Vec<usize>,
}

/// A derivation of a fact from asserted facts: [`Step`]s, the fact first, each premise
/// after the steps that use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    pub steps: Vec<Step>,
}

/// The fact holds, and the search for its derivation reached one of its limits (`budget`
/// facts examined, or `branches` ordinary derivations kept of one fact, beside any axiom
/// candidate) without finding one: the fact may still have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exhausted {
    /// The facts the search examined at most.
    pub budget: usize,
    /// Which facts count: a derivation's search leaves the asserted ones out, a proof
    /// graph's doesn't.
    pub counted: &'static str,
    /// The ordinary derivations it kept of each at most.
    pub branches: usize,
}

impl std::fmt::Display for Exhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the search found no derivation within its limits: {} {} \
             examined, up to {} ordinary derivations kept of each, plus any axiom \
             candidate",
            self.budget, self.counted, self.branches
        )
    }
}

/// Ordinary derivations collected per fact (an axiom candidate comes beside them).
const BRANCHES: usize = 16;

/// The derivation of `fact` over the materialised state `base` under `rules`: `None` if
/// `fact` doesn't hold there; inferred facts examined at most `budget`, past which
/// [`Exhausted`] if none was found.
pub fn explain<B: Base + ?Sized>(
    base: &B,
    rules: Rules<'_>,
    fact: Triple,
    budget: usize,
) -> Option<Result<Explanation, Exhausted>> {
    explain_until(base, rules, fact, budget, NEVER)
}

pub(crate) fn explain_until<B: Base + ?Sized>(
    base: &B,
    rules: Rules<'_>,
    fact: Triple,
    budget: usize,
    stop: Stop<'_>,
) -> Option<Result<Explanation, Exhausted>> {
    let poll = Poller::new(stop)?;
    // Before grounding: an absent fact costs no program.
    if !base.contains(fact, &poll).ok()? {
        return None;
    }
    let program = super::delta::program_until(base, rules, stop).ok()?;
    explain_with_until(base, &program, fact, budget, &poll)
}

/// [`explain`] with the ground program of `base` given: `None` if `fact` doesn't hold.
pub fn explain_with<B: Base + ?Sized>(
    base: &B,
    program: &GroundProgram,
    fact: Triple,
    budget: usize,
) -> Option<Result<Explanation, Exhausted>> {
    explain_with_until(base, program, fact, budget, &Poller::never())
}

pub(crate) fn explain_with_until<B: Base + ?Sized>(
    base: &B,
    program: &GroundProgram,
    fact: Triple,
    budget: usize,
    poll: &Poller<'_>,
) -> Option<Result<Explanation, Exhausted>> {
    // Exhausted is for a fact that holds.
    if !base.contains(fact, poll).ok()? {
        return None;
    }
    let source = TableSource {
        source: &Whole(base),
        table: program.table.as_deref(),
    };
    // Backwards: the derivations of every inferred fact reachable from `fact`.
    let mut derivations: HashMap<Triple, Vec<(String, Vec<Triple>)>> = HashMap::new();
    let mut queue = vec![fact];
    let mut cut = false;
    while let Some(next) = queue.pop() {
        if derivations.contains_key(&next) || base.is_asserted(next, poll).ok()? {
            continue;
        }
        if derivations.len() >= budget {
            cut = true;
            break;
        }
        let mut found = program
            .named_derivations(&source, next, BRANCHES, poll)
            .ok()?;
        cut |= found.len() >= BRANCHES;
        if program.bodiless.contains(&next) {
            found.insert(
                0,
                ("axiom".to_owned(), program.bodiless_premises(next).to_vec()),
            );
        }
        for (_, body) in &found {
            queue.extend(body.iter().copied().filter(|premise| *premise != next));
        }
        derivations.insert(next, found);
    }
    // Forwards, in rounds: a fact is proved in the first round where a derivation of it
    // has every premise proved in an earlier one, so its proof is as shallow as can be;
    // of the derivations usable then, the smallest proof wins (then the rule's name and
    // the premises), so the explanation is the same on every run.
    let mut proved: HashMap<Triple, Proved> = HashMap::new();
    let size = |fact: Triple, proved: &HashMap<Triple, Proved>| -> Option<usize> {
        match proved.get(&fact) {
            Some(entry) => Some(entry.size),
            None => base.is_asserted(fact, poll).ok()?.then_some(1),
        }
    };
    let mut pending: Vec<Triple> = derivations.keys().copied().collect();
    pending.sort_unstable();
    while !proved.contains_key(&fact) {
        let mut round: Vec<(Triple, Proved)> = Vec::new();
        for &next in &pending {
            if poll.tick() {
                return None;
            }
            let best = derivations[&next]
                .iter()
                .filter_map(|(rule, body)| {
                    let sizes = body
                        .iter()
                        .map(|&premise| match premise == next {
                            true => None,
                            false => size(premise, &proved),
                        })
                        .collect::<Option<Vec<usize>>>()?;
                    // Saturating: a premise used twice counts twice, so on a proof DAG
                    // with shared premises the size grows like Fibonacci and can pass
                    // usize (the review of 3 October 2026, C7). Saturated sizes still
                    // compare deterministically: then the rule and premises decide.
                    let total = sizes
                        .iter()
                        .fold(1usize, |sum, size| sum.saturating_add(*size));
                    Some((total, rule, body))
                })
                .min();
            if let Some((size, rule, body)) = best {
                let derivation = Some((rule.clone(), body.clone()));
                round.push((next, Proved { size, derivation }));
            }
        }
        if round.is_empty() {
            break;
        }
        pending.retain(|next| !round.iter().any(|(fact, _)| fact == next));
        proved.extend(round);
    }
    if poll.stopped() {
        return None;
    }
    if !proved.contains_key(&fact) && !base.is_asserted(fact, poll).ok()? {
        return cut.then_some(Err(Exhausted {
            budget,
            counted: "inferred statements",
            branches: BRANCHES,
        }));
    }
    // The proof of `fact`, each fact once.
    let mut steps: Vec<Step> = Vec::new();
    let mut index: HashMap<Triple, usize> = HashMap::new();
    fn add(
        fact: Triple,
        proved: &HashMap<Triple, Proved>,
        steps: &mut Vec<Step>,
        index: &mut HashMap<Triple, usize>,
    ) -> usize {
        if let Some(&at) = index.get(&fact) {
            return at;
        }
        let at = steps.len();
        index.insert(fact, at);
        steps.push(Step {
            fact,
            rule: None,
            premises: Vec::new(),
        });
        if let Some(Proved {
            derivation: Some((rule, body)),
            ..
        }) = proved.get(&fact)
        {
            let mut public = Vec::new();
            let mut pending = body.clone();
            pending.reverse();
            while let Some(premise) = pending.pop() {
                if crate::lists::internal(premise[1]) {
                    if let Some((_, body)) = proved[&premise].derivation.as_ref() {
                        pending.extend(body.iter().rev().copied());
                    }
                } else {
                    let at = add(premise, proved, steps, index);
                    if !public.contains(&at) {
                        public.push(at);
                    }
                }
            }
            steps[at].rule = Some(rule.clone());
            steps[at].premises = public;
        }
        at
    }
    add(fact, &proved, &mut steps, &mut index);
    Some(Ok(Explanation { steps }))
}

/// One-step derivations collected per fact for a proof graph: enough for every
/// justification of ordinary ontologies; past it the graph says it isn't complete.
pub(crate) const DERIVATIONS: usize = 256;

/// The derivation hypergraph of `fact` over the materialised state `base` (the proof IR of
/// docs/design/owl2-dl.md §10): every one-step derivation of every fact reachable
/// backwards from `fact`, with every set of schema facts each rule was grounded on. The
/// axioms are the asserted facts (and the ruleset's): an asserted fact is an inference of
/// its own (`asserted`) besides its derivations, so a justification may avoid it.
/// Justifications, cores, unions and proofs are computed on it ([`nrese_owl::proof`]).
/// `None` if `fact` doesn't hold; at most `budget` facts examined, past which the graph
/// is marked incomplete, as it is by a list whose walks aren't all compiled
/// (`Predicates::narrowed`).
pub(crate) fn proof_graph<B: Base + ?Sized>(
    base: &B,
    program: &GroundProgram,
    fact: Triple,
    budget: usize,
    poll: &Poller<'_>,
) -> Option<ProofGraph<Triple, Triple>> {
    if !base.contains(fact, poll).ok()? {
        return None;
    }
    let source = TableSource {
        source: &Whole(base),
        table: program.table.as_deref(),
    };
    let mut graph = ProofGraph::new(fact);
    let mut seen: hashbrown::HashSet<Triple> = hashbrown::HashSet::new();
    let mut queue = vec![fact];
    while let Some(next) = queue.pop() {
        if !seen.insert(next) {
            continue;
        }
        if seen.len() > budget {
            graph.complete = false;
            break;
        }
        if base.is_asserted(next, poll).ok()? {
            graph.add("asserted", &[], &[next], next);
        }
        let mut found = program
            .named_derivations_with(&source, next, DERIVATIONS, poll, true)
            .ok()?;
        if found.len() >= DERIVATIONS {
            graph.complete = false;
        }
        if program.bodiless.contains(&next) {
            program
                .for_each_alternative(Grounding::Bodiless(next), poll, |premises, _| {
                    found.push(("axiom".to_owned(), premises.to_vec()));
                    Ok(std::ops::ControlFlow::<()>::Continue(()))
                })
                .ok()?;
        }
        for (rule, body) in found {
            let narrowed = |premise| program.list_predicates.narrowed.contains(premise);
            graph.complete &= !body.iter().any(narrowed);
            // Facts of the ruleset hold without premises: axioms as well.
            graph.add(rule, &body, &[], next);
            queue.extend(body.iter().copied().filter(|premise| *premise != next));
        }
    }
    Some(graph)
}

/// Whether `inference` is a valid step over `base`: an asserted fact taken as itself, or
/// an instance of its rule whose body (and schema facts) is exactly its premises,
/// re-derived from the rules (the proof checker's check of a step).
pub(crate) fn valid_step<B: Base + ?Sized>(
    base: &B,
    program: &GroundProgram,
    inference: &nrese_owl::Inference<Triple, Triple>,
    poll: &Poller<'_>,
) -> bool {
    if inference.rule == "asserted" {
        return inference.premises.is_empty()
            && inference.axioms == [inference.conclusion]
            && base.is_asserted(inference.conclusion, poll) == Ok(true);
    }
    let same = |body: &[Triple]| {
        let mut body = body.to_vec();
        body.sort_unstable();
        body.dedup();
        body.retain(|premise| *premise != inference.conclusion);
        body == inference.premises
    };
    if inference.rule == "axiom" {
        return program.bodiless.contains(&inference.conclusion)
            && program.for_each_alternative(
                Grounding::Bodiless(inference.conclusion),
                poll,
                |premises, _| {
                    Ok(if same(premises) {
                        std::ops::ControlFlow::Break(())
                    } else {
                        std::ops::ControlFlow::Continue(())
                    })
                },
            ) == Ok(Some(()));
    }
    program
        .named_derivations_with(
            &TableSource {
                source: &Whole(base),
                table: program.table.as_deref(),
            },
            inference.conclusion,
            usize::MAX,
            poll,
            true,
        )
        .is_ok_and(|bodies| {
            bodies
                .iter()
                .any(|(rule, body)| *rule == inference.rule && same(body))
        })
}

/// A fact proved: the size of its proof (steps, shared ones counted per use) and how.
struct Proved {
    size: usize,
    derivation: Option<(String, Vec<Triple>)>,
}

/// A [`Base`] as a [`Source`] whose every fact is old; reads count on the base's.
pub(crate) struct Whole<'a, B: ?Sized>(pub(crate) &'a B);

impl<B: Base + ?Sized> Visits for Whole<'_, B> {
    fn visit(&self, pattern: [Option<u64>; 3], seg: Seg, visit: &mut Visit<'_, '_>) {
        if seg.plain() != Seg::Delta {
            // The base's scan counts each position it visits on this visit's poller; stopped,
            // the read around this visit answers `Stopped` (the poller is latched).
            let scanned = self
                .0
                .scan(pattern, visit.poller(), &mut |fact| visit.counted(fact));
            debug_assert!(scanned.is_ok() || visit.stopped());
        }
    }

    fn size(
        &self,
        pattern: [Option<u64>; 3],
        seg: Seg,
        probe: Probe<'_, '_>,
    ) -> Result<usize, Stopped> {
        match seg.plain() {
            Seg::Delta => Ok(0),
            _ => self.0.estimate(pattern, probe.poller()),
        }
    }

    fn holds(&self, fact: Triple, probe: Probe<'_, '_>) -> Result<bool, Stopped> {
        self.0.contains(fact, probe.poller())
    }
}

#[cfg(test)]
mod tests {
    use super::super::delta::MemoryBase;
    use super::super::ir::{Atom, Head, Rule, Term};
    use super::*;

    #[test]
    fn a_proof_dag_with_shared_premises_does_not_overflow_its_size() {
        // Fact i follows from facts i - 1 and i - 2: 101 facts, but counting repeated
        // uses the proof of the last is Fibonacci(100) steps large.
        let facts: Vec<Triple> = (0u64..=100).map(|i| [i, 7, 8]).collect();
        let base = MemoryBase::new(&facts[..2], &facts[2..]);
        let mut program = GroundProgram::default();
        let atom = |fact: Triple| Atom(fact.map(Term::Const));
        for i in 2..=100 {
            program.add(Rule {
                name: format!("shared_{i}"),
                body: vec![atom(facts[i - 1]), atom(facts[i - 2])],
                guards: vec![],
                head: Head::Facts(vec![atom(facts[i])]),
                source: None,
            });
        }
        let explanation = explain_with(&base, &program, facts[100], 200)
            .expect("derivable")
            .expect("within the budget");
        assert_eq!(
            explanation.steps.len(),
            101,
            "one step per fact, the asserted leaves too"
        );
    }

    /// [`Exhausted`] is for a fact that holds: an absent one is `None` through the
    /// pre-grounded entry too, whatever the budget.
    #[test]
    fn an_absent_fact_is_not_explained_at_any_budget() {
        let base = MemoryBase::new(&[], &[]);
        for budget in [0, 1] {
            let found = explain_with(&base, &GroundProgram::default(), [1, 2, 3], budget);
            assert_eq!(found, None, "budget {budget}");
        }
    }
}
