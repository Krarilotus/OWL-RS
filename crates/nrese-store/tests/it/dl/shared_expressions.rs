//! A class expression shared along every path of a DAG: each level reuses the one below
//! twice, so 40 levels hold 81 expressions but about 2^40 paths. Spec
//! (reasoning-semantics.md, budgets): every DL task has `dl.timeout`, and a spent
//! budget gives no wrong label; a commit's undecided check accepts the commit, its
//! status `unknown`. Each answer comes within twice the `dl.timeout`, the task's own work
//! and its polls' latency together (a commit has a coarser limit, `COMMIT_GUARD`); each
//! test waits 20 s for it on its own thread, so a stall fails rather than hangs.

use std::fmt::Write;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nrese_store::DlConfig;
use nrese_store::dl::entailment::Entailed;

use super::entailment::turtle;
use super::{insert, pipeline_with};

const WATCHDOG: Duration = Duration::from_secs(20);

/// `:C rdfs:subClassOf _:b40`, where `_:bi` is `_:b(i-1) ⊓ ∃:p._:b(i-1)`.
fn class_dag() -> String {
    let mut class = String::from(
        ":p a owl:ObjectProperty . :C a owl:Class . :D a owl:Class .
         _:b0 a owl:Class ; owl:complementOf :D .",
    );
    for i in 1..=40 {
        let prev = i - 1;
        write!(
            class,
            " _:b{i} a owl:Class ; owl:intersectionOf ( _:b{prev} _:c{i} ) .
              _:c{i} a owl:Restriction ; owl:onProperty :p ; owl:someValuesFrom _:b{prev} ."
        )
        .unwrap();
    }
    class.push_str(" :C rdfs:subClassOf _:b40 .");
    class
}

const TIMEOUT: Duration = Duration::from_secs(1);

fn one_second() -> DlConfig {
    DlConfig {
        timeout: Some(TIMEOUT),
        ..DlConfig::default()
    }
}

/// Runs `task` on its own thread; its result, or `None` past the watchdog (the thread
/// is left running).
fn within_watchdog<T: Send + 'static>(task: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        send.send(task()).ok();
    });
    receive.recv_timeout(WATCHDOG).ok()
}

/// `request`'s answer and how long it took.
fn timed<T>(request: impl FnOnce() -> T) -> (T, Duration) {
    let started = Instant::now();
    let answer = request();
    (answer, started.elapsed())
}

/// Admission of a conclusion holding the DAG answers within twice the `dl.timeout`:
/// not entailed, or unknown for its time limit.
#[test]
fn admitting_a_shared_class_expression_dag_stays_within_the_deadline() {
    let answer = within_watchdog(|| {
        let dl = pipeline_with(one_second());
        insert(&dl, ":A a owl:Class . :a a :A .").expect("premise");
        let conclusion = turtle(&class_dag());
        timed(|| {
            dl.store()
                .entails_dl(&conclusion)
                .expect("entails_dl")
                .answer
        })
    });
    let Some((answer, took)) = answer else {
        panic!("no answer within {WATCHDOG:?} under a one-second dl.timeout");
    };
    assert!(took <= 2 * TIMEOUT, "answered in {took:?}: {answer:?}");
    assert!(
        !matches!(&answer, Entailed::Unknown(why) if !why.contains("time") && !why.contains("dl.timeout")),
        "{answer:?}"
    );
    // Every `_:bi` is within `_:b0`, `¬:D`. The premise says nothing of `:C` and `:D`: with
    // `:a` in both, it holds and `:C` is not within `_:b40`.
    assert!(!matches!(answer, Entailed::Yes), "{answer:?}");
}

/// A write of the DAG under `owl2-dl` reaches the commit's consistency check, which
/// decides or leaves the status `unknown` within its time limit: either way the commit
/// is accepted (the DAG is satisfiable). The clock, `COMMIT_GUARD`, only catches a commit
/// that runs far past the `dl.timeout`.
#[test]
fn storing_a_shared_class_expression_dag_stays_within_the_deadline() {
    let committed = within_watchdog(|| {
        let dl = pipeline_with(one_second());
        let data = format!(":a a :C . {}", class_dag());
        timed(|| insert(&dl, &data).map_err(|e| format!("{e:?}")))
    });
    let Some((committed, took)) = committed else {
        panic!("no commit within {WATCHDOG:?} under a one-second dl.timeout");
    };
    assert!(committed.is_ok(), "{committed:?}");
    assert!(took <= COMMIT_GUARD, "committed in {took:?}");
}

