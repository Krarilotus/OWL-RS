//! Exact query tests over one compiled program. A fresh selector implies each probe's
//! assumption; only that selector is asserted by Prepared::probe. Unselected selectors
//! may be empty, so their definitions are a conservative extension of the premise.
//! Search state is created by the existing probe engine and is never shared.

use nrese_dl::limits::{Deadline, Limit};
use nrese_dl::tableau::{self, At, Prepared, Probe, Want};
use nrese_exec::Stop;
use nrese_owl::{Axiom, ClassExpr, EntityKind, ExprId, ObjProp, Ontology, Poll};

use super::{Budget, Entailed, consistency, intern};

#[cfg(test)]
type Hook = std::cell::Cell<Option<Box<dyn FnOnce()>>>;

#[cfg(test)]
thread_local! {
    static COMPILATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Run by [`Batch::check`] once the probe's time is read, just before it starts.
    static BEFORE_PROBE: Hook = const { std::cell::Cell::new(None) };
    /// Run by [`Batch::check`] just after the probe ends.
    static AFTER_PROBE: Hook = const { std::cell::Cell::new(None) };
}

#[derive(Clone)]
pub(crate) enum Test {
    Axiom(Axiom),
    Nonempty(ExprId),
}

/// Immutable compiled inputs for one bounded batch. Unreduced forms use the established
/// context/tableau consistency route; no new exact-test engine or speculative trail.
pub(crate) struct Batch {
    prepared: Option<Prepared>,
    probes: Vec<Option<(u32, At)>>,
    left_out: Option<String>,
    /// The compiled program, reserved from the request's envelope while the batch lives.
    _scratch: nrese_dl::memory::Scratch,
    /// The compile was refused (the envelope had no room) or stopped: every test is
    /// unknown, for that reason.
    stopped: Option<Stop>,
}

impl Batch {
    /// Normalises/compiles at most once, regardless of the number of eligible tests, polled
    /// by the task's `stop`. The caller already owns its local expression interner; the
    /// premise isn't cloned. What compiling holds is reserved from `memory` as each stage's
    /// output exists; the program stays reserved while the batch lives.
    pub(crate) fn new(
        ontology: &mut Ontology,
        tests: &[Test],
        memory: Option<&nrese_exec::Envelope>,
        stop: &dyn Fn() -> bool,
    ) -> Self {
        let mut scratch = nrese_dl::memory::Scratch::new(memory);
        if tests.is_empty() {
            return Self {
                prepared: None,
                probes: Vec::new(),
                left_out: None,
                _scratch: scratch,
                stopped: None,
            };
        }
        let base = ontology.axioms.len();
        let sources = ontology.sources.len();
        // The probes' inputs and the compile on one poll of the task's stop, a unit an
        // expression, axiom and test ([`nrese_exec::POLL_UNITS`]'s rule).
        let built = (|| -> Result<_, Stop> {
            let mut poll = Poll::new(stop)?;
            // Before the compile, so a stop in it holds no program; the probes' axioms add
            // no diagnostic.
            let left_out = consistency::left_out_within(ontology, &mut poll)?;
            let mut names = std::collections::HashSet::new();
            let (count, chunk) = (ontology.classes.len() as u32, nrese_exec::POLL_UNITS);
            for start in (0..count).step_by(chunk as usize) {
                let end = start.saturating_add(chunk).min(count);
                poll.tick((end - start) as usize)?;
                for i in start..end {
                    if let ClassExpr::Class(c) = ontology.classes.get(i) {
                        names.insert(*c);
                    }
                }
            }
            // A disjoint union's class is among the expressions above.
            let mut keyed = false;
            for axiom in &ontology.axioms {
                poll.tick(1)?;
                match axiom {
                    Axiom::Declaration(EntityKind::Class, c) => {
                        names.insert(*c);
                    }
                    Axiom::HasKey(..) => keyed = true,
                    _ => {}
                }
            }
            // A key holds for named individuals only (Direct Semantics §2.3.5), and the
            // compiled program names those of the premise. An individual only the question
            // names is named too (§2.5): its test goes to the scalar reduction, which adds it.
            let named = match keyed {
                true => Some(ontology.named_individuals_within(&|_| true, &mut poll)?),
                false => None,
            };
            let mut classes = Vec::new();
            let mut individuals = Vec::new();
            let mut next = u64::MAX;
            let mut probe = |test: &Test| {
                if let (Some(named), Test::Axiom(axiom)) = (&named, test)
                    && super::individuals(axiom)
                        .iter()
                        .any(|t| named.binary_search(t).is_err())
                {
                    return None;
                }
                let (expr, individual) = assumption(ontology, test)?;
                while names.contains(&next) {
                    next -= 1;
                }
                let name = next;
                names.insert(name);
                next -= 1;
                let class = intern(ontology, ClassExpr::Class(name));
                ontology.axioms.push(Axiom::SubClassOf(class, expr));
                ontology.sources.push(Vec::new());
                let index = classes.len() as u32;
                classes.push(name);
                let at = match individual {
                    Some(a) => {
                        let index = individuals.len() as u32;
                        individuals.push(a);
                        At::Individual(index)
                    }
                    None => At::Fresh,
                };
                Some((index, at))
            };
            let mut probes = Vec::with_capacity(tests.len());
            for test in tests {
                poll.tick(1)?;
                probes.push(probe(test));
            }
            let prepared = match classes.is_empty() {
                true => None,
                false => Some(compile(
                    ontology,
                    &classes,
                    &individuals,
                    &mut scratch,
                    &mut poll,
                )?),
            };
            Ok((probes, prepared, left_out))
        })();
        ontology.axioms.truncate(base);
        ontology.sources.truncate(sources);
        // Stopped, every test is unknown (`stopped`), and none reads what was left out.
        let (probes, prepared, left_out, stopped) = match built {
            Ok((probes, prepared, left_out)) => (probes, prepared, left_out, None),
            Err(stop) => (vec![None; tests.len()], None, None, Some(stop)),
        };
        Self {
            prepared,
            probes,
            left_out,
            _scratch: scratch,
            stopped,
        }
    }

