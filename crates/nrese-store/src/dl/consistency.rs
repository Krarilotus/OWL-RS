//! Consistency under OWL 2 DL (docs/design/owl2-dl.md §8, "Consistency on commit"), by
//! the engine the ontology's profile allows: the context core where its Horn stage takes
//! the ontology (complete there, and polynomial), else the hypertableau.

use std::time::{Duration, Instant};

use nrese_dl::limits::{Deadline, Limit};
use nrese_dl::tableau;
use nrese_engine::{EncodedQuad, PendingView, QuadPattern, ReadModel, TermId, TermKind};
use nrese_exec::Stop;
use nrese_exec::workers::Workers;
use nrese_owl::{Ontology, Poll, ReadView};

/// What a consistency check found: the DL engines' one verdict, which classification
/// states too.
pub use nrese_dl::verdict::Verdict;

/// A check's verdict, which engine gave it and what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub verdict: Verdict,
    /// `upper-bound`, `context-core` or `hypertableau`.
    pub engine: &'static str,
    pub elapsed: Duration,
}

/// The budgets of a check.
#[derive(Debug, Clone)]
pub struct Budget {
    /// The check's time (`None`: unlimited).
    pub timeout: Option<Duration>,
    /// What one engine run may hold (`dl.memory`, shared among a batch's workers; `None`:
    /// only the envelope).
    pub memory_bytes: Option<usize>,
    /// The request's envelope, which the runs' capacity and their compilation scratch
    /// draw from as well ([`nrese_dl::memory`]); `None`: `memory_bytes` alone.
    pub memory: Option<nrese_exec::Envelope>,
    /// The operation's allowance within its physical owner.
    pub workers: Workers,
    /// Stops the context core and hypertableau at their next budget check.
    pub cancel: Option<tableau::Cancel>,
    /// The deterministic budgets of a hypertableau run (`None`: unlimited).
    pub max_nodes: Option<usize>,
    pub max_branch_points: Option<u64>,
    pub max_merges: Option<u64>,
    /// The most conclusions one join of the context core may produce (`dl.max_join`): a
    /// route threshold, past it the Horn stage stops and the hypertableau decides.
    pub max_join: Option<usize>,
    /// The entailment tests a justification of the check's verdict may run
    /// (`dl.explanation_tests`).
    pub explanation_tests: Option<usize>,
}

impl Budget {
    /// A nested check spends the operation's remaining time, never a fresh full timeout.
    pub(crate) fn remaining(&self, deadline: Deadline) -> Self {
        Self {
            timeout: deadline.within(self.timeout),
            ..self.clone()
        }
    }

    /// Whether no time is left (a zero timeout).
    pub(crate) fn spent(&self) -> bool {
        self.timeout.is_some_and(|timeout| timeout.is_zero())
    }
}

/// Why a model of `ontology` says nothing for the source: parts of the source weren't
/// read (`Diagnostic::denies_model`), so they may have no model. An inconsistency found stands.
/// Names nothing ([`nameless`]).
pub fn left_out(ontology: &Ontology) -> Option<String> {
    left_out_within(ontology, &mut Poll::unstopped()).expect("never stops")
}

/// [`left_out`], each diagnostic a unit of `poll`'s.
pub fn left_out_within(ontology: &Ontology, poll: &mut Poll<'_>) -> Result<Option<String>, Stop> {
    left_out_by(
        ontology,
        nrese_owl::Diagnostic::denies_model,
        &nameless,
        poll,
    )
}

/// [`left_out`]'s sentence, of the diagnostics `which` picks, its terms as `name` writes them;
/// each diagnostic a unit of `poll`'s.
pub(crate) fn left_out_by(
    ontology: &ReadView,
    which: fn(&nrese_owl::Diagnostic) -> bool,
    name: &dyn Fn(u64) -> String,
    poll: &mut Poll<'_>,
) -> Result<Option<String>, Stop> {
    let Some((first, n)) = first_of(ontology, which, poll)? else {
        return Ok(None);
    };
    Ok(Some(format!(
        "{n} part(s) of the data aren't OWL 2 DL and were left out; first: {}",
        first.describe(name)
    )))
}

/// The first of `ontology`'s diagnostics `which` picks, and how many it picks; each
/// diagnostic a unit of `poll`'s.
pub(crate) fn first_of<'o>(
    ontology: &'o ReadView,
    which: impl Fn(&nrese_owl::Diagnostic) -> bool,
    poll: &mut Poll<'_>,
) -> Result<Option<(&'o nrese_owl::Diagnostic, usize)>, Stop> {
    let mut found = None;
    let mut n = 0;
    for d in &ontology.diagnostics {
        poll.tick(1)?;
        if which(d) {
            found = found.or(Some(d));
            n += 1;
        }
    }
    Ok(found.map(|d| (d, n)))
}

