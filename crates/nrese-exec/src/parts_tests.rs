//! Spec (the module, and `docs/limits.md`, "Memory and stopping"): a parallel operator's parts
//! are refused only where they are refused run one at a time in index order; letting go undoes
//! their rows; nothing stays charged after either outcome; cancellation wins; a refusal by a
//! level shared between queries is final.
//!
//! The parts here have fixed charge traces: part `j` charges its peak `H_j` at once, gives
//! back all but `R_j` and keeps `R_j` with its output until the operator's caller drops it.
//! Run one at a time in index order, part `j` then finds `R_0 + … + R_(j-1)` held: it answers
//! where that and `H_j` fit the limit. A forced order runs the parallel phase's parts one after
//! another in that order, which makes every order of two and three parts a schedule to test.

use super::order::force;
use super::*;
use crate::{Budget, Envelope, Reservation, SharedBudget};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

/// A part's charge trace: its peak above what it finds, and what it keeps.
#[derive(Clone, Copy, Debug)]
struct Trace {
    peak: usize,
    kept: usize,
    rows: usize,
}

const fn trace(peak: usize, kept: usize, rows: usize) -> Trace {
    Trace { peak, kept, rows }
}

/// Whether `traces` answer under `limit`, run one after another in `order`: a part that is
/// refused holds nothing after, and the parts after it find what the others kept.
fn answers_in(traces: &[Trace], order: &[usize], limit: usize) -> bool {
    let mut held = 0;
    let mut answered = true;
    for &j in order {
        if held + traces[j].peak <= limit {
            held += traces[j].kept;
        } else {
            answered = false;
        }
    }
    answered
}

/// What one run of the parts gave: per part, how often it ran and what its row counts
/// returned in its last run; the answer's kept bytes per part in order, or the stop.
struct Outcome {
    runs: Vec<usize>,
    seen_rows: Vec<usize>,
    answer: Result<Vec<usize>, PartStop>,
    rows_after: usize,
    used_after: usize,
}