/// `:C rdfs:subClassOf _:b40`, where `_:bi` is `_:b(i-1) ∘ (_:b(i-1) ∘ :Ai)` for `∘` the
/// union (`owl:unionOf`) or the intersection (`owl:intersectionOf`).
fn set_dag(set: &str) -> String {
    let mut class =
        String::from(":C a owl:Class . :D a owl:Class . _:b0 a owl:Class ; owl:complementOf :D .");
    for i in 1..=40 {
        let prev = i - 1;
        write!(
            class,
            " :A{i} a owl:Class .
              _:b{i} a owl:Class ; {set} ( _:b{prev} _:c{i} ) .
              _:c{i} a owl:Class ; {set} ( _:b{prev} :A{i} ) ."
        )
        .unwrap();
    }
    class.push_str(" :C rdfs:subClassOf _:b40 .");
    class
}

/// `:dp`'s range and `:C ⊑ ∃:dp._:d40`, where `_:di` is `_:d(i-1) ∩ (_:d(i-1) ∩
/// xsd:integer)` and `_:d0` is `xsd:integer`.
fn range_dag() -> String {
    let mut data = String::from(
        ":dp a owl:DatatypeProperty . :C a owl:Class .
         _:d0 a rdfs:Datatype ; owl:intersectionOf ( xsd:integer ) .",
    );
    for i in 1..=40 {
        let prev = i - 1;
        write!(
            data,
            " _:d{i} a rdfs:Datatype ; owl:intersectionOf ( _:d{prev} _:e{i} ) .
              _:e{i} a rdfs:Datatype ; owl:intersectionOf ( _:d{prev} xsd:integer ) ."
        )
        .unwrap();
    }
    data.push_str(
        " :dp rdfs:range _:d40 .
          :C rdfs:subClassOf [ a owl:Restriction ; owl:onProperty :dp ; owl:someValuesFrom _:d40 ] .",
    );
    data
}

/// `:C ⊑ ¬{:i1, …, :i2000}`: an enumeration under a complement.
fn wide_negative_enumeration() -> String {
    // Wide for the DL path; the members' list is also grounded by the RL rules, whose
    // cost the DL budgets don't bound.
    let members: String = (1..=2_000).map(|i| format!(" :i{i}")).collect();
    format!(
        ":C a owl:Class .
         :C rdfs:subClassOf [ a owl:Class ; owl:complementOf [ a owl:Class ; owl:oneOf ({members} ) ] ] ."
    )
}

/// Coarse: a commit's wall time holds the RL grounding, which the DL budgets don't bound,
/// and the machine's load.
const COMMIT_GUARD: Duration = Duration::from_secs(5);

/// `data` with `:a a :C` stored under `owl2-dl`: accepted (each is satisfiable),
/// grounding the whole store at most once on its way: the expression's members are read
/// with that grounding, never by grounding again. The write program's metrics count those
/// groundings whatever the machine's speed: only the commit's, not the preparation's in
/// the background, and none where the commit needs no whole-store grounding. The clock
/// beside the count, `COMMIT_GUARD`, only catches a commit that runs far past the
/// `dl.timeout`.
fn assert_stored_in_time(what: &str, data: String) {
    let committed = within_watchdog(move || {
        let dl = pipeline_with(one_second());
        let data = format!(":a a :C . {data}");
        let (committed, took) = timed(|| insert(&dl, &data).map_err(|e| format!("{e:?}")));
        let (_, _, groundings) = dl.write_program_metrics();
        (committed, took, groundings)
    });
    let Some((committed, took, groundings)) = committed else {
        panic!("{what}: no commit within {WATCHDOG:?} under a one-second dl.timeout");
    };
    assert!(committed.is_ok(), "{what}: {committed:?}");
    assert!(
        groundings <= 1,
        "{what}: {groundings} whole-store groundings on the commit path"
    );
    assert!(took <= COMMIT_GUARD, "{what}: committed in {took:?}");
}

/// A union shared along every path is flattened once per expression.
#[test]
fn storing_a_shared_union_dag_stays_within_the_deadline() {
    assert_stored_in_time("union", set_dag("owl:unionOf"));
}