/// Names no term: what a read writes, which decodes none.
pub(crate) fn nameless(_: u64) -> String {
    "_".to_owned()
}

/// `term` as written where it is an IRI or a literal; a blank node's label, or a triple term's,
/// which may hold one, is the store's, not the user's.
pub(crate) fn as_written(term: nrese_rdf::Term) -> Option<String> {
    use nrese_rdf::Term::{Literal, NamedNode};
    matches!(term, NamedNode(_) | Literal(_)).then(|| term.to_string())
}

/// `term` as `tx`'s data writes it: an IRI or literal as itself, a blank node by a statement
/// pointing to it from a named subject, else by one of its own to a named object. It reads
/// every graph: for readers of every graph only.
pub(crate) fn named(tx: &impl PendingView, term: u64) -> String {
    let shown = |t| tx.decode(t).and_then(as_written);
    let id = TermId::from_raw(term);
    if id.kind() != TermKind::BlankNode {
        return shown(id).unwrap_or_else(|| nameless(term));
    }
    let first = |s, o, [a, b]: [fn(&EncodedQuad) -> TermId; 2]| {
        let mut pattern = QuadPattern::all();
        (pattern.subject, pattern.object) = (s, o);
        let mut found = tx.quads_for_pattern_in(ReadModel::Asserted, &pattern);
        found.find_map(|q| Some(format!("{} {}", shown(a(&q))?, shown(b(&q))?)))
    };
    let to = first(None, Some(id), [|q| q.subject, |q| q.predicate]);
    let to = to.map(|sp| format!("the blank node that {sp} points to"));
    let from = || first(Some(id), None, [|q| q.predicate, |q| q.object]);
    let from = || from().map(|po| format!("the blank node with {po}"));
    to.or_else(from).unwrap_or_else(|| "a blank node".into())
}

/// Whether `ontology` is consistent: the context core's Horn stage where it takes the
/// ontology, else the hypertableau within `budget`. `Consistent` only if nothing of the
/// source was left out ([`left_out`]), else `Unknown` says so; an inconsistency stands. Where
/// an axiom reads a name as two kinds, which the engines read as one name ([`joined_kinds`]),
/// every verdict is `Unknown`, saying so.
pub fn check(ontology: &Ontology, budget: &Budget) -> Checked {
    check_naming(ontology, budget, &nameless)
}

/// [`check`] stopped at a caller's `deadline`, begun before it: no engine starts past it,
/// and each stops at it, not at a time of its own counted from its start.
pub(crate) fn check_before(ontology: &Ontology, budget: &Budget, deadline: Deadline) -> Checked {
    naming_before(ontology, budget, deadline, &nameless)
}

/// [`check`], its reason naming what was left out as `name` writes it.
pub(crate) fn check_naming(
    ontology: &Ontology,
    budget: &Budget,
    name: &dyn Fn(u64) -> String,
) -> Checked {
    naming_before(ontology, budget, Deadline::after(budget.timeout), name)
}

/// [`check_naming`] stopped at `deadline` ([`check_before`]).
fn naming_before(
    ontology: &Ontology,
    budget: &Budget,
    deadline: Deadline,
    name: &dyn Fn(u64) -> String,
) -> Checked {
    let started = Instant::now();
    let mut checked = check_using(ontology, budget, deadline, normalisation());
    checked.elapsed = started.elapsed();
    // A name an axiom reads as two kinds is one name to the engines, so no verdict of theirs
    // speaks of the source; a part left out can't make the rest inconsistent, so an
    // inconsistency found stands.
    let why = joined_kinds(ontology, name).or_else(|| match checked.verdict {
        Verdict::Inconsistent => None,
        Verdict::Consistent | Verdict::Unknown(_) => {
            let mut unpolled = Poll::unstopped();
            left_out_by(
                ontology,
                nrese_owl::Diagnostic::denies_model,
                name,
                &mut unpolled,
            )
            .expect("never stops")
        }
    });
    if let Some(why) = why {
        checked.verdict = Verdict::Unknown(why);
    }
    checked
}