    /// Decides `tests[index]` of [`Self::new`] over its premise `ontology` before `deadline`:
    /// by the compiled probe, which stops at it, or by the scalar reduction where the test
    /// has no probe form or the probe can't express it, in what is left of it when it
    /// starts. A verdict found past it is none.
    pub(crate) fn check(
        &self,
        index: usize,
        test: &Test,
        ontology: &Ontology,
        fresh: &[u64],
        budget: &Budget,
        deadline: Deadline,
    ) -> Entailed {
        match self.decide(index, test, ontology, fresh, budget, deadline) {
            Entailed::Yes | Entailed::No if deadline.passed() => {
                Entailed::Unknown(Limit::Time.reached("the deadline passed"))
            }
            answer => answer,
        }
    }

    /// [`Self::check`] before its check of the deadline.
    fn decide(
        &self,
        index: usize,
        test: &Test,
        ontology: &Ontology,
        fresh: &[u64],
        budget: &Budget,
        deadline: Deadline,
    ) -> Entailed {
        let scalar = || match test {
            Test::Axiom(axiom) => super::entails_within(ontology, axiom, fresh, budget, deadline),
            Test::Nonempty(class) => super::nonempty_within(ontology, *class, budget, deadline),
        };
        if let Some(Stop::Memory(_)) = self.stopped {
            return Entailed::Unknown(nrese_dl::memory::EXHAUSTED.to_owned());
        }
        let remaining = &budget.remaining(deadline);
        if remaining
            .cancel
            .as_ref()
            .is_some_and(tableau::Cancel::is_cancelled)
        {
            return Entailed::Unknown("cancelled".to_owned());
        }
        // A stopped compile is the task's stop, never a form the probe lacks.
        if remaining.spent() || self.stopped.is_some() {
            return Entailed::Unknown(Limit::Time.reached("the deadline passed"));
        }
        let (Some(prepared), Some((class, at))) = (&self.prepared, self.probes[index]) else {
            return scalar();
        };
        let budget = remaining;
        let config = tableau::Config {
            timeout: budget.timeout,
            // The probe stops at the caller's deadline, however late it starts.
            deadline: deadline.instant(),
            max_memory: budget.memory_bytes,
            memory: budget.memory.clone(),
            max_nodes: budget.max_nodes,
            max_branch_points: budget.max_branch_points,
            max_merges: budget.max_merges,
            cancel: budget.cancel.clone(),
            workers: Some(budget.workers.limited(1)),
            portfolio: false,
            ..tableau::Config::default()
        };
        #[cfg(test)]
        if let Some(hook) = BEFORE_PROBE.take() {
            hook();
        }
        let outcome = prepared.probe(
            &Probe {
                at,
                positive: &[class],
                negative: &[],
            },
            &config,
            Want::default(),
        );
        #[cfg(test)]
        if let Some(hook) = AFTER_PROBE.take() {
            hook();
        }
        match outcome.answer {
            tableau::Answer::Inconsistent => Entailed::Yes,
            tableau::Answer::Consistent => match &self.left_out {
                Some(why) => Entailed::Unknown(why.clone()),
                None => Entailed::No,
            },
            // The scalar reduction can still decide what the compiled probe can't express
            // (its Horn stage, for one): slower, but it keeps every answer the store had.
            tableau::Answer::Unsupported(_) => scalar(),
            tableau::Answer::GaveUp(why) => Entailed::Unknown(format!("gave up: {why}")),
        }
    }
}