/// An intersection shared along every path is split into conjuncts once per expression.
#[test]
fn storing_a_shared_intersection_dag_stays_within_the_deadline() {
    assert_stored_in_time("intersection", set_dag("owl:intersectionOf"));
}

/// A data range shared along every path is decided once per range.
#[test]
fn storing_a_shared_data_range_dag_stays_within_the_deadline() {
    assert_stored_in_time("data range", range_dag());
}

/// A complement of a wide enumeration is as much work as its members, and polled so.
#[test]
fn storing_a_wide_enumeration_in_negative_position_stays_within_the_deadline() {
    assert_stored_in_time("enumeration", wide_negative_enumeration());
}

/// `:C rdfs:subClassOf _:d40`, where `_:di` is `(:Ai ⊔ _:d(i-1)) ⊓ (:Bi ⊔ _:d(i-1))` and
/// `_:d0` is `:D`: unions under intersections, each level shared by both of the next.
fn mixed_dag() -> String {
    let mut class = String::from(":C a owl:Class . :D a owl:Class .");
    let mut prev = String::from(":D");
    for i in 1..=40 {
        write!(
            class,
            " :A{i} a owl:Class . :B{i} a owl:Class .
              _:d{i} a owl:Class ; owl:intersectionOf ( _:a{i} _:b{i} ) .
              _:a{i} a owl:Class ; owl:unionOf ( :A{i} {prev} ) .
              _:b{i} a owl:Class ; owl:unionOf ( :B{i} {prev} ) ."
        )
        .unwrap();
        prev = format!("_:d{i}");
    }
    class.push_str(" :C rdfs:subClassOf _:d40 .");
    class
}

/// Under the mixed DAG, `:C ⊑ :D ⊔ :A1 ⊔ … ⊔ :A40` (outside every `:Ai`, `:C` is in each
/// level below, down to `:D`): decided `Yes` within twice the `dl.timeout`. Distributing
/// the levels' unions over their intersections would double the GCIs at each level.
#[test]
fn a_mixed_union_and_intersection_dag_is_decided_within_the_deadline() {
    let answer = within_watchdog(|| {
        let dl = pipeline_with(one_second());
        insert(&dl, &format!(":a a :C . {}", mixed_dag())).expect("premise");
        let union: String = (1..=40).map(|i| format!(" :A{i}")).collect();
        let conclusion = turtle(&format!(
            ":C rdfs:subClassOf [ a owl:Class ; owl:unionOf ( :D{union} ) ] ."
        ));
        timed(|| {
            dl.store()
                .entails_dl(&conclusion)
                .expect("entails_dl")
                .answer
        })
    });
    let Some((answer, took)) = answer else {
        panic!("no answer within {WATCHDOG:?} under a one-second dl.timeout");
    };
    assert!(took <= 2 * TIMEOUT, "answered in {took:?}: {answer:?}");
    assert!(matches!(answer, Entailed::Yes), "{answer:?}");
}

/// Admission of a conclusion holding the shared union answers within twice the
/// `dl.timeout`: not entailed, or unknown for its time limit.
#[test]
fn admitting_a_shared_union_dag_stays_within_the_deadline() {
    let answer = within_watchdog(|| {
        let dl = pipeline_with(one_second());
        insert(&dl, ":A a owl:Class . :a a :A .").expect("premise");
        let conclusion = turtle(&set_dag("owl:unionOf"));
        timed(|| {
            dl.store()
                .entails_dl(&conclusion)
                .expect("entails_dl")
                .answer
        })
    });
    let Some((answer, took)) = answer else {
        panic!("no answer within {WATCHDOG:?} under a one-second dl.timeout");
    };
    assert!(took <= 2 * TIMEOUT, "answered in {took:?}: {answer:?}");
    assert!(
        !matches!(&answer, Entailed::Unknown(why) if !why.contains("time") && !why.contains("dl.timeout")),
        "{answer:?}"
    );
    // `_:b40` is `¬:D ⊔ :A1 ⊔ … ⊔ :A40`. The premise says nothing of these classes: with
    // `:a` in `:C` and `:D` and in no `:Ai`, it holds and `:C` is not within `_:b40`.
    assert!(!matches!(answer, Entailed::Yes), "{answer:?}");
}