/// Whether `d` is a restriction of OWL 2 DL the source breaks where the engines reason from a
/// part of the source still, so that what they prove holds: of two definitions of a datatype
/// they read one, and an axiom over a misplaced `owl:topDataProperty` not at all.
pub(crate) fn aside(d: &nrese_owl::Diagnostic) -> bool {
    d.denies_model() && matches!(d, nrese_owl::Diagnostic::GlobalRestriction { .. })
}

/// Takes the findings [`aside`] out of `ontology`, so that the engines start. That they find a
/// model says nothing for the source then, for the reason returned, its terms as `at` has them.
pub(crate) fn set_aside(ontology: &mut Ontology, at: &nrese_engine::Snapshot) -> Option<String> {
    let mut unpolled = Poll::unstopped();
    let why = left_out_by(ontology, aside, &naming(at), &mut unpolled).expect("never stops");
    ontology.diagnostics.retain(|d| !aside(d));
    why
}

/// [`set_aside`] for names of two kinds, which the engines then read as one: what they find may
/// not hold for the source, for the reason returned.
pub(crate) fn join_kinds(ontology: &mut Ontology, at: &nrese_engine::Snapshot) -> Option<String> {
    let why = joined_kinds(ontology, &naming(at));
    ontology.diagnostics.retain(|d| !d.joins_kinds());
    why
}

fn naming(at: &nrese_engine::Snapshot) -> impl Fn(u64) -> String + '_ {
    move |t| (at.decode(TermId::from_raw(t)).and_then(as_written)).unwrap_or_else(|| nameless(t))
}

/// Why no verdict of the engines on `ontology` speaks of the source, whatever the
/// treatment: names an axiom reads as two kinds, which they read as one
/// ([`nrese_owl::Diagnostic::joins_kinds`]); its terms as `name` writes them.
fn joined_kinds(ontology: &Ontology, name: &dyn Fn(u64) -> String) -> Option<String> {
    let found: Vec<_> = (ontology.diagnostics.iter())
        .filter(|d| d.joins_kinds())
        .collect();
    let first = found.first()?.describe(name);
    Some(format!(
        "{} name(s) of the data are used as two kinds, which OWL 2 DL keeps apart and the DL \
         engines read as one name; first: {first}",
        found.len()
    ))
}

/// Whether `ontology` is consistent, given that it was before a change that removed
/// assertions and added assertions about the individuals `touched`, its schema as it was
/// (docs/design/owl2-dl.md §9): only the ABox islands with a touched individual are
/// decided ([`nrese_dl::islands::after_assertions`]). `None` where the ABox doesn't split;
/// the caller checks the whole ([`check`]).
pub(crate) fn check_after_assertions(
    ontology: &Ontology,
    touched: &std::collections::HashSet<u64>,
    budget: &Budget,
) -> Option<Checked> {
    let started = Instant::now();
    if left_out(ontology).is_some() || joined_kinds(ontology, &nameless).is_some() {
        return None;
    }
    let outcome = nrese_dl::islands::after_assertions(ontology, touched, &tableau_config(budget))?;
    Some(Checked {
        verdict: verdict(outcome.answer),
        engine: "touched-islands",
        elapsed: started.elapsed(),
    })
}

/// The hypertableau's configuration within `budget`.
fn tableau_config(budget: &Budget) -> tableau::Config {
    tableau::Config {
        timeout: budget.timeout,
        max_memory: budget.memory_bytes,
        memory: budget.memory.clone(),
        max_nodes: budget.max_nodes,
        max_branch_points: budget.max_branch_points,
        max_merges: budget.max_merges,
        cancel: budget.cancel.clone(),
        workers: Some(budget.workers.clone()),
        ..tableau::Config::default()
    }
}

fn verdict(answer: tableau::Answer) -> Verdict {
    match answer {
        tableau::Answer::Consistent => Verdict::Consistent,
        tableau::Answer::Inconsistent => Verdict::Inconsistent,
        tableau::Answer::Unsupported(why) => Verdict::Unknown(format!("unsupported: {why}")),
        tableau::Answer::GaveUp(why) => Verdict::Unknown(format!("gave up: {why}")),
    }
}

fn normalisation() -> nrese_owl::Options {
    // This check consumes only the verdict, never clause proofs or justifications.
    nrese_owl::Options {
        exact_provenance: false,
        ..nrese_owl::Options::default()
    }
}