/// Compiles `ontology` for probes over `classes` and `individuals`, its normalisation
/// polled by `poll`: the copy charged to `scratch` before it is made, the clauses and the
/// program once they exist. The program stays charged. Refused ([`Stop::Memory`]: no room)
/// or stopped, what was charged for the stages is returned once they are freed.
pub(crate) fn compile(
    ontology: &Ontology,
    classes: &[u64],
    individuals: &[u64],
    scratch: &mut nrese_dl::memory::Scratch,
    poll: &mut Poll<'_>,
) -> Result<Prepared, Stop> {
    #[cfg(test)]
    COMPILATIONS.set(COMPILATIONS.get() + 1);
    let before = scratch.bytes();
    let program = (|| -> Result<Prepared, Stop> {
        let prepared = tableau::prepared_charged(ontology, scratch, poll)?;
        let prepared =
            nrese_owl::Stored::checked(prepared).expect("the probe premise stores its assertions");
        let options = nrese_owl::Options {
            exact_provenance: false,
            max_clause_variables: tableau::MAX_CLAUSE_VARIABLES,
            ..nrese_owl::Options::default()
        };
        let normalised = nrese_dl::memory::normalised_charged(&prepared, options, poll, scratch)?;
        let stages = scratch.bytes() - before;
        let program = Prepared::new_within(&prepared, &normalised, classes, individuals, poll)?;
        scratch.charge(|| program.bytes())?;
        // The copy and the clauses go; the program stays for the probes.
        drop((normalised, prepared));
        scratch.release(stages);
        Ok(program)
    })();
    if program.is_err() {
        scratch.release(scratch.bytes().saturating_sub(before));
    }
    program
}

/// Ground entailment as a negative class probe. Role values use nominals, including
/// non-simple roles (the normaliser's existing automata handle their complements).
/// Nonemptiness uses ∀top.¬C, exactly C ⊑ ⊥, through the existing universal-role rewrite.
fn assumption(o: &mut Ontology, test: &Test) -> Option<(ExprId, Option<u64>)> {
    let (class, individual, negate) = match test {
        Test::Nonempty(c) => {
            let top = o.builtin.top_object?;
            let not = intern(o, ClassExpr::Not(*c));
            return Some((intern(o, ClassExpr::All(ObjProp::Named(top), not)), None));
        }
        Test::Axiom(Axiom::ClassAssertion(c, a)) => (*c, *a, true),
        Test::Axiom(Axiom::ObjectPropertyAssertion(p, a, b)) => (
            intern(o, ClassExpr::HasValue(ObjProp::Named(*p), *b)),
            *a,
            true,
        ),
        Test::Axiom(Axiom::NegativeObjectPropertyAssertion(p, a, b)) => (
            intern(o, ClassExpr::HasValue(ObjProp::Named(*p), *b)),
            *a,
            false,
        ),
        Test::Axiom(Axiom::DataPropertyAssertion(p, a, v)) => {
            (intern(o, ClassExpr::DataHasValue(*p, *v)), *a, true)
        }
        Test::Axiom(Axiom::NegativeDataPropertyAssertion(p, a, v)) => {
            (intern(o, ClassExpr::DataHasValue(*p, *v)), *a, false)
        }
        Test::Axiom(Axiom::SameIndividual(v)) if v.len() == 2 => {
            (intern(o, ClassExpr::OneOf(vec![v[1]])), v[0], true)
        }
        Test::Axiom(Axiom::DifferentIndividuals(v)) if v.len() == 2 => {
            (intern(o, ClassExpr::OneOf(vec![v[1]])), v[0], false)
        }
        _ => return None,
    };
    Some((
        if negate {
            intern(o, ClassExpr::Not(class))
        } else {
            class
        },
        Some(individual),
    ))
}

#[cfg(test)]
mod tests;
