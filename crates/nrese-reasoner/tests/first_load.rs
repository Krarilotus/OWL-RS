//! A first load is materialised once (`engine::maintain`), and its verdict and stack are the
//! delta executor's: every equality mode and plan reports the same violations and keeps the
//! recomputed stack, and a violation the axioms had before stays tolerated.
//! Both failed with the closure's own violations.

use nrese_engine::{Engine, EngineConfig, QuadPattern, ReadModel};
use nrese_rdf_io::{RdfFormat, RdfParser};
use nrese_reasoner::{
    delta::policy::Plan,
    engine::{Program, maintain, materialise},
    rulesets::Ruleset,
};

const PREFIX: &str = "@prefix ex: <http://example.com/> . @prefix owl: <http://www.w3.org/2002/07/owl#> . @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> . @prefix xsd: <http://www.w3.org/2001/XMLSchema#> . ";

/// Each fixture under every equality mode and plan: the same violations and diagnostics,
/// and the recomputed stack where it commits. Where the stack holds every identity, the
/// cheapest plan materialises the load once, a literal's conclusion included (it ran the batch, dropped it and ran the delta
/// executor).
#[test]
fn a_first_load_reports_what_every_plan_reports() {
    let fixtures = [
        (
            "functional-literals",
            "ex:age a owl:FunctionalProperty . ex:a ex:age 42, 43 .",
        ),
        (
            "datatype-range",
            "ex:age rdfs:range xsd:nonNegativeInteger . ex:a ex:age -1 .",
        ),
        (
            "aliased-disjoint",
            "ex:C owl:disjointWith ex:D . ex:a a ex:C, ex:D ; owl:sameAs ex:b .",
        ),
        (
            "same-different",
            "ex:a owl:sameAs ex:b ; owl:differentFrom ex:b .",
        ),
        (
            "all-different",
            "[] a owl:AllDifferent ; owl:distinctMembers (ex:a ex:b) . ex:a owl:sameAs ex:b .",
        ),
        ("malformed-list", "ex:C owl:intersectionOf (ex:D ex:E) ."),
    ];
    let mut failures = Vec::new();
    for representatives in [false, true] {
        for compact in [false, true] {
            if compact && !representatives {
                continue;
            }
            for (name, data) in fixtures {
                let mut outcomes = Vec::new();
                for plan in [
                    None,
                    Some(Plan::Dred),
                    Some(Plan::Recompute),
                    Some(Plan::Rebuild),
                ] {
                    let engine = Engine::new(EngineConfig {
                        background_maintenance: false,
                        ..EngineConfig::default()
                    })
                    .unwrap();
                    let mut tx = engine.transaction();
                    let program = Program::compile(&Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
                        .by_representatives(representatives)
                        .storing_representatives(compact)
                        .maintaining_by(plan);
                    if compact {
                        tx.read_equality_as(Some(
                            tx.intern(
                                nrese_rdf::NamedNodeRef::new_unchecked(
                                    "http://www.w3.org/2002/07/owl#sameAs",
                                )
                                .into(),
                            ),
                        ));
                    }
                    let text = format!("{PREFIX}{data}");
                    for quad in
                        RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes())
                    {
                        tx.insert(quad.unwrap().as_ref());
                    }
                    let done = maintain(&program, None, &mut tx, &|| false).unwrap();
                    if plan.is_none() && !compact {
                        assert_eq!(
                            done.work.plan,
                            Plan::Rebuild,
                            "{name} reps={representatives}: a first load is materialised once"
                        );
                    }
                    let mut violations = done
                        .violations
                        .iter()
                        .map(|(rule, bindings)| format!("{rule}:{bindings:?}"))
                        .collect::<Vec<_>>();
                    violations.sort();
                    let diagnostics = format!("{:?}", done.diagnostics);
                    outcomes.push((violations, diagnostics));
                    if done.violations.consistent() {
                        tx.commit().unwrap();
                        let snapshot = engine.snapshot();
                        let stored: std::collections::HashSet<_> = snapshot
                            .stored()
                            .quads_for_pattern_in(ReadModel::Inferred, &QuadPattern::all())
                            .map(nrese_engine::EncodedTriple::from)
                            .collect();
                        let fresh: std::collections::HashSet<_> = materialise(&program, &snapshot)
                            .inferred
                            .into_iter()
                            .filter(|t| {
                                !snapshot.contains_in(ReadModel::Asserted, &t.in_default_graph())
                            })
                            .collect();
                        assert_eq!(
                            stored, fresh,
                            "stack: {name} reps={representatives} compact={compact} plan={plan:?}"
                        );
                    }
                }
                if outcomes.iter().any(|o| o != &outcomes[0]) {
                    failures.push(format!(
                        "{name} reps={representatives} compact={compact}: {outcomes:?}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A first load's report fits wherever the delta executor's own fits: the batch's report
/// is let go before the introduced-only one takes the same budget (both were
/// held, and the report refused where the delta's was complete, losing its bindings). The
/// limit is measured, not picked: the delta executor's peak on the same load.
#[test]
fn a_first_loads_report_fits_the_budget_the_deltas_fits() {
    use nrese_exec::Budget;
    use nrese_reasoner::engine::maintain_within;
    let load: String = (0..200)
        .map(|i| format!("ex:i{i} a owl:Nothing . "))
        .collect();
    let run = |plan: Option<Plan>, budget: &std::sync::Arc<Budget>| {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program =
            Program::compile(&Ruleset::Owl2Rl.into(), &|t| tx.intern(t)).maintaining_by(plan);
        let text = format!("{PREFIX}{load}");
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        let done = maintain_within(&program, None, &mut tx, &|| false, budget).unwrap();
        let listed: Vec<String> = done
            .violations
            .iter()
            .map(|(rule, bindings)| format!("{rule}:{bindings:?}"))
            .collect();
        (done.work.plan, done.violations.complete(), listed)
    };
    let measured = std::sync::Arc::new(Budget::new(usize::MAX));
    let (plan, complete, delta) = run(Some(Plan::Dred), &measured);
    assert_ne!(plan, Plan::Rebuild, "the control takes the delta executor");
    assert!(
        complete && delta.len() >= 200,
        "the delta's report: {}",
        delta.len()
    );
    let limit = measured.peak();
    assert!(limit > 0, "the delta's report is charged");
    let (plan, complete, first_load) = run(None, &std::sync::Arc::new(Budget::new(limit)));
    assert_eq!(plan, Plan::Rebuild, "the first load is materialised once");
    assert!(
        complete,
        "the first load's report refused at the delta's own peak ({limit} bytes)"
    );
    assert_eq!(first_load, delta, "the same violations, bindings included");
}

/// A first load whose caller uses the rebuild's report (`maintain_with`'s
/// `uses_rebuilt_report`, as a store assessed consistent does) holds that one report: it lists
/// the delta executor's violations, the rules' and the datatype checks', bindings included,
/// and the operation's peak is no higher than the delta's own on the same load. Holding an
/// introduced-only report, or a second datatype section, beside it raised the peak.
#[test]
fn a_first_load_judged_by_its_rebuild_holds_one_report() {
    use nrese_exec::Budget;
    use nrese_reasoner::engine::maintain_with;
    use nrese_reasoner::eval::OperationStop;
    let load: String = (0..200)
        .map(|i| format!("ex:i{i} a owl:Nothing . ex:i{i} ex:age -{} . ", i + 1))
        .chain(["ex:age rdfs:range xsd:nonNegativeInteger . ".to_owned()])
        .collect();
    let run = |plan: Option<Plan>, uses_rebuilt_report: bool, budget: &std::sync::Arc<Budget>| {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let mut tx = engine.transaction();
        let program =
            Program::compile(&Ruleset::Owl2Rl.into(), &|t| tx.intern(t)).maintaining_by(plan);
        let text = format!("{PREFIX}{load}");
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        let stop = OperationStop::new(&|| false);
        let mut done =
            maintain_with(&program, None, &mut tx, &stop, budget, uses_rebuilt_report).unwrap();
        let report = match uses_rebuilt_report {
            true => done
                .rebuilt_violations
                .take()
                .expect("the rebuild's report"),
            false => std::mem::take(&mut done.violations),
        };
        let listed: Vec<String> = report
            .iter()
            .map(|(rule, bindings)| format!("{rule}:{bindings:?}"))
            .collect();
        (done.work.plan, report.complete(), listed)
    };
    let delta_peak = std::sync::Arc::new(Budget::new(usize::MAX));
    let (plan, complete, delta) = run(Some(Plan::Dred), false, &delta_peak);
    assert_ne!(plan, Plan::Rebuild, "the control takes the delta executor");
    let datatype = delta.iter().filter(|v| v.starts_with("dt-")).count();
    assert!(
        complete && datatype >= 200 && delta.len() - datatype >= 200,
        "the delta's report, the rules' and the datatype checks': {delta:?}"
    );
    let judged_peak = std::sync::Arc::new(Budget::new(usize::MAX));
    let (plan, complete, judged) = run(None, true, &judged_peak);
    assert_eq!(plan, Plan::Rebuild, "the first load is materialised once");
    assert!(complete);
    assert_eq!(judged, delta, "the same violations, bindings included");
    println!(
        "peaks: {} bytes judged by the rebuild, {} the delta's",
        judged_peak.peak(),
        delta_peak.peak()
    );
    assert!(
        judged_peak.peak() <= delta_peak.peak(),
        "one report held: {} bytes at the peak, the delta's {}",
        judged_peak.peak(),
        delta_peak.peak()
    );
}

/// A user rule's fact makes the empty state inconsistent; an unrelated insert introduces
/// nothing and is reported as the delta reports it.
#[test]
fn a_first_load_tolerates_a_violation_the_axioms_had_before() {
    use nrese_reasoner::{RuleProgram, UserRules};
    let user = std::sync::Arc::new(
        UserRules::n3("axiom.n3", format!("{PREFIX}ex:old a owl:Nothing .")).unwrap(),
    );
    let rules = RuleProgram::new(Some(Ruleset::Owl2Rl), Some(user)).unwrap();
    let mut outcomes = Vec::new();
    for plan in [None, Some(Plan::Dred)] {
        let engine = Engine::new(EngineConfig {
            background_maintenance: false,
            ..EngineConfig::default()
        })
        .unwrap();
        let tx = engine.transaction();
        let program = Program::compile(&rules, &|t| tx.intern(t)).maintaining_by(plan);
        drop(tx);
        let remat = engine.rematerialisation();
        let closure = materialise(&program, remat.base());
        assert!(
            !closure.violations.consistent(),
            "preexisting axiom violation"
        );
        remat.finish(closure.inferred).unwrap();
        assert_eq!(engine.snapshot().len_in(ReadModel::Asserted), 0);
        let ground = program.ground_program(&engine.snapshot());
        let mut tx = engine.transaction();
        for quad in RdfParser::from_format(RdfFormat::Turtle)
            .for_reader(format!("{PREFIX}ex:new ex:p ex:o .").as_bytes())
        {
            tx.insert(quad.unwrap().as_ref());
        }
        let done = maintain(&program, Some(&ground), &mut tx, &|| false).unwrap();
        outcomes.push(
            done.violations
                .iter()
                .map(|(rule, bindings)| format!("{rule}:{bindings:?}"))
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(
        outcomes[0], outcomes[1],
        "first load must keep introduced-only verdicts"
    );
}

/// Spec: docs/spec/reasoning-semantics.md, the `owl2-ql` row: the rules read an annotation
/// property's statements as any property's. When a first load declares `ex:note` an
/// annotation property and uses it on a self-edge, a user axiom that typed it irreflexive
/// before the load makes the load clash. A valid warm cache on that base must give the same
/// verdict as a cold one.
#[test]
fn a_ql_first_load_judges_an_annotation_propertys_self_edge_alike_with_a_warm_cache() {
    use nrese_reasoner::{RuleProgram, UserRules};
    let user = std::sync::Arc::new(
        UserRules::n3(
            "axiom.n3",
            format!("{PREFIX}ex:note a owl:IrreflexiveProperty ."),
        )
        .unwrap(),
    );
    let rules = RuleProgram::new(Some(Ruleset::Owl2Ql), Some(user))
        .unwrap()
        .with_closure_denials(true);
    let engine = Engine::new(EngineConfig {
        background_maintenance: false,
        ..EngineConfig::default()
    })
    .unwrap();
    let tx = engine.transaction();
    let program = Program::compile(&rules, &|term| tx.intern(term));
    drop(tx);
    let remat = engine.rematerialisation();
    let closure = materialise(&program, remat.base());
    remat.finish(closure.inferred).unwrap();
    let base = engine.snapshot();
    assert_eq!(base.len_in(ReadModel::Asserted), 0);
    let ground = program.ground_program(&base);
    let load = format!("{PREFIX}ex:note a owl:AnnotationProperty . ex:x ex:note ex:x .");
    for (case, cache) in [("cold", None), ("warm", Some(&ground))] {
        let mut tx = engine.transaction();
        for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(load.as_bytes()) {
            tx.insert(quad.unwrap().as_ref());
        }
        let done = maintain(&program, cache, &mut tx, &|| false).unwrap();
        assert!(
            !done.violations.consistent(),
            "{case} cache: the irreflexive annotation property's self-edge must clash"
        );
    }
}

/// The same for a conclusion no store holds: an axiom's literal outside its range
/// (`-1 a xsd:nonNegativeInteger`) is old, so an unrelated insert doesn't report its
/// `dt-not-type`, cached grounding or not, in both non-compact equality modes.
#[test]
fn a_first_load_tolerates_a_datatype_violation_the_axioms_had_before() {
    use nrese_reasoner::{RuleProgram, UserRules};
    let user = std::sync::Arc::new(
        UserRules::n3(
            "old-datatype.n3",
            format!("{PREFIX}ex:age rdfs:range xsd:nonNegativeInteger . ex:old ex:age -1 ."),
        )
        .unwrap(),
    );
    let rules = RuleProgram::new(Some(Ruleset::Owl2Rl), Some(user)).unwrap();
    for representatives in [false, true] {
        for cached in [false, true] {
            let mut outcomes = Vec::new();
            for plan in [None, Some(Plan::Dred)] {
                let engine = Engine::new(EngineConfig {
                    background_maintenance: false,
                    ..EngineConfig::default()
                })
                .unwrap();
                let tx = engine.transaction();
                let program = Program::compile(&rules, &|t| tx.intern(t))
                    .by_representatives(representatives)
                    .storing_representatives(false)
                    .maintaining_by(plan);
                drop(tx);
                let remat = engine.rematerialisation();
                let closure = materialise(&program, remat.base());
                assert!(
                    closure
                        .violations
                        .iter()
                        .any(|(rule, _)| rule == "dt-not-type")
                );
                remat.finish(closure.inferred).unwrap();
                assert_eq!(engine.snapshot().len_in(ReadModel::Asserted), 0);
                let ground = program.ground_program(&engine.snapshot());
                let mut tx = engine.transaction();
                for quad in RdfParser::from_format(RdfFormat::Turtle)
                    .for_reader(format!("{PREFIX}ex:new ex:p ex:o .").as_bytes())
                {
                    tx.insert(quad.unwrap().as_ref());
                }
                let done =
                    maintain(&program, cached.then_some(&ground), &mut tx, &|| false).unwrap();
                let mut violations = done
                    .violations
                    .iter()
                    .map(|(rule, bindings)| format!("{rule}:{bindings:?}"))
                    .collect::<Vec<_>>();
                violations.sort();
                outcomes.push(violations);
            }
            assert!(outcomes[1].is_empty(), "DRed control: {outcomes:?}");
            assert_eq!(
                outcomes[0], outcomes[1],
                "introduced-only parity: representatives={representatives} cached={cached}"
            );
        }
    }
}

/// A new assertion that derives again a conclusion no store holds (`ex:new ex:age -1` beside
/// the axiom's `ex:old ex:age -1`): new to the delta, which reports its `dt-not-type`. Where
/// the axioms' own closure concludes such a fact, the load takes the delta executor, and the
/// verdicts agree.
#[test]
fn a_first_load_whose_axioms_conclude_an_unstorable_fact_takes_the_delta() {
    use nrese_reasoner::{RuleProgram, UserRules};
    let user = std::sync::Arc::new(
        UserRules::n3(
            "old-datatype.n3",
            format!("{PREFIX}ex:age rdfs:range xsd:nonNegativeInteger . ex:old ex:age -1 ."),
        )
        .unwrap(),
    );
    let rules = RuleProgram::new(Some(Ruleset::Owl2Rl), Some(user)).unwrap();
    for representatives in [false, true] {
        for cached in [false, true] {
            let mut outcomes = Vec::new();
            for plan in [None, Some(Plan::Dred)] {
                let engine = Engine::new(EngineConfig {
                    background_maintenance: false,
                    ..EngineConfig::default()
                })
                .unwrap();
                let tx = engine.transaction();
                let program = Program::compile(&rules, &|t| tx.intern(t))
                    .by_representatives(representatives)
                    .storing_representatives(false)
                    .maintaining_by(plan);
                drop(tx);
                let remat = engine.rematerialisation();
                let closure = materialise(&program, remat.base());
                assert!(
                    closure
                        .violations
                        .iter()
                        .any(|(rule, _)| rule == "dt-not-type")
                );
                remat.finish(closure.inferred).unwrap();
                assert_eq!(engine.snapshot().len_in(ReadModel::Asserted), 0);
                let ground = program.ground_program(&engine.snapshot());
                let mut tx = engine.transaction();
                for quad in RdfParser::from_format(RdfFormat::Turtle)
                    .for_reader(format!("{PREFIX}ex:new ex:age -1 .").as_bytes())
                {
                    tx.insert(quad.unwrap().as_ref());
                }
                let done =
                    maintain(&program, cached.then_some(&ground), &mut tx, &|| false).unwrap();
                if plan.is_none() {
                    assert_ne!(
                        done.work.plan,
                        Plan::Rebuild,
                        "a literal's conclusion takes the delta"
                    );
                }
                let mut violations = done
                    .violations
                    .iter()
                    .map(|(rule, bindings)| format!("{rule}:{bindings:?}"))
                    .collect::<Vec<_>>();
                violations.sort();
                outcomes.push(violations);
            }
            assert!(
                outcomes[1].iter().any(|v| v.starts_with("dt-not-type:")),
                "DRed must report the new derivation: {outcomes:?}"
            );
            assert_eq!(
                outcomes[0], outcomes[1],
                "introduced-only parity: representatives={representatives} cached={cached}"
            );
        }
    }
}

/// A first load holding an `owl:AllDisjointClasses` list past the cap, with `ex:x` in two of
/// its classes, reports `cax-adc` under every plan, by replication and by representatives.
/// Spec: `docs/spec/reasoning-semantics.md`, past the cap a list's clash checks are also read
/// from the list as written; this file's first test, a first load's verdict is the delta
/// executor's. The list has 101 cells; seven of them have a second member through `ex:alt
/// rdfs:subPropertyOf rdf:first`, so the closure gives it 128 member sequences. Where the plan
/// lets a first load be materialised once (none, or `Rebuild`), the report is the one the
/// introduced violations give (`maintain`: the caller doesn't use the rebuild's own).
#[test]
fn a_first_load_checks_a_list_past_the_cap_as_written() {
    let mut data = String::from(
        "@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> . \
         ex:alt rdfs:subPropertyOf rdf:first . \
         [] a owl:AllDisjointClasses ; owl:members ex:l1 . ex:x a ex:P1 , ex:P2 . ",
    );
    for i in 1..=101 {
        let rest = match i {
            101 => "rdf:nil".to_owned(),
            _ => format!("ex:l{}", i + 1),
        };
        data.push_str(&format!("ex:l{i} rdf:first ex:P{i} ; rdf:rest {rest} . "));
        if i > 94 {
            data.push_str(&format!("ex:l{i} ex:alt ex:Q{i} . "));
        }
    }
    let mut missed = Vec::new();
    let mut plans = Vec::new();
    for representatives in [false, true] {
        for plan in [
            None,
            Some(Plan::Dred),
            Some(Plan::Recompute),
            Some(Plan::Rebuild),
        ] {
            let engine = Engine::new(EngineConfig {
                background_maintenance: false,
                ..EngineConfig::default()
            })
            .unwrap();
            let mut tx = engine.transaction();
            let program = Program::compile(&Ruleset::Owl2Rl.into(), &|t| tx.intern(t))
                .by_representatives(representatives)
                .maintaining_by(plan);
            let text = format!("{PREFIX}{data}");
            for quad in RdfParser::from_format(RdfFormat::Turtle).for_reader(text.as_bytes()) {
                tx.insert(quad.unwrap().as_ref());
            }
            let done = maintain(&program, None, &mut tx, &|| false).unwrap();
            let case = format!("reps={representatives} plan={plan:?}");
            if !done.violations.iter().any(|(rule, _)| rule == "cax-adc") {
                missed.push(format!(
                    "{case}: {:?}",
                    done.violations.iter().collect::<Vec<_>>()
                ));
            }
            if matches!(plan, None | Some(Plan::Rebuild)) {
                plans.push((case, done.work.plan));
            }
        }
    }
    assert!(
        missed.is_empty(),
        "each first load reports cax-adc: {missed:#?}"
    );
    assert!(
        plans.iter().all(|(_, plan)| *plan == Plan::Rebuild),
        "a first load is materialised once: {plans:?}"
    );
}
