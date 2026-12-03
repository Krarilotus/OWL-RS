use super::*;
use crate::dl::entailment::{entails, nonempty};
use std::time::Duration;

fn budget() -> Budget {
    Budget {
        workers: nrese_exec::workers::Workers::serial(),
        timeout: Some(Duration::from_secs(10)),
        memory_bytes: None,
        memory: None,
        cancel: None,
        max_nodes: Some(10_000),
        max_branch_points: Some(10_000),
        max_merges: None,
        max_join: None,
        explanation_tests: None,
    }
}

#[test]
fn one_program_matches_independent_reductions_without_leaking_assumptions() {
    let mut o = Ontology::default();
    o.builtin.top_object = Some(900);
    let a = intern(&mut o, ClassExpr::Class(1));
    let b = intern(&mut o, ClassExpr::Class(2));
    let c = intern(&mut o, ClassExpr::Class(3));
    let union = intern(&mut o, ClassExpr::Or(vec![b, c]));
    o.axioms = vec![
        Axiom::SubClassOf(a, union),
        Axiom::ClassAssertion(a, 10),
        Axiom::ObjectPropertyAssertion(20, 10, 11),
        Axiom::SameIndividual(vec![11, 12]),
    ];
    let tests = vec![
        Test::Axiom(Axiom::ClassAssertion(a, 10)),
        Test::Axiom(Axiom::ClassAssertion(b, 10)),
        Test::Axiom(Axiom::ClassAssertion(union, 10)),
        Test::Axiom(Axiom::ObjectPropertyAssertion(20, 10, 12)),
        Test::Axiom(Axiom::ObjectPropertyAssertion(20, 12, 10)),
        Test::Axiom(Axiom::SameIndividual(vec![11, 12])),
        Test::Axiom(Axiom::DifferentIndividuals(vec![11, 12])),
        Test::Nonempty(a),
        Test::Nonempty(b),
        Test::Nonempty(union),
    ];
    let original = o.axioms.clone();
    let expected: Vec<_> = tests
        .iter()
        .map(|test| match test {
            Test::Axiom(a) => entails(&o, a, &[100, 101, 102], &budget()),
            Test::Nonempty(c) => nonempty(&o, *c, &budget()),
        })
        .collect();
    COMPILATIONS.set(0);
    let compiled = Batch::new(&mut o, &tests, None, &|| false);
    assert!(
        compiled.prepared.is_some(),
        "one compiled input for the whole batch"
    );
    assert!(
        compiled.probes.iter().all(Option::is_some),
        "every form is probed, not reduced"
    );
    assert_eq!(o.axioms, original, "selectors never enter the premise");
    for i in (0..tests.len())
        .chain((0..tests.len()).rev())
        .chain(0..tests.len())
    {
        assert_eq!(
            compiled.check(
                i,
                &tests[i],
                &o,
                &[100, 101, 102],
                &budget(),
                Deadline::NONE
            ),
            expected[i],
            "test {i}"
        );
    }
    assert_eq!(COMPILATIONS.get(), 1, "probes reuse one compilation");
}

#[test]
fn cancellation_and_fresh_class_name_collisions_stay_local() {
    let mut o = Ontology::default();
    let c = intern(&mut o, ClassExpr::Class(u64::MAX));
    o.axioms.push(Axiom::ClassAssertion(c, 1));
    let tests = [
        Test::Axiom(Axiom::ClassAssertion(c, 1)),
        Test::Axiom(Axiom::ClassAssertion(c, 2)),
    ];
    let compiled = Batch::new(&mut o, &tests, None, &|| false);
    let token = nrese_sparql::CancellationToken::new();
    let mut cancelled = budget();
    cancelled.cancel = Some(tableau::Cancel::from_flag(token.flag()));
    token.cancel();
    let check =
        |i: usize, budget: &Budget| compiled.check(i, &tests[i], &o, &[], budget, Deadline::NONE);
    assert!(matches!(check(0, &cancelled), Entailed::Unknown(_)));
    assert_eq!(check(0, &budget()), Entailed::Yes);
    assert_eq!(check(1, &budget()), Entailed::No);
}