/// `traces` through [`Parts::run`] on `budget`, the parallel phase in `order`; part `stop`
/// (if any) ends with that stop instead of its trace.
fn run(
    budget: &Budget,
    traces: &[Trace],
    order: &[usize],
    stop: Option<(usize, PartStop)>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Outcome {
    let runs: Vec<AtomicUsize> = traces.iter().map(|_| AtomicUsize::new(0)).collect();
    let seen = Mutex::new(vec![0; traces.len()]);
    let parts = Parts::new(traces.len(), budget, cancelled);
    force(Some(order.to_vec()));
    let answer = parts.run(|part| {
        let j = part.index();
        runs[j].fetch_add(1, Ordering::Relaxed);
        let rows = part.count_rows(traces[j].rows);
        seen.lock().unwrap()[j] = rows;
        if let Some((at, stop)) = stop
            && at == j
        {
            return Err(stop);
        }
        let mut held = Reservation::new(part.budget());
        held.charge(traces[j].peak)?;
        held.release(traces[j].peak - traces[j].kept);
        Ok(held)
    });
    force(None);
    let rows_after = parts.rows();
    let answer = answer.map(|kept| kept.iter().map(Reservation::bytes).collect());
    Outcome {
        runs: runs.iter().map(|n| n.load(Ordering::Relaxed)).collect(),
        seen_rows: seen.into_inner().unwrap(),
        answer,
        rows_after,
        used_after: budget.used(),
    }
}

/// Every order of `n` parts, for `n` of 2 and 3.
fn orders(n: usize) -> Vec<Vec<usize>> {
    match n {
        2 => vec![vec![0, 1], vec![1, 0]],
        3 => vec![
            vec![0, 1, 2],
            vec![0, 2, 1],
            vec![1, 0, 2],
            vec![1, 2, 0],
            vec![2, 0, 1],
            vec![2, 1, 0],
        ],
        _ => unreachable!(),
    }
}

/// Traces that refuse in some orders and not in others: a part that peaks high and keeps
/// little, one that keeps much, one between.
const TRACES: [Trace; 3] = [trace(60, 5, 3), trace(30, 25, 5), trace(40, 15, 7)];

/// Every list of two and three of [`TRACES`] (repeats included), every order of it, every
/// limit from 0 to 150 bytes.
fn cases() -> Vec<(Vec<Trace>, Vec<usize>, usize)> {
    let mut cases = Vec::new();
    for n in [2, 3] {
        for pick in 0..TRACES.len().pow(n as u32) {
            let traces: Vec<Trace> = (0..n)
                .map(|k| TRACES[pick / TRACES.len().pow(k as u32) % TRACES.len()])
                .collect();
            for order in orders(n) {
                for limit in 0..=150 {
                    cases.push((traces.clone(), order.clone(), limit));
                }
            }
        }
    }
    cases
}

const NEVER: &(dyn Fn() -> bool + Sync) = &|| false;

/// The budgets the parts charge under `limit`: a root budget, which the parallel phase
/// charges too, and an unlimited part of an envelope, beside which it charges one of its own
/// ([`Budget::unrecorded_beside`]); with the envelope.
fn budgets(limit: usize) -> (Envelope, [(&'static str, Budget); 2]) {
    let envelope = Envelope::new(Some(limit), None);
    let part = envelope.part();
    (envelope, [("a root", Budget::new(limit)), ("a part", part)])
}

/// Spec: refused only where the run one at a time in index order is refused, whatever the
/// order of the parallel phase; and answered there with every part's output, in index order.
#[test]
fn parts_are_refused_only_where_their_run_in_index_order_is() {
    let mut wrong = Vec::new();
    for (traces, order, limit) in cases() {
        let in_order: Vec<usize> = (0..traces.len()).collect();
        let serial = answers_in(&traces, &in_order, limit);
        let kept: Vec<usize> = traces.iter().map(|t| t.kept).collect();
        let (_envelope, budgets) = budgets(limit);
        for (kind, budget) in &budgets {
            let outcome = run(budget, &traces, &order, None, NEVER);
            match outcome.answer {
                Err(PartStop::Refused(_)) if !serial => {}
                Ok(answer) if answer == kept => {}
                other => wrong.push(format!(
                    "{kind}: {traces:?} in order {order:?} at {limit}: {other:?}, one at a time {}",
                    if serial { "answers" } else { "is refused" }
                )),
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: whichever way the parts end, nothing stays charged once their outputs are dropped,
/// and the rows counted are those of the run kept: every part's once where they answer, none
/// where they are refused. A part run again one at a time counts from the rows of the parts
/// before it in index order, nothing of the phase let go.
#[test]
fn letting_go_undoes_rows_and_nothing_stays_charged() {
    let mut wrong = Vec::new();
    for (traces, order, limit) in cases() {
        let all: usize = traces.iter().map(|t| t.rows).sum();
        let before: Vec<usize> = traces
            .iter()
            .scan(0, |sum, t| {
                *sum += t.rows;
                Some(*sum)
            })
            .collect();
        let (envelope, budgets) = budgets(limit);
        for (kind, budget) in &budgets {
            let outcome = run(budget, &traces, &order, None, NEVER);
            let rows = match outcome.answer {
                Ok(_) => all,
                Err(_) => 0,
            };
            let again = outcome.runs.iter().all(|&n| n == 2);
            let used = outcome.used_after + envelope.used();
            if used != 0 || outcome.rows_after != rows {
                wrong.push(format!(
                    "{kind}: {traces:?} in order {order:?} at {limit}: {used} bytes and {} rows \
                     after, {rows} rows wanted",
                    outcome.rows_after
                ));
            }
            if again && outcome.answer.is_ok() && outcome.seen_rows != before {
                wrong.push(format!(
                    "{kind}: {traces:?} in order {order:?} at {limit}: run again, the parts \
                     counted {:?}, not {before:?}",
                    outcome.seen_rows
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Spec: a part cancelled in the parallel phase ends the operator cancelled, before any run
/// one at a time, even beside a refusal; a cancellation that comes while the parts run stops
/// the run one at a time. Nothing stays charged, no rows stay counted.
#[test]
fn cancellation_wins() {
    // Part 0 is refused at 50 bytes in every order; part 1 is cancelled.
    let traces = [trace(60, 5, 3), trace(30, 25, 5)];
    for order in orders(2) {
        let budget = Budget::new(50);
        let outcome = run(
            &budget,
            &traces,
            &order,
            Some((1, PartStop::Cancelled)),
            NEVER,
        );
        assert_eq!(outcome.answer, Err(PartStop::Cancelled), "order {order:?}");
        assert_eq!(outcome.runs, [1, 1], "no part runs again, order {order:?}");
        assert_eq!((outcome.used_after, outcome.rows_after), (0, 0));
    }
    // Refused in the parallel phase (order 1, 0 at 60 bytes: part 0 finds 25 held), cancelled
    // before the parts run again.
    let budget = Budget::new(60);
    let calls = AtomicUsize::new(0);
    // Cancelled from its third look on: after the parallel phase's two parts.
    let late = || calls.fetch_add(1, Ordering::Relaxed) >= 2;
    let outcome = run(&budget, &traces, &[1, 0], None, &late);
    assert_eq!(outcome.answer, Err(PartStop::Cancelled));
    assert_eq!(outcome.runs, [1, 1], "no part runs again once cancelled");
    assert_eq!((outcome.used_after, outcome.rows_after), (0, 0));
}

/// A refusal by the query's own limit, for a part to return.
fn own_refusal() -> BudgetExceeded {
    Budget::new(0).charge(1).unwrap_err()
}

/// Spec: a cancellation that comes while the last part of the parallel phase runs ends the
/// operator cancelled, whether that part then answers or is refused; nothing stays charged,
/// no rows stay counted.
#[test]
fn a_cancellation_while_the_last_part_runs_wins_over_its_end() {
    for refuse in [false, true] {
        for order in orders(2) {
            let budget = Budget::new(1_000);
            let flag = AtomicBool::new(false);
            let cancelled = || flag.load(Ordering::Relaxed);
            let last = order[1];
            let parts = Parts::new(2, &budget, &cancelled);
            force(Some(order.clone()));
            let answer = parts.run(|part| {
                let _ = part.count_rows(1);
                let mut held = Reservation::new(part.budget());
                held.charge(10)?;
                if part.index() == last {
                    flag.store(true, Ordering::Relaxed);
                    if refuse {
                        return Err(PartStop::<Infallible>::Refused(own_refusal()));
                    }
                }
                Ok(held)
            });
            force(None);
            let answer = answer.map(|kept| kept.len());
            assert_eq!(
                answer,
                Err(PartStop::Cancelled),
                "order {order:?}, refused {refuse}"
            );
            assert_eq!((budget.used(), parts.rows()), (0, 0), "order {order:?}");
        }
    }
}

/// Spec: a cancellation that comes while the last part of the run one at a time runs ends the
/// operator cancelled, whether that part then answers or is refused; nothing stays charged,
/// no rows stay counted.
#[test]
fn a_cancellation_while_the_last_part_runs_one_at_a_time_wins_over_its_end() {
    let traces = [trace(60, 5, 3), trace(30, 25, 5)];
    // At 60 bytes, one at a time answers (60, then 5 + 30); in order 1, 0 part 0 finds 25.
    assert!(answers_in(&traces, &[0, 1], 60) && !answers_in(&traces, &[1, 0], 60));
    for refuse in [false, true] {
        let budget = Budget::new(60);
        let flag = AtomicBool::new(false);
        let cancelled = || flag.load(Ordering::Relaxed);
        let runs = AtomicUsize::new(0);
        let parts = Parts::new(2, &budget, &cancelled);
        force(Some(vec![1, 0]));
        let answer = parts.run(|part| {
            let j = part.index();
            let _ = part.count_rows(traces[j].rows);
            // Part 1's second run is the run one at a time's last part.
            if j == 1 && runs.fetch_add(1, Ordering::Relaxed) == 1 {
                flag.store(true, Ordering::Relaxed);
                if refuse {
                    return Err(PartStop::<Infallible>::Refused(own_refusal()));
                }
            }
            let mut held = Reservation::new(part.budget());
            held.charge(traces[j].peak)?;
            held.release(traces[j].peak - traces[j].kept);
            Ok(held)
        });
        force(None);
        assert_eq!(
            runs.load(Ordering::Relaxed),
            2,
            "run again, refused {refuse}"
        );
        let answer = answer.map(|kept| kept.len());
        assert_eq!(answer, Err(PartStop::Cancelled), "refused {refuse}");
        assert_eq!((budget.used(), parts.rows()), (0, 0), "refused {refuse}");
    }
}

/// Spec: a refusal by the server's budget, shared between queries, is the operator's verdict
/// beside a stop of the operator's own (here a part's row limit) in a part before it: that
/// refusal is returned, and recorded on the operator's budget and its envelope.
#[test]
fn a_refusal_by_a_shared_level_wins_over_an_earlier_parts_own_stop() {
    for order in orders(2) {
        let server = SharedBudget::new(60);
        let envelope = Envelope::new(None, Some(Arc::clone(&server)));
        let operator = envelope.part();
        let parts = Parts::new(2, &operator, NEVER);
        force(Some(order.clone()));
        let answer = parts.run(|part| match part.index() {
            0 => Err(PartStop::Other("too many rows")),
            _ => {
                let mut held = Reservation::new(part.budget());
                held.charge(100)?;
                Ok(held)
            }
        });
        force(None);
        match answer.map(|kept| kept.len()) {
            Err(PartStop::Refused(refused)) => assert!(refused.shared, "order {order:?}"),
            other => panic!("order {order:?}: {other:?}"),
        }
        assert!(
            operator.refused() && envelope.refused(),
            "order {order:?}: recorded"
        );
        assert_eq!((envelope.used(), server.used()), (0, 0), "order {order:?}");
    }
}

/// Spec: a refusal by the server's budget, shared between queries, ends the operator with
/// that refusal: no part runs again, and it is recorded on the operator's budget and its
/// envelope as a charge there would have recorded it.
#[test]
fn a_refusal_by_a_shared_level_is_final() {
    let traces = [trace(60, 5, 3), trace(30, 25, 5)];
    // At 60 bytes, one at a time answers (60, then 5 + 30); in order 1, 0 part 0 finds 25.
    assert!(answers_in(&traces, &[0, 1], 60) && !answers_in(&traces, &[1, 0], 60));
    let server = SharedBudget::new(60);
    let envelope = Envelope::new(None, Some(Arc::clone(&server)));
    let operator = envelope.part();
    let outcome = run(&operator, &traces, &[1, 0], None, NEVER);
    match outcome.answer {
        Err(PartStop::Refused(refused)) => assert!(refused.shared, "{refused:?}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(outcome.runs, [1, 1], "no part runs again");
    assert_eq!((outcome.used_after, outcome.rows_after), (0, 0));
    assert_eq!((envelope.used(), server.used()), (0, 0));
    assert!(operator.refused() && envelope.refused(), "recorded");
}

/// Spec (the lead, 30 Nov): a refusal in the parallel phase is recorded nowhere. Where the
/// run one at a time then answers, neither the operator's budget nor its envelope reads as
/// refused (an answer so marked would be neither published nor cached), and the envelope still
/// takes credit at the server's budget with its charges (a refused one takes none: every
/// charge of the rest of the query would then write the server's counter).
#[test]
fn a_refusal_in_the_parallel_phase_is_recorded_nowhere() {
    let traces = [trace(60, 5, 3), trace(30, 25, 5)];
    // At 60 bytes, one at a time answers (60, then 5 + 30); in order 1, 0 part 0 finds 25.
    assert!(answers_in(&traces, &[0, 1], 60) && !answers_in(&traces, &[1, 0], 60));
    // A server's budget large enough for credit (a 65,536th of it, 16 KiB).
    let server = SharedBudget::new(1 << 30);
    let envelope = Envelope::new(Some(60), Some(Arc::clone(&server)));
    let operator = envelope.part();
    let outcome = run(&operator, &traces, &[1, 0], None, NEVER);
    assert_eq!(outcome.answer, Ok(vec![5, 25]), "one at a time answers");
    assert_eq!(outcome.runs, [2, 2], "the parts ran again");
    assert!(
        !operator.refused() && !envelope.refused(),
        "refused: operator {}, envelope {}",
        operator.refused(),
        envelope.refused()
    );
    operator.charge(1).unwrap();
    assert!(
        server.used() > envelope.used(),
        "the server holds {} for the envelope's {}: no credit",
        server.used(),
        envelope.used()
    );
    operator.release(1);
}

/// Parts whose outputs follow the room they find, and a finish: part 0 keeps 40 bytes; part 1
/// keeps 50 where it finds room for a peak of 70 (a table doubled), else 20; the finish
/// charges 30 beside them. One at a time in index order part 1 finds 40 held and keeps 20, and
/// the finish fits 100 bytes (90); in order 1, 0 every part answers (50 + 40), but the finish
/// then doesn't (120). The finish's 30 bytes are a vector's where `vector`
/// ([`Finish::vec_with_capacity`]), else a reservation's.
fn soft_parts_then_finish(
    operator: &Budget,
    order: &[usize],
    cancelled: &(dyn Fn() -> bool + Sync),
    finish_hook: &dyn Fn(),
    vector: bool,
) -> (Result<Vec<usize>, PartStop>, usize) {
    let runs = AtomicUsize::new(0);
    let parts = Parts::new(2, operator, cancelled);
    force(Some(order.to_vec()));
    let answer = parts.run_and(
        |part| {
            runs.fetch_add(1, Ordering::Relaxed);
            let mut held = Reservation::new(part.budget());
            match part.index() {
                0 => held.charge(40)?,
                _ if part.budget().remaining() >= 70 => {
                    held.charge(70)?;
                    held.release(20);
                }
                _ => held.charge(20)?,
            }
            Ok(held)
        },
        |finish, kept| {
            finish_hook();
            let finished = match vector {
                true => finish.vec_with_capacity::<u8>(30)?.charged(),
                false => finish.reserve(30)?.bytes(),
            };
            Ok(kept
                .iter()
                .map(Reservation::bytes)
                .chain([finished])
                .collect())
        },
    );
    force(None);
    (answer, runs.load(Ordering::Relaxed))
}

/// Spec: what the operator makes of its parts' outputs is judged with them: refused after a
/// parallel phase in which every part answered, the parts run again one at a time, and the
/// operator answers where that run does; that refusal is recorded nowhere.
#[test]
fn a_finish_refused_after_the_parallel_phase_runs_again_one_at_a_time() {
    let envelope = Envelope::new(Some(100), None);
    let operator = envelope.part();
    let (answer, runs) = soft_parts_then_finish(&operator, &[1, 0], NEVER, &|| {}, false);
    assert_eq!(answer, Ok(vec![40, 20, 30]), "as one at a time");
    assert_eq!(runs, 4, "the parts ran again");
    assert!(
        !operator.refused() && !envelope.refused(),
        "recorded nowhere"
    );
    assert_eq!(envelope.used(), 0);
}

/// Spec: a cancellation that comes while the finish runs ends the operator cancelled, whether
/// the finish then answers or is refused; nothing stays charged.
#[test]
fn a_cancellation_while_the_finish_runs_wins_over_its_end() {
    // Order 0, 1 at 100 bytes: the finish answers after the parallel phase; order 1, 0: it is
    // refused there, and the finish after the run one at a time answers.
    for order in orders(2) {
        let envelope = Envelope::new(Some(100), None);
        let operator = envelope.part();
        let flag = AtomicBool::new(false);
        let cancelled = || flag.load(Ordering::Relaxed);
        let (answer, _) = soft_parts_then_finish(
            &operator,
            &order,
            &cancelled,
            &|| flag.store(true, Ordering::Relaxed),
            false,
        );
        assert_eq!(answer, Err(PartStop::Cancelled), "order {order:?}");
        assert_eq!(envelope.used(), 0, "order {order:?}");
    }
}

/// Spec: a cancellation that comes while the finish after the run one at a time runs ends the
/// operator cancelled, whether that finish then answers or is refused; nothing stays charged.
/// In order 1, 0 at 100 bytes the finish after the parallel phase is refused; the second
/// finish is the one after the run one at a time, refused where 35 bytes more are held while
/// it runs. Guard: the implementation checked this already.
#[test]
fn a_cancellation_while_the_finish_after_the_run_one_at_a_time_runs_wins_over_its_end() {
    for refuse in [false, true] {
        let envelope = Envelope::new(Some(100), None);
        let operator = envelope.part();
        let flag = AtomicBool::new(false);
        let cancelled = || flag.load(Ordering::Relaxed);
        let finishes = AtomicUsize::new(0);
        let hook = || {
            if finishes.fetch_add(1, Ordering::Relaxed) == 1 {
                flag.store(true, Ordering::Relaxed);
                if refuse {
                    envelope.charge(35).unwrap();
                }
            }
        };
        let (answer, runs) = soft_parts_then_finish(&operator, &[1, 0], &cancelled, &hook, false);
        assert_eq!(
            (answer, runs),
            (Err(PartStop::Cancelled), 4),
            "refused {refuse}"
        );
        if refuse {
            envelope.release(35);
        }
        assert_eq!(envelope.used(), 0, "refused {refuse}");
    }
}

/// Spec: a vector the finish makes is charged as the finish's other charges are. Refused after
/// the parallel phase, it is recorded nowhere: the parts run again one at a time and answer.
/// Refused as a cancellation comes, it is recorded nowhere either: the operator ends
/// cancelled.
#[test]
fn a_finish_vector_refused_after_the_parallel_phase_is_recorded_nowhere() {
    let envelope = Envelope::new(Some(100), None);
    let operator = envelope.part();
    let (answer, runs) = soft_parts_then_finish(&operator, &[1, 0], NEVER, &|| {}, true);
    assert_eq!(
        (answer, runs),
        (Ok(vec![40, 20, 30]), 4),
        "as one at a time"
    );
    assert!(
        !operator.refused() && !envelope.refused(),
        "answered, recorded: operator {}, envelope {}",
        operator.refused(),
        envelope.refused()
    );
    let envelope = Envelope::new(Some(100), None);
    let operator = envelope.part();
    let flag = AtomicBool::new(false);
    let cancelled = || flag.load(Ordering::Relaxed);
    let (answer, runs) = soft_parts_then_finish(
        &operator,
        &[1, 0],
        &cancelled,
        &|| flag.store(true, Ordering::Relaxed),
        true,
    );
    assert_eq!((answer, runs), (Err(PartStop::Cancelled), 2), "cancelled");
    assert!(
        !operator.refused() && !envelope.refused(),
        "cancelled, recorded: operator {}, envelope {}",
        operator.refused(),
        envelope.refused()
    );
    assert_eq!(envelope.used(), 0);
}

/// An output that raises its flag as it is let go.
struct Raises<'f>(&'f AtomicBool);

impl Drop for Raises<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Spec: a cancellation that comes while the parallel phase's outputs are let go, its verdict
/// a refusal by a shared level, ends the operator cancelled, as it would after the run one at
/// a time; the refusal is recorded nowhere, and nothing stays charged. Part 0 answers with an
/// output that raises the cancellation as it is let go; part 1 is refused by the server's
/// budget.
#[test]
fn a_cancellation_while_the_outputs_are_let_go_wins_over_a_shared_refusal() {
    for order in orders(2) {
        let server = SharedBudget::new(60);
        let envelope = Envelope::new(None, Some(Arc::clone(&server)));
        let operator = envelope.part();
        let flag = AtomicBool::new(false);
        let cancelled = || flag.load(Ordering::Relaxed);
        let parts = Parts::new(2, &operator, &cancelled);
        force(Some(order.clone()));
        let answer = parts.run(|part| {
            if part.index() == 1 {
                Reservation::new(part.budget()).charge(100)?;
            }
            Ok::<_, PartStop>(Raises(&flag))
        });
        force(None);
        assert_eq!(
            answer.map(|kept| kept.len()),
            Err(PartStop::Cancelled),
            "order {order:?}"
        );
        assert!(
            !operator.refused() && !envelope.refused(),
            "order {order:?}: recorded"
        );
        assert_eq!((envelope.used(), server.used()), (0, 0), "order {order:?}");
    }
}

/// Spec: a stop of the operator's own in the parallel phase (a row limit) is its verdict only
/// where no part there was refused by the query's own limit; beside such a refusal the parts
/// run again one at a time, whose verdict is final. In the parallel phase a refused part's
/// rows count towards another part's limit; one at a time in index order the refusal comes
/// first. Part 0 counts 5 rows and is refused, in every run; part 1 stops past 8 rows counted.
#[test]
fn a_stop_of_the_operators_own_beside_a_refusal_by_the_querys_limit_runs_again() {
    for order in orders(2) {
        let budget = Budget::new(1_000);
        let runs = AtomicUsize::new(0);
        let parts = Parts::new(2, &budget, NEVER);
        force(Some(order.clone()));
        let answer = parts.run(|part| {
            runs.fetch_add(1, Ordering::Relaxed);
            let counted = part.count_rows(5);
            match part.index() {
                0 => Err(PartStop::Refused(own_refusal())),
                _ if counted > 8 => Err(PartStop::Other("too many rows")),
                _ => Ok(()),
            }
        });
        force(None);
        match answer.map(|kept| kept.len()) {
            Err(PartStop::Refused(refused)) => assert!(!refused.shared, "order {order:?}"),
            other => panic!("order {order:?}: {other:?}; one at a time, part 0 is refused"),
        }
        assert_eq!(
            (runs.load(Ordering::Relaxed), parts.rows()),
            (3, 0),
            "order {order:?}"
        );
    }
}

/// Spec (`Parts::sharing`): the shared budget for the parallel phase is charged for the real
/// `Arc<Budget>` allocation (counts, alignment padding, and payload) before it is allocated:
/// refused one byte short of that allocation, admitted at the boundary with zero uncharged bytes,
/// and released when the `Parts` drops.
#[test]
fn sharing_charges_the_real_arc_allocation_at_the_boundary() {
    if !crate::measure::alone() {
        return;
    }
    // Independent measurement of what `Arc::new(Budget)` asks of the global allocator.
    let (probe, arc_bytes) =
        crate::measure::measure(|| std::hint::black_box(Arc::new(Budget::unlimited())));
    drop(probe);
    assert!(
        arc_bytes >= size_of::<Budget>() + 2 * size_of::<usize>(),
        "measured Arc<Budget> size {arc_bytes} is smaller than payload + counts"
    );

    // One byte short: refused before allocating, nothing stays charged.
    let short_envelope = Envelope::new(Some(arc_bytes - 1), None);
    let short_operator = Arc::new(short_envelope.part());
    let refused = Parts::sharing(2, &short_operator, NEVER);
    assert!(
        refused.is_err(),
        "Parts::sharing admitted with {} bytes for an {arc_bytes}-byte Arc<Budget>",
        arc_bytes - 1
    );
    assert_eq!(
        (short_operator.used(), short_envelope.used()),
        (0, 0),
        "refused sharing leaves nothing charged"
    );

    // Exact boundary: admitted, holds zero uncharged bytes, releases on drop.
    let envelope = Envelope::new(Some(arc_bytes), None);
    let operator = Arc::new(envelope.part());
    let ((used_while_live, envelope_while_live), excess) =
        crate::measure::measure_within(&envelope, || {
            let parts = Parts::sharing(2, &operator, NEVER)
                .expect("Parts::sharing admitted at the exact Arc<Budget> boundary");
            let live = (operator.used(), envelope.used());
            drop(parts);
            live
        });
    assert_eq!(
        (used_while_live, envelope_while_live),
        (arc_bytes, arc_bytes),
        "charged exact Arc<Budget> bytes while live"
    );
    assert_eq!(
        excess, 0,
        "Parts::sharing held {excess} uncharged bytes above its reservation"
    );
    assert_eq!(
        (operator.used(), envelope.used()),
        (0, 0),
        "released when Parts drops"
    );
}
