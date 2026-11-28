//! Spec (reasoning-semantics.md, budgets; the DL resource contract's charges): a DL task
//! stopped at any stage answers `gave-up` (the store's `unknown`), never a wrong label;
//! what it charged is all released when it returns; and its charge never passes the
//! envelope. Each stage is forced by an envelope sized from the stages' own charges.

use std::sync::Arc;

use nrese_exec::{Budget, Envelope, Reservation};
use nrese_owl::{Axiom, ClassExpr, ExprId, ObjProp, Ontology, Options, Poll, normalise_within};

use super::program::Program;
use super::{Answer, Config, consistency};

/// `C ⊑ ∃p.C`, `C ⊑ A ⊔ B`, and 50 members of `C`: consistent, with a search.
fn ontology() -> Ontology {
    let mut o = Ontology::default();
    let class = |o: &mut Ontology, e| ExprId(o.classes.intern(e));
    let c = class(&mut o, ClassExpr::Class(1));
    let a = class(&mut o, ClassExpr::Class(2));
    let b = class(&mut o, ClassExpr::Class(3));
    let some = class(&mut o, ClassExpr::Some(ObjProp::Named(10), c));
    let either = class(&mut o, ClassExpr::Or(vec![a, b]));
    o.axioms.push(Axiom::SubClassOf(c, some));
    o.axioms.push(Axiom::SubClassOf(c, either));
    o.axioms
        .extend((1_000..1_050).map(|i| Axiom::ClassAssertion(c, i)));
    o.sources.resize_with(o.axioms.len(), Vec::new);
    o
}

fn config(memory: &Envelope) -> Config {
    Config {
        memory: Some(memory.clone()),
        keep_model: true,
        portfolio: false,
        ..Config::default()
    }
}

/// What each stage charges: the clauses at rest and at their peak, the program's bound
/// and what it holds once built.
struct Stages {
    clauses: usize,
    clauses_peak: usize,
    bound: usize,
    program: usize,
}

fn stages(o: &Ontology, config: &Config) -> Stages {
    let budget = Arc::new(Budget::new(usize::MAX >> 2));
    let mut meter = Reservation::new(Arc::clone(&budget));
    let options = Options {
        expand_at_most_up_to: config.expand_at_most_up_to,
        lazy_definitions: false,
        complements: false,
        exact_provenance: false,
        max_clause_variables: super::MAX_CLAUSE_VARIABLES,
    };
    let normalised =
        normalise_within(o, options, &mut Poll::unstopped(), &mut meter).expect("nothing stops it");
    let mut program = Program::compile(o, &normalised);
    program.ensure_tables();
    Stages {
        // At rest, the run holds what the clauses hold (`memory::normalised_charged`).
        clauses: crate::memory::normalised_bytes(&normalised),
        clauses_peak: budget.peak(),
        bound: Program::bound(o, &normalised),
        program: program.bytes(),
    }
}

/// `o` decided within an envelope of `limit` bytes (`config` changed by `with`): its
/// answer, the envelope's peak, and what is still charged after it returns.
fn run(o: &Ontology, limit: usize, with: impl FnOnce(&mut Config)) -> (Answer, usize, usize) {
    let envelope = Envelope::exact(Some(limit), None);
    let mut config = config(&envelope);
    with(&mut config);
    let outcome = consistency(o, &config);
    (outcome.answer, envelope.peak(), envelope.used())
}

fn assert_stopped(stage: &str, answer: &Answer, limit: usize, peak: usize, after: usize) {
    assert!(matches!(answer, Answer::GaveUp(_)), "{stage}: {answer:?}");
    assert_eq!(after, 0, "{stage}: charge left after the run");
    assert!(
        peak <= limit,
        "{stage}: peak {peak} past the envelope's {limit}"
    );
}

#[test]
fn a_run_stopped_at_any_stage_gives_up_and_releases_its_charge() {
    let o = ontology();
    let unbounded = Envelope::exact(Some(usize::MAX >> 2), None);
    let s = stages(&o, &config(&unbounded));
    let (answer, peak, after) = run(&o, usize::MAX >> 2, |_| ());
    assert_eq!(answer, Answer::Consistent, "the run decides with room");
    assert_eq!(after, 0, "charge left after a decided run");
    println!(
        "peak clauses {} (at rest {}), program bound {} (holds {}), run peak {peak}",
        s.clauses_peak, s.clauses, s.bound, s.program
    );
    assert!(s.program <= s.bound, "the program past its bound");
    assert!(
        s.clauses_peak < s.clauses + s.bound,
        "no room to stop at compilation"
    );
    assert!(
        s.bound - s.program < super::engine::AHEAD,
        "no room to stop the engine's growth"
    );

    // Normalisation: the clauses don't fit.
    let limit = s.clauses / 2;
    let (answer, peak, after) = run(&o, limit, |_| ());
    assert_stopped("normalisation", &answer, limit, peak, after);

    // Compilation: the clauses fit, the program's bound doesn't.
    let limit = (s.clauses_peak.max(s.clauses) + s.clauses + s.bound) / 2;
    let (answer, peak, after) = run(&o, limit, |_| ());
    assert_stopped("compilation", &answer, limit, peak, after);
    assert!(
        peak >= s.clauses,
        "compilation: stopped before the clauses were made"
    );

    // Growth: the program fits, the engine's first chunk ahead doesn't.
    let limit = s.clauses + s.bound;
    let (answer, peak, after) = run(&o, limit, |_| ());
    assert_stopped("growth", &answer, limit, peak, after);
    assert!(
        peak >= s.clauses + s.bound,
        "growth: stopped before the program was made"
    );

    // Solving: everything fits; the search stops at its node bound.
    let limit = usize::MAX >> 2;
    let (answer, peak, after) = run(&o, limit, |c| c.max_nodes = Some(60));
    assert_stopped("solving", &answer, limit, peak, after);
    assert!(
        peak >= s.clauses + s.program + super::engine::AHEAD,
        "solving: {peak}"
    );
}