fn check_using(
    ontology: &Ontology,
    budget: &Budget,
    deadline: Deadline,
    normalise: nrese_owl::Options,
) -> Checked {
    let started = Instant::now();
    if budget.spent() || deadline.passed() {
        return Checked {
            verdict: Verdict::Unknown(Limit::Time.reached("no time left")),
            engine: "none",
            elapsed: started.elapsed(),
        };
    }
    let options = nrese_dl::context::Options {
        threads: budget.workers.width(),
        proofs: false,
        normalise,
        budget: nrese_dl::context::Budget {
            deadline: deadline.instant(),
            max_join: budget.max_join,
            task_memory: budget.memory_bytes,
            memory: budget.memory.clone(),
            ..nrese_dl::context::Budget::default()
        },
        ..nrese_dl::context::Options::default()
    };
    if let Ok(saturated) = nrese_dl::context::classify::saturate_with_workers(
        ontology,
        &options,
        budget.cancel.clone(),
        &budget.workers,
    ) {
        let verdict = match saturated.consistent() {
            true => Verdict::Consistent,
            false => Verdict::Inconsistent,
        };
        let checked = Checked {
            verdict,
            engine: "context-core",
            elapsed: started.elapsed(),
        };
        #[cfg(test)]
        after_engine_verdict();
        return checked;
    }
    if budget
        .cancel
        .as_ref()
        .is_some_and(tableau::Cancel::is_cancelled)
    {
        return Checked {
            verdict: Verdict::Unknown("cancelled".to_owned()),
            engine: "context-core",
            elapsed: started.elapsed(),
        };
    }
    // The hypertableau starts only before the deadline, with what is left of it.
    if deadline.passed() {
        return Checked {
            verdict: Verdict::Unknown(Limit::Time.reached("no time left")),
            engine: "context-core",
            elapsed: started.elapsed(),
        };
    }
    let config = tableau_config(&budget.remaining(deadline));
    // Island by island where the ABox splits (`nrese_dl::islands`).
    let outcome = nrese_dl::islands::consistency(ontology, &config);
    let checked = Checked {
        verdict: verdict(outcome.answer),
        engine: "hypertableau",
        elapsed: started.elapsed(),
    };
    #[cfg(test)]
    after_engine_verdict();
    checked
}

