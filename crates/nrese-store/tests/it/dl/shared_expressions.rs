//! A class expression shared along every path of a DAG: each level reuses the one below
//! twice, so 40 levels hold 81 expressions but about 2^40 paths. Spec
//! (reasoning-semantics.md, budgets): every DL task has `dl.timeout`, and a spent
//! budget gives no wrong label; a commit's undecided check accepts the commit, its
//! status `unknown`. Each answer comes within twice the `dl.timeout`, the task's own work
//! and its polls' latency together; each test waits 20 s for it on its own thread, so a
//! stall fails rather than hangs.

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

/// Admission of a conclusion holding the DAG answers within twice the `dl.timeout`,
/// decided or unknown for its time limit.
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
}

/// A write of the DAG under `owl2-dl` reaches the commit's consistency check, which
/// decides or leaves the status `unknown` within its time limit: either way the commit
/// is accepted (the DAG is satisfiable), within twice the `dl.timeout`.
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
    assert!(took <= 2 * TIMEOUT, "committed in {took:?}");
}
