//! Spec (reasoning-semantics.md, budgets; the DL resource contract's charges): a DL task
//! stopped at any stage answers `gave-up` (the store's `unknown`), never a wrong label;
//! what it charged is all released when it returns; and its charge never passes the
//! envelope. Each stage is forced by an envelope sized from the stages' own charges.

use nrese_exec::Envelope;
use nrese_owl::{Axiom, ClassExpr, ExprId, ObjProp, Ontology, Options, Term, normalise_with};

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

/// What each stage charges once it exists: the clauses and the program.
struct Stages {
    clauses: usize,
    program: usize,
}

fn stages(o: &Ontology, config: &Config) -> Stages {
    let options = Options {
        expand_at_most_up_to: config.expand_at_most_up_to,
        lazy_definitions: false,
        complements: false,
        exact_provenance: false,
        max_clause_variables: super::MAX_CLAUSE_VARIABLES,
    };
    let normalised = normalise_with(o, options);
    let poll = &mut nrese_owl::Poll::unstopped();
    let program = Program::compile_within(o, &normalised, poll).expect("never stops");
    Stages {
        clauses: crate::memory::normalised_bytes(&normalised),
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
    let (answer, _, after) = run(&o, usize::MAX >> 2, |_| ());
    assert_eq!(answer, Answer::Consistent, "the run decides with room");
    assert_eq!(after, 0, "charge left after a decided run");

    // Normalisation: the clauses don't fit.
    let limit = s.clauses / 2;
    let (answer, peak, after) = run(&o, limit, |_| ());
    assert_stopped("normalisation", &answer, limit, peak, after);

    // Compilation: the clauses fit, the program doesn't.
    let limit = s.clauses + s.program / 2;
    let (answer, peak, after) = run(&o, limit, |_| ());
    assert_stopped("compilation", &answer, limit, peak, after);
    assert!(
        peak >= s.clauses,
        "compilation: stopped before the clauses were made"
    );

    // Growth: the program fits, the engine's first memory check doesn't.
    let limit = s.clauses + s.program;
    let (answer, peak, after) = run(&o, limit, |_| ());
    assert_stopped("growth", &answer, limit, peak, after);
    assert!(
        peak >= s.clauses + s.program,
        "growth: stopped before the program was made"
    );

    // Solving: everything fits; the search stops at its node bound.
    let limit = usize::MAX >> 2;
    let (answer, peak, after) = run(&o, limit, |c| c.max_nodes = Some(60));
    assert_stopped("solving", &answer, limit, peak, after);
    assert!(peak > s.clauses + s.program, "solving: {peak}");
}

/// Spec (reasoning-semantics.md, budgets): a run past its deadline stops, also where it only
/// looks. 1,500 individuals with `∃p.A` have one `p`-neighbour in `A`: the ≥-rule has
/// nothing to add for any of them.
#[test]
fn a_look_at_met_restrictions_keeps_the_deadline() {
    use super::engine::{Engine, Stop};
    use super::search::{End, Seed};
    let mut o = Ontology::default();
    let a = ExprId(o.classes.intern(ClassExpr::Class(1)));
    let some = ExprId(o.classes.intern(ClassExpr::Some(ObjProp::Named(10), a)));
    o.axioms.push(Axiom::ClassAssertion(a, 1));
    for i in 1_000..2_500 {
        o.axioms.push(Axiom::ObjectPropertyAssertion(10, i, 1));
        o.axioms.push(Axiom::ClassAssertion(some, i));
    }
    o.sources.resize_with(o.axioms.len(), Vec::new);
    let program = compiled(&o);
    let mut engine = Engine::new(&program, &Config::default());
    assert_eq!(engine.run(&Seed::none()), End::Model);
    let nodes = engine.g.nodes.len();
    assert_eq!(
        engine.look_at_every_node().ok(),
        Some(false),
        "nothing to add"
    );
    assert_eq!(engine.g.nodes.len(), nodes);

    engine.config.deadline = Some(std::time::Instant::now());
    let stopped = engine.look_at_every_node();
    assert!(
        matches!(stopped, Err(Stop::GaveUp(_))),
        "looked past its deadline"
    );
}

/// `o` compiled, its at-most restrictions kept as atoms.
fn compiled(o: &Ontology) -> Program {
    let options = Options {
        expand_at_most_up_to: 0,
        ..Options::default()
    };
    let normalised = normalise_with(o, options);
    let poll = &mut nrese_owl::Poll::unstopped();
    Program::compile_within(o, &normalised, poll).expect("never stops")
}

/// The individual 1 in the class `of` makes of `owl:Thing`, with a `p`-edge to each of
/// `others`; the last `different` of them are all different.
fn star(
    of: impl FnOnce(ExprId) -> ClassExpr,
    others: std::ops::Range<Term>,
    different: usize,
) -> Ontology {
    let mut o = Ontology::default();
    let thing = ExprId(o.classes.intern(ClassExpr::Thing));
    let class = ExprId(o.classes.intern(of(thing)));
    o.axioms.push(Axiom::ClassAssertion(class, 1));
    let edge = |i| Axiom::ObjectPropertyAssertion(10, 1, i);
    o.axioms.extend(others.clone().map(edge));
    let last = others.clone().skip(others.count() - different);
    o.axioms.push(Axiom::DifferentIndividuals(last.collect()));
    o
}

/// Spec (reasoning-semantics.md, budgets): an answer that is complete stands, whatever the
/// clock says by then. 256 different neighbours meet `≥ 256 p`, and the look at the end of a
/// run is through with all of them.
#[test]
fn a_look_that_ran_to_its_end_answers_past_the_deadline() {
    use super::engine::Engine;
    use super::search::{End, Seed};
    let min = |thing| ClassExpr::Min(256, ObjProp::Named(10), thing);
    let mut o = star(min, 1_000..1_256, 256);
    o.sources.resize_with(o.axioms.len(), Vec::new);
    let program = compiled(&o);
    let mut engine = Engine::new(&program, &Config::default());
    assert_eq!(engine.run(&Seed::none()), End::Model);

    engine.config.deadline = Some(std::time::Instant::now());
    let looked = engine.look_at_every_node().ok();
    assert_eq!(looked, Some(false), "every node was looked at");
}

/// Spec (reasoning-semantics.md, budgets): a look that a stop cuts short decides nothing,
/// also in the middle of one node. Of 60 neighbours only the last three are known to be
/// different: `≥ 3 p` is met, after many comparisons.
#[test]
fn a_look_stopped_among_one_nodes_neighbours_decides_nothing() {
    use super::engine::{Engine, Stop};
    use super::search::{End, Seed};
    let min = |thing| ClassExpr::Min(3, ObjProp::Named(10), thing);
    let mut o = star(min, 1_000..1_060, 3);
    o.sources.resize_with(o.axioms.len(), Vec::new);
    let program = compiled(&o);
    let mut engine = Engine::new(&program, &Config::default());
    assert_eq!(engine.run(&Seed::none()), End::Model);
    assert_eq!(engine.look_at_every_node().ok(), Some(false), "it is met");

    engine.config.deadline = Some(std::time::Instant::now());
    let stopped = engine.look_at_every_node();
    assert!(matches!(stopped, Err(Stop::GaveUp(_))), "cut short");
}

/// Spec (reasoning-semantics.md, budgets): a refutation at hand is not lost to the deadline.
/// `≤ 3 p` with four different `p`-neighbours clashes in the ≤-rule; the ≥-rule before it has
/// nothing to do at any of 1,500 individuals, and leaves the answer to it.
#[test]
fn a_refutation_at_hand_is_not_lost_to_the_deadline() {
    use super::engine::{Engine, Stop};
    use super::search::Seed;
    let max = |thing| ClassExpr::Max(3, ObjProp::Named(10), thing);
    let mut o = star(max, 1_000..1_004, 4);
    let a = ExprId(o.classes.intern(ClassExpr::Class(1)));
    let members = (2_000..3_500).map(|i| Axiom::ClassAssertion(a, i));
    o.axioms.extend(members);
    o.sources.resize_with(o.axioms.len(), Vec::new);
    let program = compiled(&o);
    let mut engine = Engine::new(&program, &Config::default());
    assert!(engine.init(&Seed::none()).is_ok() && engine.saturate().is_ok());

    engine.config.deadline = Some(std::time::Instant::now());
    assert_eq!(engine.expand_at_least().ok(), Some(false), "nothing to add");
    let end = engine.at_most();
    assert!(
        matches!(end, Err(Stop::Clash(_))),
        "four are more than three"
    );
}

/// The answer doesn't depend on the thread it runs on.
#[test]
fn a_large_restriction_is_checked() {
    use super::engine::Engine;
    use super::search::{End, Seed};
    let min = |thing| ClassExpr::Min(1_000, ObjProp::Named(10), thing);
    let mut o = star(min, 1_000..2_000, 1_000);
    o.sources.resize_with(o.axioms.len(), Vec::new);
    let program = compiled(&o);
    let mut engine = Engine::new(&program, &Config::default());
    assert_eq!(engine.run(&Seed::none()), End::Model);
    let looked = std::thread::scope(|scope| {
        let small = std::thread::Builder::new().stack_size(64 << 10);
        let look = || engine.look_at_every_node().ok();
        small.spawn_scoped(scope, look).expect("starts").join()
    });
    assert_eq!(looked.expect("ends"), Some(false), "it is met");
}