#[cfg(test)]
thread_local! {
    /// Run once a check has its engine's verdict, before the engine's state is let go.
    pub(crate) static AFTER_ENGINE_VERDICT: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Runs [`AFTER_ENGINE_VERDICT`]'s hook, once.
#[cfg(test)]
fn after_engine_verdict() {
    if let Some(hook) = AFTER_ENGINE_VERDICT.take() {
        hook();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nrese_owl::{Axiom, ClassExpr, ExprId};

    fn budget() -> Budget {
        Budget {
            timeout: Some(Duration::from_secs(10)),
            memory_bytes: None,
            memory: None,
            workers: Workers::serial(),
            cancel: None,
            max_nodes: Some(10_000),
            max_branch_points: Some(10_000),
            max_merges: None,
            max_join: None,
            explanation_tests: None,
        }
    }

    fn shared_name() -> Ontology {
        let mut ontology = Ontology::default();
        let a = ExprId(ontology.classes.intern(ClassExpr::Class(1)));
        let b = ExprId(ontology.classes.intern(ClassExpr::Class(2)));
        let both = ExprId(ontology.classes.intern(ClassExpr::And(vec![a, b])));
        for individual in 100..132 {
            ontology
                .axioms
                .push(Axiom::ClassAssertion(both, individual));
            ontology.sources.push(Vec::new());
        }
        ontology
    }

    // R1: verdict-only normalisation retains one definition source per shared name,
    // while exact normalisation still supports every axiom that uses that name.
    #[test]
    fn consistency_normalisation_saves_shared_name_source_sets() {
        let ontology = shared_name();
        let sets = |options| {
            nrese_owl::normalise_with(&ontology, options)
                .clauses
                .iter()
                .map(|clause| clause.sources.len())
                .sum::<usize>()
        };
        let exact = sets(nrese_owl::Options::default());
        let consistency = sets(normalisation());
        eprintln!("shared-name source sets: exact={exact}, consistency={consistency}");
        assert_eq!(
            exact, 64,
            "32 source alternatives on each of two definitions"
        );
        assert_eq!(consistency, 2, "one source set on each definition suffices");
    }

    // R1 guards: exact and verdict-only normalisation decide the same ontology;
    // deterministic limits stay undecided, including the non-Horn fallback path.
    #[test]
    fn consistency_normalisation_preserves_every_verdict() {
        let consistent = shared_name();
        let mut inconsistent = consistent.clone();
        let nothing = ExprId(inconsistent.classes.intern(ClassExpr::Nothing));
        inconsistent
            .axioms
            .push(Axiom::ClassAssertion(nothing, 100));
        inconsistent.sources.push(Vec::new());
        let mut nonhorn = Ontology::default();
        let a = ExprId(nonhorn.classes.intern(ClassExpr::Class(1)));
        let b = ExprId(nonhorn.classes.intern(ClassExpr::Class(2)));
        let either = ExprId(nonhorn.classes.intern(ClassExpr::Or(vec![a, b])));
        nonhorn.axioms.push(Axiom::ClassAssertion(either, 100));
        nonhorn.sources.push(Vec::new());
        let mut clash = nonhorn.clone();
        clash.axioms.push(Axiom::DisjointClasses(vec![a, b]));
        clash.axioms.push(Axiom::ClassAssertion(a, 100));
        clash.axioms.push(Axiom::ClassAssertion(b, 100));
        clash.sources.resize(clash.axioms.len(), Vec::new());
        let nodes = Budget {
            max_nodes: Some(0),
            ..budget()
        };
        let expired = Budget {
            timeout: Some(Duration::ZERO),
            ..budget()
        };
        let cancel = tableau::Cancel::default();
        cancel.cancel();
        let cancelled = Budget {
            cancel: Some(cancel),
            ..budget()
        };
        let rows = [
            ("empty", Ontology::default(), budget(), "consistent"),
            ("shared name", consistent.clone(), budget(), "consistent"),
            ("contradiction", inconsistent, budget(), "inconsistent"),
            ("tableau", nonhorn.clone(), budget(), "consistent"),
            ("tableau contradiction", clash, budget(), "inconsistent"),
            ("zero nodes", nonhorn, nodes, "unknown"),
            ("zero time", consistent.clone(), expired, "unknown"),
            ("cancelled", consistent, cancelled, "unknown"),
        ];
        let mut wrong = Vec::new();
        for (name, ontology, budget, expected) in rows {
            let exact = check_using(
                &ontology,
                &budget,
                Deadline::after(budget.timeout),
                Default::default(),
            );
            let actual = check(&ontology, &budget);
            eprintln!(
                "guard {name}: exact={:?}, consistency={:?} ({})",
                exact.verdict, actual.verdict, actual.engine
            );
            if exact.verdict.as_str() != expected || actual.verdict != exact.verdict {
                wrong.push(format!(
                    "{name}: expected {expected}, exact={:?}, consistency={:?}",
                    exact.verdict, actual.verdict
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Where the reader left a part out, no verdict but an inconsistency stands: one that
    /// ran out of time is unknown for what was left out, not for the time, since no time
    /// would decide it; an inconsistency found in what was read is one of the whole.
    #[test]
    fn a_left_out_part_makes_every_verdict_but_an_inconsistency_unknown_for_it() {
        let left_out = |mut ontology: Ontology| {
            let term = 7;
            ontology
                .diagnostics
                .push(nrese_owl::Diagnostic::Reserved { term });
            ontology
        };
        let expired = Budget {
            timeout: Some(Duration::ZERO),
            ..budget()
        };
        let out_of_time = check(&left_out(shared_name()), &expired).verdict;
        assert!(
            matches!(&out_of_time, Verdict::Unknown(why) if why.contains("were left out")),
            "{out_of_time:?}"
        );
        let mut inconsistent = shared_name();
        let nothing = ExprId(inconsistent.classes.intern(ClassExpr::Nothing));
        inconsistent
            .axioms
            .push(Axiom::ClassAssertion(nothing, 100));
        inconsistent.sources.push(Vec::new());
        let found = check(&left_out(inconsistent), &budget()).verdict;
        assert_eq!(found, Verdict::Inconsistent);
    }

    #[test]
    fn the_request_flag_reaches_context_consistency_and_entailment() {
        let request = nrese_sparql::CancellationToken::new();
        let budget = Budget {
            cancel: Some(tableau::Cancel::from_flag(request.flag())),
            ..budget()
        };
        let mut ontology = Ontology::default();
        let class = nrese_owl::ExprId(ontology.classes.intern(nrese_owl::ClassExpr::Class(1)));
        assert_eq!(check(&ontology, &budget).verdict, Verdict::Consistent);
        // The already-created nested budget must observe subsequent request cancellation.
        request.cancel();
        let checked = check(&ontology, &budget);
        assert_eq!(checked.engine, "context-core");
        assert_eq!(checked.verdict, Verdict::Unknown("cancelled".to_owned()));
        assert!(matches!(
            crate::dl::entailment::nonempty(&ontology, class, &budget),
            crate::dl::entailment::Entailed::Unknown(_)
        ));
    }
}