/// Spec (`Batch::new`: its compile polled by the task's stop): a stop that comes while the
/// premise is normalised leaves the test unknown for its time. It never goes to the scalar
/// reduction that a form the probe lacks takes, which would decide it.
#[test]
fn a_compile_stopped_by_the_task_leaves_its_tests_unknown() {
    let mut o = Ontology::default();
    for i in 0..20_000 {
        let c = intern(&mut o, ClassExpr::Class(1_000 + i));
        o.axioms.push(Axiom::ClassAssertion(c, i));
    }
    let c = intern(&mut o, ClassExpr::Class(1_000));
    let tests = [Test::Axiom(Axiom::ClassAssertion(c, 0))];
    // Held from the second poll on: inside the normalisation, past its first chunk.
    let polls = std::cell::Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() > 1
    };
    let stopped = Batch::new(&mut o, &tests, None, &stop);
    assert!(polls.get() > 1, "the stop was asked inside the compile");
    assert!(stopped.prepared.is_none());
    let answer = stopped.check(0, &tests[0], &o, &[], &budget(), Deadline::NONE);
    assert!(
        matches!(&answer, Entailed::Unknown(why) if why.contains("deadline")),
        "{answer:?}"
    );
    // Unstopped, the probe decides it: room for a node per individual.
    let roomy = Budget {
        max_nodes: None,
        max_branch_points: None,
        ..budget()
    };
    let unstopped = Batch::new(&mut o, &tests, None, &|| false);
    let decided = unstopped.check(0, &tests[0], &o, &[], &roomy, Deadline::NONE);
    assert_eq!(decided, Entailed::Yes);
}

/// Spec (`Batch::new`: the probes' inputs polled by the task's stop, a unit an expression,
/// axiom and test): 100,000 expressions are some 24 polls of the scan for their names, and a
/// stop at the 10th poll ends the batch inside it: with the stop, no poll after it, no
/// compile begun and no test probed.
#[test]
fn a_stop_inside_the_probes_inputs_ends_the_batch_before_its_compile() {
    let mut o = Ontology::default();
    for i in 0..100_000 {
        intern(&mut o, ClassExpr::Class(1_000 + i));
    }
    let c = intern(&mut o, ClassExpr::Class(1_000));
    o.axioms.push(Axiom::ClassAssertion(c, 1));
    let tests = [Test::Axiom(Axiom::ClassAssertion(c, 1))];
    let polls = std::cell::Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() >= 10
    };
    COMPILATIONS.set(0);
    let stopped = Batch::new(&mut o, &tests, None, &stop);
    assert_eq!(polls.get(), 10, "no poll after the stop");
    assert_eq!(COMPILATIONS.get(), 0, "no compile began");
    assert_eq!(stopped.stopped, Some(Stop::Cancelled));
    assert!(stopped.probes.iter().all(Option::is_none) && stopped.prepared.is_none());
}

/// Spec (`Batch::new`: the left-out sentence read on the build's poll, before the compile,
/// so a stop in it holds no program): with 200,000 diagnostics, a stop at the 120th poll
/// ends the batch with nothing left reserved from its envelope, wherever it falls.
#[test]
fn a_stop_in_the_left_out_scan_holds_no_program() {
    let mut o = Ontology::default();
    let c = intern(&mut o, ClassExpr::Class(7));
    o.axioms.push(Axiom::ClassAssertion(c, 1));
    o.diagnostics = (0..200_000)
        .map(|p| nrese_owl::Diagnostic::UndeclaredProperty {
            property: 10_000 + p,
        })
        .collect();
    let tests = [Test::Axiom(Axiom::ClassAssertion(c, 1))];
    let envelope = nrese_exec::Envelope::new(Some(1 << 30), None);
    let polls = std::cell::Cell::new(0);
    let stop = || {
        polls.set(polls.get() + 1);
        polls.get() >= 120
    };
    let stopped = Batch::new(&mut o, &tests, Some(&envelope), &stop);
    assert_eq!(stopped.stopped, Some(Stop::Cancelled));
    assert_eq!(polls.get(), 120, "no poll after the stop");
    assert_eq!(envelope.used(), 0, "nothing reserved");
}

/// `:a` (1) is a `C`, and the probe of that over the premise: entailed when it runs.
fn probed() -> (Batch, Ontology, [Test; 1]) {
    let mut o = Ontology::default();
    let c = intern(&mut o, ClassExpr::Class(7));
    o.axioms.push(Axiom::ClassAssertion(c, 1));
    let tests = [Test::Axiom(Axiom::ClassAssertion(c, 1))];
    let compiled = Batch::new(&mut o, &tests, None, &|| false);
    assert!(compiled.probes[0].is_some(), "the test has a probe");
    (compiled, o, tests)
}

/// Spec (`Batch::check`: decided before `deadline`): a probe that starts after the deadline
/// doesn't run on a time of its own from its start: it gives up at once.
#[test]
fn a_probe_that_starts_past_the_deadline_gives_up() {
    let (compiled, o, tests) = probed();
    let deadline = Deadline::after(Some(Duration::from_millis(50)));
    BEFORE_PROBE.set(Some(Box::new(|| {
        std::thread::sleep(Duration::from_millis(100));
    })));
    let found = compiled.check(0, &tests[0], &o, &[], &budget(), deadline);
    BEFORE_PROBE.set(None);
    assert!(
        matches!(&found, Entailed::Unknown(why) if why.starts_with("gave up")),
        "{found:?}"
    );
}

/// Spec (`Batch::check`: the deadline stops the work; a verdict found stands): a verdict the
/// probe has found stands, though the deadline passes before the check returns it.
#[test]
fn a_verdict_the_probe_found_stands_past_the_deadline() {
    let (compiled, o, tests) = probed();
    let deadline = Deadline::after(Some(Duration::from_millis(50)));
    AFTER_PROBE.set(Some(Box::new(|| {
        std::thread::sleep(Duration::from_millis(100));
    })));
    let found = compiled.check(0, &tests[0], &o, &[], &budget(), deadline);
    AFTER_PROBE.set(None);
    assert_eq!(found, Entailed::Yes);
}

/// Spec (as above: a verdict found within the deadline stands): a test the probe can't
/// express, decided by the scalar reduction well within a 300 ms deadline, keeps its verdict
/// though the scalar check's teardown then takes 600 ms.
#[test]
fn a_scalar_verdict_found_in_time_stands_however_long_its_teardown() {
    let mut o = Ontology::default();
    let a = intern(&mut o, ClassExpr::Class(1));
    let b = intern(&mut o, ClassExpr::Class(2));
    o.axioms.push(Axiom::SubClassOf(a, b));
    o.sources.push(Vec::new());
    let tests = [Test::Axiom(Axiom::SubClassOf(a, b))];
    let compiled = Batch::new(&mut o, &tests, None, &|| false);
    assert!(
        compiled.probes[0].is_none(),
        "the scalar reduction decides the test"
    );
    let timeout = Duration::from_millis(300);
    let deadline = Deadline::after(Some(timeout));
    let started = std::time::Instant::now();
    let decided = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = std::rc::Rc::clone(&decided);
    crate::dl::entailment::test_hooks::AFTER_SCALAR_DECISION.set(Some(Box::new(move || {
        seen.set(Some(started.elapsed()));
        std::thread::sleep(timeout * 2);
    })));
    let found = compiled.check(0, &tests[0], &o, &[100, 101, 102], &budget(), deadline);
    crate::dl::entailment::test_hooks::AFTER_SCALAR_DECISION.set(None);
    let decided = decided
        .get()
        .expect("the scalar check decided and reached the seam");
    assert!(decided < timeout / 2, "the check itself took {decided:?}");
    assert_eq!(found, Entailed::Yes, "decided after {decided:?}");
}

/// Spec (as above): a test the scalar reduction decides, its engine's verdict given well
/// within a 300 ms deadline, keeps its verdict though the engine's state then takes 600 ms
/// to be let go.
#[test]
fn a_scalar_verdict_found_in_time_stands_however_long_its_engine_takes_to_let_go() {
    let mut o = Ontology::default();
    let a = intern(&mut o, ClassExpr::Class(1));
    let b = intern(&mut o, ClassExpr::Class(2));
    o.axioms.push(Axiom::SubClassOf(a, b));
    o.sources.push(Vec::new());
    let tests = [Test::Axiom(Axiom::SubClassOf(a, b))];
    let compiled = Batch::new(&mut o, &tests, None, &|| false);
    assert!(
        compiled.probes[0].is_none(),
        "the scalar reduction decides the test"
    );
    let timeout = Duration::from_millis(300);
    let deadline = Deadline::after(Some(timeout));
    let started = std::time::Instant::now();
    let decided = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = std::rc::Rc::clone(&decided);
    crate::dl::consistency::AFTER_ENGINE_VERDICT.set(Some(Box::new(move || {
        seen.set(Some(started.elapsed()));
        std::thread::sleep(timeout * 2);
    })));
    let found = compiled.check(0, &tests[0], &o, &[100, 101, 102], &budget(), deadline);
    crate::dl::consistency::AFTER_ENGINE_VERDICT.set(None);
    let decided = decided
        .get()
        .expect("the engine gave its verdict and reached the seam");
    assert!(decided < timeout / 2, "the engine took {decided:?}");
    assert_eq!(found, Entailed::Yes, "decided after {decided:?}");
}

#[test]
fn transitive_role_values_use_the_existing_non_simple_role_normalisation() {
    let mut o = Ontology {
        axioms: vec![
            Axiom::ObjectCharacteristic(nrese_owl::Characteristic::Transitive, ObjProp::Named(7)),
            Axiom::ObjectPropertyAssertion(7, 1, 2),
            Axiom::ObjectPropertyAssertion(7, 2, 3),
        ],
        ..Ontology::default()
    };
    let tests = [
        Test::Axiom(Axiom::ObjectPropertyAssertion(7, 1, 3)),
        Test::Axiom(Axiom::ObjectPropertyAssertion(7, 3, 1)),
    ];
    let compiled = Batch::new(&mut o, &tests, None, &|| false);
    assert_eq!(
        compiled.check(0, &tests[0], &o, &[], &budget(), Deadline::NONE),
        Entailed::Yes
    );
    assert_eq!(
        compiled.check(1, &tests[1], &o, &[], &budget(), Deadline::NONE),
        Entailed::No
    );
}
